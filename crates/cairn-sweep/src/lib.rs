//! `cairn sweep`: find build folders that can be rebuilt and are not being used.
//!
//! Two kinds today: Cargo's `target/` next to a `Cargo.toml`, and `node_modules/` next to a `package.json`.
//! Another kind is one more row in `KINDS`. Nothing here touches the store or the registry.
//!
//! A folder is reported with its size (a file with several hardlinks counts once; pnpm and `target/` both
//! hardlink, so for pnpm this can overstate what removal frees, because the other links live in pnpm's own store),
//! when it was last used, and whether a build is running (Cargo holds an exclusive lock on `.cargo-lock`).
//!
//! "Last used" is the newest of the folder's own files and the project's other files, plus git's `index`. Only
//! the folder's files would be wrong for `node_modules`, whose files keep the old dates of the packages they
//! came from, and for a project you edit and run daily without ever rebuilding.

use std::collections::HashSet;
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// (file that marks a project, folder that can be rebuilt).
const KINDS: &[(&str, &str)] = &[("Cargo.toml", "target"), ("package.json", "node_modules")];

/// Never searched: big, and never holds a project of ours.
const SKIP: &[&str] = &[
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "site-packages",
    ".cargo",
    ".rustup",
];

/// shortcut: a fixed search depth; raise it or add a flag if projects nest deeper than this under a root.
const MAX_DEPTH: usize = 8;

#[derive(Clone, Debug)]
pub struct Candidate {
    pub project: PathBuf,
    pub dir: PathBuf,
    pub bytes: u64,
    /// The newest change to the folder or to the project around it.
    pub last_used: SystemTime,
    /// A build holds the lock right now.
    pub in_use: bool,
}

impl Candidate {
    pub fn age(&self, now: SystemTime) -> Duration {
        now.duration_since(self.last_used).unwrap_or_default()
    }

    /// Safe to offer for removal: nothing builds in it and it has been idle for at least `min_age`.
    pub fn is_stale(&self, now: SystemTime, min_age: Duration) -> bool {
        !self.in_use && self.age(now) >= min_age
    }
}

/// Every rebuildable folder under `roots`, biggest first. Symlinks are never followed.
pub fn find(roots: &[PathBuf]) -> io::Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for root in roots {
        search(root, 0, &mut out)?;
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.dir.cmp(&b.dir)));
    out.dedup_by(|a, b| a.dir == b.dir); // the same root given twice
    Ok(out)
}

fn search(dir: &Path, depth: usize, out: &mut Vec<Candidate>) -> io::Result<()> {
    let mut subdirs = Vec::new();
    let mut names = HashSet::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !SKIP.contains(&name.as_str()) {
            subdirs.push((name.clone(), entry.path()));
        }
        names.insert(name);
    }
    let mut built = HashSet::new();
    for (marker, folder) in KINDS {
        let target = dir.join(folder);
        let is_real_dir = fs::symlink_metadata(&target).map(|m| m.is_dir()).unwrap_or(false);
        if names.contains(*marker) && is_real_dir {
            out.push(inspect(dir, &target));
            built.insert(*folder);
        }
    }
    if depth < MAX_DEPTH {
        for (name, path) in subdirs {
            if !built.contains(name.as_str()) {
                search(&path, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

fn inspect(project: &Path, target: &Path) -> Candidate {
    let mut bytes = 0;
    let mut newest = SystemTime::UNIX_EPOCH; // files only: an empty target has nothing worth keeping
    let mut seen = HashSet::new();
    let mut locks = Vec::new();
    walk(target, &mut |path, md| {
        if md.nlink() <= 1 || seen.insert((md.dev(), md.ino())) {
            bytes += md.len();
        }
        if let Ok(t) = md.modified() {
            newest = newest.max(t);
        }
        if path.file_name().is_some_and(|n| n == ".cargo-lock") {
            locks.push(path.to_path_buf());
        }
    });
    newest = newest.max(project_activity(project));
    Candidate {
        project: project.to_path_buf(),
        dir: target.to_path_buf(),
        bytes,
        last_used: newest,
        in_use: locks.iter().any(|l| is_locked(l)),
    }
}

/// The newest file change in the project outside its build folders and big skipped folders, and git's `index`
/// and `HEAD` (they change on commit, pull and checkout, which is what working on a project looks like).
fn project_activity(project: &Path) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    for git in [".git/index", ".git/HEAD"] {
        if let Ok(t) = fs::metadata(project.join(git)).and_then(|m| m.modified()) {
            newest = newest.max(t);
        }
    }
    activity(project, 0, &mut newest);
    newest
}

fn activity(dir: &Path, depth: usize, newest: &mut SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(md) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if md.is_dir() {
            let skipped = SKIP.contains(&name.as_str()) || KINDS.iter().any(|(_, f)| *f == name);
            if !skipped && depth < MAX_DEPTH + 4 {
                activity(&entry.path(), depth + 1, newest);
            }
        } else if let Ok(t) = md.modified() {
            *newest = (*newest).max(t);
        }
    }
}

/// Visits every regular file below `dir` (symlinks and unreadable entries are skipped).
fn walk(dir: &Path, f: &mut dyn FnMut(&Path, &fs::Metadata)) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(md) = fs::symlink_metadata(&path) else { continue };
        if md.is_dir() {
            walk(&path, f);
        } else if md.is_file() {
            f(&path, &md);
        }
    }
}

/// Cargo takes an exclusive `flock` on `.cargo-lock` for the length of a build. If we cannot take it, a build runs.
/// Any other failure is treated as "in use": when unsure, do not offer the folder for removal.
fn is_locked(lock: &Path) -> bool {
    let Ok(file) = File::open(lock) else { return true };
    match file.try_lock() {
        Ok(()) => false, // released when `file` drops
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => true,
    }
}

/// Deletes the folder. Only ever the `target`-like folder itself, never the project.
pub fn remove(c: &Candidate) -> io::Result<()> {
    fs::remove_dir_all(&c.dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "cairn-sweep-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn project(&self, rel: &str, with_target: bool) -> PathBuf {
            let dir = self.0.join(rel);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
            fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
            if with_target {
                fs::create_dir_all(dir.join("target/debug")).unwrap();
                fs::write(dir.join("target/debug/app"), vec![0u8; 1000]).unwrap();
            }
            dir
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn age_all(dir: &Path, days: u64) {
        let when = SystemTime::now() - Duration::from_secs(days * 86_400);
        walk(dir, &mut |p, _| {
            File::options().write(true).open(p).unwrap().set_modified(when).unwrap();
        });
    }

    #[test]
    fn finds_a_target_next_to_a_cargo_toml_and_nothing_else() {
        let t = Tmp::new();
        let a = t.project("work/a", true);
        t.project("work/no-build", false);
        fs::create_dir_all(t.0.join("work/loose/target")).unwrap(); // a target with no Cargo.toml beside it
        t.project("work/node_modules/dep", true); // never searched
        let found = find(&[t.0.clone(), t.0.clone()]).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].dir, a.join("target"));
        assert_eq!(found[0].project, a);
        assert_eq!(found[0].bytes, 1000);
    }

    #[test]
    fn a_hardlinked_file_counts_once() {
        let t = Tmp::new();
        let a = t.project("a", true);
        fs::create_dir_all(a.join("target/debug/deps")).unwrap();
        fs::hard_link(a.join("target/debug/app"), a.join("target/debug/deps/app-abc")).unwrap();
        assert_eq!(find(std::slice::from_ref(&t.0)).unwrap()[0].bytes, 1000);
    }

    #[test]
    fn age_is_the_newest_file_and_staleness_needs_both_age_and_no_build() {
        let t = Tmp::new();
        let a = t.project("a", true);
        age_all(&a, 90);
        let now = SystemTime::now();
        let c = &find(std::slice::from_ref(&t.0)).unwrap()[0];
        assert!(c.age(now) >= Duration::from_secs(89 * 86_400));
        assert!(c.is_stale(now, Duration::from_secs(30 * 86_400)));
        assert!(
            !c.is_stale(now, Duration::from_secs(100 * 86_400)),
            "not idle long enough"
        );

        fs::write(a.join("target/debug/fresh.o"), "x").unwrap(); // one recent file makes it recent
        let c = &find(std::slice::from_ref(&t.0)).unwrap()[0];
        assert!(!c.is_stale(SystemTime::now(), Duration::from_secs(30 * 86_400)));
    }

    fn node_project(t: &Tmp, rel: &str) -> PathBuf {
        let dir = t.0.join(rel);
        fs::create_dir_all(dir.join("node_modules/left-pad")).unwrap();
        fs::write(dir.join("package.json"), "{}").unwrap();
        fs::write(dir.join("index.js"), "x").unwrap();
        fs::write(dir.join("node_modules/left-pad/index.js"), vec![0u8; 500]).unwrap();
        dir
    }

    #[test]
    fn finds_node_modules_next_to_a_package_json_but_not_inside_other_node_modules() {
        let t = Tmp::new();
        let a = node_project(&t, "web");
        fs::create_dir_all(t.0.join("loose/node_modules")).unwrap(); // no package.json beside it
        let inner = a.join("node_modules/left-pad");
        fs::write(inner.join("package.json"), "{}").unwrap();
        fs::create_dir_all(inner.join("node_modules")).unwrap(); // a dependency's own, never searched
        let found = find(std::slice::from_ref(&t.0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].dir, a.join("node_modules"));
    }

    #[test]
    fn a_project_with_both_kinds_reports_each_folder() {
        let t = Tmp::new();
        let a = t.project("app", true);
        fs::create_dir_all(a.join("node_modules")).unwrap();
        fs::write(a.join("package.json"), "{}").unwrap();
        let dirs: Vec<_> = find(std::slice::from_ref(&t.0))
            .unwrap()
            .into_iter()
            .map(|c| c.dir)
            .collect();
        assert!(
            dirs.contains(&a.join("target")) && dirs.contains(&a.join("node_modules")),
            "{dirs:?}"
        );
    }

    #[test]
    fn old_dates_inside_node_modules_do_not_make_a_worked_on_project_stale() {
        let t = Tmp::new();
        let a = node_project(&t, "web");
        age_all(&a.join("node_modules"), 400); // packages keep the dates they were published with
        let now = SystemTime::now();
        let month = Duration::from_secs(30 * 86_400);
        assert!(
            !find(std::slice::from_ref(&t.0)).unwrap()[0].is_stale(now, month),
            "index.js was just written"
        );

        age_all(&a, 90); // nobody has touched the project either
        assert!(find(std::slice::from_ref(&t.0)).unwrap()[0].is_stale(now, month));
    }

    #[test]
    fn editing_a_source_file_keeps_an_old_target_alive() {
        let t = Tmp::new();
        let a = t.project("a", true);
        age_all(&a, 90);
        let (now, month) = (SystemTime::now(), Duration::from_secs(30 * 86_400));
        assert!(find(std::slice::from_ref(&t.0)).unwrap()[0].is_stale(now, month));
        fs::write(a.join("src/main.rs"), "fn main() { println!(); }").unwrap();
        assert!(
            !find(std::slice::from_ref(&t.0)).unwrap()[0].is_stale(now, month),
            "last edit was today"
        );
    }

    #[test]
    fn a_git_commit_counts_as_activity() {
        let t = Tmp::new();
        let a = t.project("a", true);
        fs::create_dir_all(a.join(".git")).unwrap();
        fs::write(a.join(".git/index"), "").unwrap();
        age_all(&a.join("src"), 90);
        age_all(&a.join("target"), 90);
        File::options()
            .write(true)
            .open(a.join("Cargo.toml"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(90 * 86_400))
            .unwrap();
        assert!(
            !find(std::slice::from_ref(&t.0)).unwrap()[0].is_stale(SystemTime::now(), Duration::from_secs(30 * 86_400))
        );
    }

    #[test]
    fn a_running_build_is_noticed_by_its_lock_and_never_stale() {
        let t = Tmp::new();
        let a = t.project("a", true);
        age_all(&a, 90);
        let lock = File::create(a.join("target/debug/.cargo-lock")).unwrap();
        age_all(&a, 90);
        lock.lock().unwrap(); // what cargo does while it builds
        let c = &find(std::slice::from_ref(&t.0)).unwrap()[0];
        assert!(c.in_use);
        assert!(!c.is_stale(SystemTime::now(), Duration::ZERO));
        drop(lock);
        assert!(
            !find(std::slice::from_ref(&t.0)).unwrap()[0].in_use,
            "free again once the build ends"
        );
    }

    #[test]
    fn remove_deletes_the_target_and_nothing_of_the_project() {
        let t = Tmp::new();
        let a = t.project("a", true);
        let c = find(std::slice::from_ref(&t.0)).unwrap().remove(0);
        remove(&c).unwrap();
        assert!(!a.join("target").exists());
        assert!(a.join("Cargo.toml").is_file() && a.join("src/main.rs").is_file());
        assert!(find(std::slice::from_ref(&t.0)).unwrap().is_empty());
    }

    #[test]
    fn a_symlinked_target_is_left_alone() {
        let t = Tmp::new();
        let a = t.project("a", false);
        let elsewhere = t.0.join("shared-target");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, a.join("target")).unwrap();
        assert!(find(std::slice::from_ref(&t.0)).unwrap().is_empty());
    }
}
