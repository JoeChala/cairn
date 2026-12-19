//! Filesystem implementation of [`cairn_core::Store`].
//!
//! Layout (all entries immutable and read-only once committed):
//! ```text
//! <root>/.lock                                  advisory lock (flock)
//! <root>/.staging/<unique>/                     in-progress inserts
//! <root>/<eco>/<name>/<version>/<variant>/      committed entries
//! ```
//! Invariants:
//! * An entry becomes visible only through an atomic `rename` from `.staging`.
//! * Committed trees have no write bits, so a hardlinked file cannot be edited in place
//!   from a venv by accident.
//! * Deleting requires an [`ExclusiveLock`]; inserting requires a [`SharedLock`].

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cairn_core::{
    EcosystemId, ExclusiveLock, PackageName, SharedLock, Staging, Store, StoreError, StoreKey, StoredArtifact, Variant,
};

const STAGING_DIR: &str = ".staging";
const LOCK_FILE: &str = ".lock";

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct FsStore {
    root: PathBuf,
}

impl FsStore {
    /// Opens (creating if needed) a store rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        fs::create_dir_all(root.join(STAGING_DIR)).map_err(|e| io_err("create store dirs", &root, e))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn lock_handle(&self) -> Result<File, StoreError> {
        let path = self.root.join(LOCK_FILE);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| io_err("open lock file", &path, e))
    }

    /// Maps a key to its directory, rejecting anything that could escape the store
    /// or collide with internal directories.
    fn entry_path(&self, key: &StoreKey) -> Result<PathBuf, StoreError> {
        let parts = [
            key.eco.as_str(),
            key.name.as_str(),
            key.version.as_str(),
            key.variant.0.as_str(),
        ];
        let mut p = self.root.clone();
        for part in parts {
            check_component(part)?;
            p.push(part);
        }
        Ok(p)
    }
}

impl Store for FsStore {
    fn lock_shared(&self) -> Result<SharedLock, StoreError> {
        let f = self.lock_handle()?;
        f.lock_shared()
            .map_err(|e| io_err("acquire shared lock", &self.root, e))?;
        Ok(SharedLock::new(f)) // lock released when the File is dropped
    }

    fn lock_exclusive(&self) -> Result<ExclusiveLock, StoreError> {
        let f = self.lock_handle()?;
        f.lock().map_err(|e| io_err("acquire exclusive lock", &self.root, e))?;
        Ok(ExclusiveLock::new(f))
    }

    fn get(&self, key: &StoreKey) -> Option<StoredArtifact> {
        let root = self.entry_path(key).ok()?;
        root.is_dir().then(|| StoredArtifact { key: key.clone(), root })
    }

    fn keys(&self) -> Result<Vec<StoreKey>, StoreError> {
        let mut out = Vec::new();
        for (eco, eco_p) in subdirs(&self.root)? {
            for (name, name_p) in subdirs(&eco_p)? {
                for (version, ver_p) in subdirs(&name_p)? {
                    for (variant, _) in subdirs(&ver_p)? {
                        out.push(StoreKey {
                            eco: EcosystemId::new(eco.clone()),
                            name: PackageName::from_normalized(name.clone()),
                            version: version.clone(),
                            variant: Variant(variant),
                        });
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn stage(&self, key: &StoreKey, _l: &SharedLock) -> Result<Staging, StoreError> {
        self.entry_path(key)?; // validate early, before any fetching work happens
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let unique = format!(
            "{}-{}-{}",
            std::process::id(),
            STAGING_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        );
        let path = self.root.join(STAGING_DIR).join(unique);
        fs::create_dir_all(&path).map_err(|e| io_err("create staging dir", &path, e))?;
        Ok(Staging { key: key.clone(), path })
    }

    fn commit(&self, s: Staging, _l: &SharedLock) -> Result<StoredArtifact, StoreError> {
        let dest = self.entry_path(&s.key)?;
        if let Some(existing) = self.get(&s.key) {
            return Ok(existing); // idempotent: first writer wins, `s` is dropped (deleted)
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create entry parent", parent, e))?;
        }
        // Lock everything below the root first; the root itself must stay writable until the
        // rename because moving a directory to a new parent needs write access to it.
        set_readonly_below(&s.path)?;
        match fs::rename(&s.path, &dest) {
            Ok(()) => {
                set_mode(&dest, |m| m & !0o222)?;
                Ok(StoredArtifact {
                    key: s.key.clone(),
                    root: dest,
                })
            }
            Err(e) => {
                // Lost a race with another writer of the same key: that is fine.
                if let Some(existing) = self.get(&s.key) {
                    let _ = force_remove_all(&s.path);
                    return Ok(existing);
                }
                let _ = force_remove_all(&s.path);
                Err(io_err("commit entry", &dest, e))
            }
        }
    }

    fn remove(&self, key: &StoreKey, _l: &ExclusiveLock) -> Result<(), StoreError> {
        let path = self.entry_path(key)?;
        if !path.exists() {
            return Ok(());
        }
        force_remove_all(&path).map_err(|e| io_err("remove entry", &path, e))?;
        // Prune now-empty <version>, <name>, <eco> directories (never the root itself).
        let mut cur = path.parent().map(Path::to_path_buf);
        while let Some(dir) = cur {
            if dir == self.root || fs::remove_dir(&dir).is_err() {
                break;
            }
            cur = dir.parent().map(Path::to_path_buf);
        }
        Ok(())
    }

    fn clear_staging(&self, _l: &ExclusiveLock) -> Result<(), StoreError> {
        let dir = self.root.join(STAGING_DIR);
        for entry in fs::read_dir(&dir).map_err(|e| io_err("read staging dir", &dir, e))? {
            let path = entry.map_err(|e| io_err("read staging dir", &dir, e))?.path();
            force_remove_all(&path).map_err(|e| io_err("remove abandoned staging", &path, e))?;
        }
        Ok(())
    }

    /// Sum of `st_nlink - 1` over all files. Only meaningful for hardlink-mode environments:
    /// `0` proves nothing for symlink or copy environments, where the registry is the only signal.
    fn external_links(&self, key: &StoreKey) -> Result<Option<u64>, StoreError> {
        let path = self.entry_path(key)?;
        if !path.is_dir() {
            return Ok(None);
        }
        let mut total = 0u64;
        walk_files(&path, &mut |_, md| total += md.nlink().saturating_sub(1))
            .map_err(|e| io_err("count links", &path, e))?;
        Ok(Some(total))
    }
}

/// Deletes a tree even if committed read-only (restores write bits first).
pub fn force_remove_all(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    set_writable_recursive(path)?;
    fs::remove_dir_all(path)
}

// ───────────── helpers ─────────────

fn io_err(what: &str, path: &Path, e: io::Error) -> StoreError {
    StoreError(format!("{what} ({}): {e}", path.display()))
}

fn check_component(c: &str) -> Result<(), StoreError> {
    let bad = c.is_empty()
        || c.starts_with('.') // reserves `.staging`, `.lock`, and blocks `..`
        || c.contains(['/', '\\', '\0']);
    if bad {
        return Err(StoreError(format!("invalid store key component: {c:?}")));
    }
    Ok(())
}

fn subdirs(dir: &Path) -> Result<Vec<(String, PathBuf)>, StoreError> {
    let mut out = Vec::new();
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(io_err("read dir", dir, e)),
    };
    for entry in rd {
        let entry = entry.map_err(|e| io_err("read dir entry", dir, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue; // internal: .staging, .lock
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.push((name, entry.path()));
        }
    }
    Ok(out)
}

fn set_mode(path: &Path, f: impl FnOnce(u32) -> u32) -> Result<(), StoreError> {
    let md = fs::symlink_metadata(path).map_err(|e| io_err("stat", path, e))?;
    let mode = f(md.permissions().mode());
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| io_err("chmod", path, e))
}

/// Removes write bits from everything strictly below `root` (symlinks are skipped).
fn set_readonly_below(root: &Path) -> Result<(), StoreError> {
    fn rec(dir: &Path) -> Result<(), StoreError> {
        for entry in fs::read_dir(dir).map_err(|e| io_err("read dir", dir, e))? {
            let entry = entry.map_err(|e| io_err("read dir entry", dir, e))?;
            let p = entry.path();
            let ft = entry.file_type().map_err(|e| io_err("file type", &p, e))?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                rec(&p)?;
            }
            set_mode(&p, |m| m & !0o222)?;
        }
        Ok(())
    }
    rec(root)
}

fn set_writable_recursive(path: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if md.file_type().is_symlink() {
        return Ok(());
    }
    // Make the entry writable *before* descending so we can list/modify children.
    fs::set_permissions(path, fs::Permissions::from_mode(md.permissions().mode() | 0o200))?;
    if md.is_dir() {
        for entry in fs::read_dir(path)? {
            set_writable_recursive(&entry?.path())?;
        }
    }
    Ok(())
}

fn walk_files(dir: &Path, f: &mut dyn FnMut(&Path, &fs::Metadata)) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let md = fs::symlink_metadata(&p)?;
        if md.is_dir() {
            walk_files(&p, f)?;
        } else if md.is_file() {
            f(&p, &md);
        }
    }
    Ok(())
}
