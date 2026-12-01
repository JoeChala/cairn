//! SQLite implementation of [`cairn_core::Registry`].
//!
//! The registry is a *derived index*: the filesystem (store + per-env receipts) is the truth,
//! and this database only answers "which projects exist and which store entries do they use?"
//! quickly. It can always be deleted and rebuilt from the receipts, so the design favours
//! simplicity and safety over cleverness.
//!
//! Schema (version 1, tracked with `PRAGMA user_version`):
//! ```text
//! projects(id PK, eco, project_dir, env UNIQUE, last_seen)
//! env_entries(project_id -> projects ON DELETE CASCADE, eco, name, version, variant)
//! ```
//! Notes:
//! * `env` is unique: registering a *new* project id at an env path that already belongs to
//!   another id means the old record is stale (the venv was recreated), so the old one is evicted.
//! * Writers from several `cairn` processes are serialised by SQLite (WAL + busy timeout).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cairn_core::{
    EcosystemId, EnvRoot, PackageName, ProjectId, ProjectRecord, Registry, RegistryError, StoreKey, Variant,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

const SCHEMA_VERSION: i32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS projects (
    id          TEXT PRIMARY KEY,
    eco         TEXT NOT NULL,
    project_dir TEXT NOT NULL,
    env         TEXT NOT NULL UNIQUE,
    last_seen   INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS env_entries (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    eco        TEXT NOT NULL,
    name       TEXT NOT NULL,
    version    TEXT NOT NULL,
    variant    TEXT NOT NULL,
    PRIMARY KEY (project_id, eco, name, version, variant)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS env_entries_by_key ON env_entries (eco, name, version, variant);
";

pub struct SqliteRegistry {
    // rusqlite::Connection is Send but not Sync; the Registry port requires Sync.
    conn: Mutex<Connection>,
}

impl SqliteRegistry {
    /// Opens (creating the file and parent directories if needed) and migrates the database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| RegistryError(format!("create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(path).map_err(|e| db_err(&format!("open {}", path.display()), e))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, RegistryError> {
        Self::init(Connection::open_in_memory().map_err(|e| db_err("open in-memory db", e))?)
    }

    fn init(mut conn: Connection) -> Result<Self, RegistryError> {
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| db_err("set busy timeout", e))?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(|e| db_err("enable foreign keys", e))?;
        // Returns a row ("wal", or "memory" for in-memory dbs), so it must be queried.
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
            .map_err(|e| db_err("enable WAL", e))?;
        migrate(&mut conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock cannot leave the db inconsistent (SQLite transactions
        // roll back), so recover from poisoning instead of propagating it.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Like [`Registry::touch`] but with an explicit timestamp (used by tests and `doctor`).
    pub fn touch_at(&self, id: &ProjectId, at: SystemTime) -> Result<(), RegistryError> {
        let n = self
            .conn()
            .execute(
                "UPDATE projects SET last_seen = ?1 WHERE id = ?2",
                params![to_secs(at), id.0],
            )
            .map_err(|e| db_err("touch project", e))?;
        require_known(n, id)
    }

    /// Reverse lookup: which projects use this store entry? (`cairn ls`, diagnostics.)
    pub fn projects_using(&self, key: &StoreKey) -> Result<Vec<ProjectId>, RegistryError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare_cached(
                "SELECT project_id FROM env_entries
                 WHERE eco = ?1 AND name = ?2 AND version = ?3 AND variant = ?4
                 ORDER BY project_id",
            )
            .map_err(|e| db_err("prepare reverse lookup", e))?;
        let rows = stmt
            .query_map(
                params![key.eco.as_str(), key.name.as_str(), key.version, key.variant.0],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| db_err("reverse lookup", e))?;
        rows.map(|r| r.map(ProjectId).map_err(|e| db_err("read reverse lookup", e)))
            .collect()
    }
}

impl Registry for SqliteRegistry {
    fn upsert_project(&self, p: &ProjectRecord) -> Result<(), RegistryError> {
        let (dir, env) = (path_str(&p.project_dir)?, path_str(&p.env.0)?);
        let mut conn = self.conn();
        let tx = begin(&mut conn)?;
        // A different id at the same env path means that record is stale.
        tx.execute("DELETE FROM projects WHERE env = ?1 AND id <> ?2", params![env, p.id.0])
            .map_err(|e| db_err("evict stale project", e))?;
        tx.execute(
            "INSERT INTO projects (id, eco, project_dir, env, last_seen) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 eco = excluded.eco, project_dir = excluded.project_dir,
                 env = excluded.env, last_seen = excluded.last_seen",
            params![p.id.0, p.eco.as_str(), dir, env, to_secs(p.last_seen)],
        )
        .map_err(|e| db_err("upsert project", e))?;
        tx.commit().map_err(|e| db_err("commit", e))
    }

    fn set_env_contents(&self, id: &ProjectId, keys: &BTreeSet<StoreKey>) -> Result<(), RegistryError> {
        let mut conn = self.conn();
        let tx = begin(&mut conn)?;
        let known: Option<i64> = tx
            .query_row("SELECT 1 FROM projects WHERE id = ?1", params![id.0], |r| r.get(0))
            .optional()
            .map_err(|e| db_err("look up project", e))?;
        if known.is_none() {
            return Err(unknown(id));
        }
        // Replace wholesale inside one transaction: readers see the old set or the new set.
        tx.execute("DELETE FROM env_entries WHERE project_id = ?1", params![id.0])
            .map_err(|e| db_err("clear env entries", e))?;
        {
            let mut ins = tx
                .prepare_cached(
                    "INSERT INTO env_entries (project_id, eco, name, version, variant)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| db_err("prepare insert", e))?;
            for k in keys {
                ins.execute(params![id.0, k.eco.as_str(), k.name.as_str(), k.version, k.variant.0])
                    .map_err(|e| db_err("insert env entry", e))?;
            }
        }
        tx.commit().map_err(|e| db_err("commit", e))
    }

    fn touch(&self, id: &ProjectId) -> Result<(), RegistryError> {
        self.touch_at(id, SystemTime::now())
    }

    fn projects(&self) -> Result<Vec<ProjectRecord>, RegistryError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare_cached("SELECT id, eco, project_dir, env, last_seen FROM projects ORDER BY id")
            .map_err(|e| db_err("prepare projects", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ProjectRecord {
                    id: ProjectId(r.get(0)?),
                    eco: EcosystemId::new(r.get::<_, String>(1)?),
                    project_dir: PathBuf::from(r.get::<_, String>(2)?),
                    env: EnvRoot(PathBuf::from(r.get::<_, String>(3)?)),
                    last_seen: from_secs(r.get(4)?),
                })
            })
            .map_err(|e| db_err("list projects", e))?;
        rows.map(|r| r.map_err(|e| db_err("read project row", e))).collect()
    }

    fn referenced_keys(&self, id: &ProjectId) -> Result<BTreeSet<StoreKey>, RegistryError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare_cached("SELECT eco, name, version, variant FROM env_entries WHERE project_id = ?1")
            .map_err(|e| db_err("prepare referenced_keys", e))?;
        let rows = stmt
            .query_map(params![id.0], |r| {
                Ok(StoreKey {
                    eco: EcosystemId::new(r.get::<_, String>(0)?),
                    name: PackageName::from_normalized(r.get(1)?),
                    version: r.get(2)?,
                    variant: Variant(r.get(3)?),
                })
            })
            .map_err(|e| db_err("list referenced keys", e))?;
        rows.map(|r| r.map_err(|e| db_err("read key row", e))).collect()
    }

    /// Idempotent: forgetting an unknown project is not an error.
    fn forget(&self, id: &ProjectId) -> Result<(), RegistryError> {
        self.conn()
            .execute("DELETE FROM projects WHERE id = ?1", params![id.0]) // entries cascade
            .map_err(|e| db_err("forget project", e))?;
        Ok(())
    }
}

// ───────────── helpers ─────────────

fn migrate(conn: &mut Connection) -> Result<(), RegistryError> {
    let tx = begin(conn)?; // IMMEDIATE: two processes creating the schema serialise here
    let version: i32 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| db_err("read schema version", e))?;
    match version {
        0 => {
            tx.execute_batch(SCHEMA_V1).map_err(|e| db_err("create schema", e))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|e| db_err("set schema version", e))?;
        }
        SCHEMA_VERSION => {}
        newer => {
            return Err(RegistryError(format!(
                "registry schema version {newer} is newer than this cairn understands ({SCHEMA_VERSION}); upgrade cairn"
            )))
        }
    }
    tx.commit().map_err(|e| db_err("commit migration", e))
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>, RegistryError> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| db_err("begin transaction", e))
}

fn db_err(what: &str, e: rusqlite::Error) -> RegistryError {
    RegistryError(format!("{what}: {e}"))
}

fn unknown(id: &ProjectId) -> RegistryError {
    RegistryError(format!("unknown project: {}", id.0))
}

fn require_known(rows_changed: usize, id: &ProjectId) -> Result<(), RegistryError> {
    if rows_changed == 0 {
        Err(unknown(id))
    } else {
        Ok(())
    }
}

fn path_str(p: &Path) -> Result<&str, RegistryError> {
    p.to_str()
        .ok_or_else(|| RegistryError(format!("non-UTF-8 path cannot be registered: {}", p.display())))
}

fn to_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn from_secs(s: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(s.max(0) as u64)
}
