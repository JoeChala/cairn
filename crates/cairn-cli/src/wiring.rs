//! The composition root: the one place that knows which adapters make up the real cairn.

use std::fs;
use std::path::PathBuf;

use cairn_engine::{Engine, EngineError, FileAuditLog};
use cairn_link::{receipt::JsonReceipts, FsLinker};
use cairn_osv::OsvAdvisories;
use cairn_python::{PythonEcosystem, Uv};
use cairn_registry::SqliteRegistry;
use cairn_store::FsStore;

/// Where cairn keeps its data: `$CAIRN_HOME`, else `$XDG_DATA_HOME/cairn`, else `~/.local/share/cairn`.
/// This is *data*, not cache: deleting it breaks every project that links into it.
#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self, EngineError> {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("CAIRN_HOME")
            .or_else(|| var("XDG_DATA_HOME").map(|p| p.join("cairn")))
            .or_else(|| var("HOME").map(|p| p.join(".local/share/cairn")))
            .ok_or_else(|| EngineError::Io("cannot locate a data directory: set CAIRN_HOME".into()))?;
        Ok(Self { home })
    }
    pub fn store_dir(&self) -> PathBuf {
        self.home.join("store")
    }
    pub fn registry_path(&self) -> PathBuf {
        self.home.join("registry.db")
    }
    pub fn audit_path(&self) -> PathBuf {
        self.home.join("audit.log")
    }
}

/// The real thing: filesystem store, hardlink-first linker, JSON receipts, SQLite registry, Python via uv.
pub fn open_default(paths: &Paths, cooldown_days: u32) -> Result<Engine, EngineError> {
    fs::create_dir_all(&paths.home).map_err(|e| EngineError::Io(format!("create {}: {e}", paths.home.display())))?;
    Ok(Engine::new(
        vec![Box::new(PythonEcosystem::with_uv(
            Uv::from_env().with_cooldown_days(cooldown_days),
        ))],
        Box::new(FsStore::open(paths.store_dir())?),
        Box::new(FsLinker::default()),
        Box::new(JsonReceipts),
        Box::new(SqliteRegistry::open(paths.registry_path())?),
    )
    .with_audit(Box::new(FileAuditLog::new(paths.audit_path())))
    .with_advisories(Box::new(OsvAdvisories::default()))
    .with_inspector(Box::new(StaticInspector)))
}

/// `cairn-vet`'s file rules as the engine's pre-link check: only the findings that look like malware stop an install.
struct StaticInspector;

impl cairn_core::Inspector for StaticInspector {
    fn inspect(&self, root: &std::path::Path) -> Vec<String> {
        match cairn_vet::inspect(root) {
            Ok(found) => found
                .findings
                .into_iter()
                .filter(|f| f.severity == cairn_vet::Severity::High)
                .map(|f| format!("{}: {} ({})", f.file, f.detail, f.rule))
                .collect(),
            // A package that cannot be read cannot be vouched for.
            Err(e) => vec![format!("its files could not be read ({e})")],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_static_inspector_stops_a_payload_in_a_pth_file_and_passes_a_plain_package() {
        use cairn_core::Inspector;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("plain.py"), "x = 1\n").unwrap();
        assert!(StaticInspector.inspect(dir.path()).is_empty());

        fs::write(
            dir.path().join("evil.pth"),
            "import os; exec(__import__('base64').b64decode('cHJpbnQoMSk='))\n",
        )
        .unwrap();
        let hits = StaticInspector.inspect(dir.path());
        assert!(
            !hits.is_empty() && hits.iter().all(|h| h.starts_with("evil.pth")),
            "{hits:?}"
        );
    }

    #[test]
    fn paths_lay_out_under_the_home() {
        let p = Paths {
            home: PathBuf::from("/h"),
        };
        assert_eq!(p.store_dir(), PathBuf::from("/h/store"));
        assert_eq!(p.registry_path(), PathBuf::from("/h/registry.db"));
        assert_eq!(p.audit_path(), PathBuf::from("/h/audit.log"));
    }

    #[test]
    fn open_default_creates_the_home() {
        let dir = std::env::temp_dir().join(format!("cairn-wiring-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        open_default(&Paths { home: dir.join("home") }, 0).unwrap();
        assert!(dir.join("home/store").is_dir());
        assert!(dir.join("home/registry.db").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
