use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cairn_core::{EcosystemId, Integrity, PackageName, Store, StoreKey, Variant};
use cairn_store::{force_remove_all, FsStore};

static N: AtomicU64 = AtomicU64::new(0);

/// Self-cleaning temp dir (store contents are read-only, so cleanup must force).
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "cairn-store-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = force_remove_all(&self.0);
    }
}

fn key(name: &str, version: &str) -> StoreKey {
    StoreKey {
        eco: EcosystemId::new("python"),
        name: PackageName::from_normalized(name.into()),
        version: version.into(),
        variant: Variant("py3-none-any".into()),
    }
}

fn insert(store: &FsStore, k: &StoreKey, files: &[(&str, &str)]) {
    let lock = store.lock_shared().unwrap();
    let staging = store.stage(k, &lock).unwrap();
    for (rel, body) in files {
        let p = staging.path.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    store.commit(staging, &lock).unwrap();
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode()
}

#[test]
fn stage_commit_get_roundtrip() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("requests", "2.32.0");
    assert!(store.get(&k).is_none());

    insert(&store, &k, &[("requests/__init__.py", "x = 1")]);

    let art = store.get(&k).expect("committed entry is visible");
    assert_eq!(
        fs::read_to_string(art.root.join("requests/__init__.py")).unwrap(),
        "x = 1"
    );
}

#[test]
fn dropped_staging_leaves_no_trace() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("flask", "3.0.0");
    {
        let lock = store.lock_shared().unwrap();
        let staging = store.stage(&k, &lock).unwrap();
        fs::write(staging.path.join("half-written.py"), "...").unwrap();
        // dropped without commit (simulates a failed fetch)
    }
    assert!(store.get(&k).is_none());
    assert!(store.keys().unwrap().is_empty());
    assert_eq!(fs::read_dir(t.0.join(".staging")).unwrap().count(), 0);
}

#[test]
fn committed_entries_are_read_only() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("numpy", "2.0.0");
    insert(&store, &k, &[("numpy/core/a.py", "pass")]);
    let root = store.get(&k).unwrap().root;
    for p in [
        root.clone(),
        root.join("numpy"),
        root.join("numpy/core"),
        root.join("numpy/core/a.py"),
    ] {
        assert_eq!(mode(&p) & 0o222, 0, "{} must have no write bits", p.display());
    }
}

#[test]
fn commit_is_idempotent_first_writer_wins() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("rich", "13.0.0");
    insert(&store, &k, &[("rich.py", "first")]);
    insert(&store, &k, &[("rich.py", "second")]);
    let art = store.get(&k).unwrap();
    assert_eq!(fs::read_to_string(art.root.join("rich.py")).unwrap(), "first");
    assert_eq!(
        fs::read_dir(t.0.join(".staging")).unwrap().count(),
        0,
        "loser's staging is cleaned"
    );
}

#[test]
fn remove_deletes_readonly_tree_and_prunes_empty_parents() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("click", "8.1.0");
    insert(&store, &k, &[("click/__init__.py", "")]);

    let lock = store.lock_exclusive().unwrap();
    store.remove(&k, &lock).unwrap();
    assert!(store.get(&k).is_none());
    assert!(
        !t.0.join("python").exists(),
        "empty <eco>/<name>/<version> dirs are pruned"
    );
    store.remove(&k, &lock).unwrap(); // removing twice is a no-op
}

#[test]
fn keys_lists_every_version_and_ignores_internal_dirs() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    insert(&store, &key("pydantic", "1.10.0"), &[("a.py", "")]);
    insert(&store, &key("pydantic", "2.7.0"), &[("a.py", "")]);
    insert(&store, &key("attrs", "23.2.0"), &[("a.py", "")]);

    let versions: Vec<_> = store
        .keys()
        .unwrap()
        .into_iter()
        .map(|k| (k.name.as_str().to_string(), k.version))
        .collect();
    assert_eq!(
        versions,
        vec![
            ("attrs".to_string(), "23.2.0".to_string()),
            ("pydantic".to_string(), "1.10.0".to_string()),
            ("pydantic".to_string(), "2.7.0".to_string()),
        ]
    );
}

#[test]
fn external_links_counts_hardlinks_from_outside_the_store() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("six", "1.16.0");
    insert(&store, &k, &[("six.py", "a"), ("extra.py", "b")]);
    assert_eq!(store.external_links(&k).unwrap(), Some(0));

    // Simulate a venv hardlinking one file out of the store.
    let art = store.get(&k).unwrap();
    let venv_file = t.0.join("venv-six.py");
    fs::hard_link(art.root.join("six.py"), &venv_file).unwrap();
    assert_eq!(store.external_links(&k).unwrap(), Some(1));

    fs::remove_file(&venv_file).unwrap(); // "dead venv": the OS drops the refcount for us
    assert_eq!(store.external_links(&k).unwrap(), Some(0));
}

#[test]
fn keys_that_could_escape_the_store_are_rejected() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let lock = store.lock_shared().unwrap();
    for bad in ["..", ".staging", "a/b", "", ".hidden"] {
        assert!(
            store.stage(&key(bad, "1.0"), &lock).is_err(),
            "name {bad:?} must be rejected"
        );
        assert!(
            store.stage(&key("ok", bad), &lock).is_err(),
            "version {bad:?} must be rejected"
        );
        assert!(store.get(&key(bad, "1.0")).is_none());
    }
}

#[test]
fn shared_locks_coexist() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let a = store.lock_shared().unwrap();
    let b = store.lock_shared().unwrap();
    drop((a, b));
    let _x = store.lock_exclusive().unwrap(); // acquirable once the shared locks are gone
}

fn damage(file: &Path, body: &str) {
    fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap(); // what a root-run tool could do
    fs::write(file, body).unwrap();
}

#[test]
fn a_fresh_entry_verifies_and_a_flipped_byte_is_found() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("six", "1.17.0");
    insert(&store, &k, &[("six.py", "a = 1"), ("six/data.txt", "hello")]);
    let lock = store.lock_shared().unwrap();
    assert_eq!(store.verify(&k, &lock).unwrap(), Integrity::Intact);

    let root = store.get(&k).unwrap().root;
    damage(&root.join("six.py"), "a = 2");
    fs::set_permissions(root.join("six"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(root.join("six/data.txt")).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("new.py"), "").unwrap();
    assert_eq!(
        store.verify(&k, &lock).unwrap(),
        Integrity::Damaged {
            changed: vec!["six.py".into()],
            missing: vec!["six/data.txt".into()],
            extra: vec!["new.py".into()],
        }
    );
}

#[test]
fn an_entry_without_hashes_is_unverified_until_a_baseline_is_recorded() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("old", "1.0");
    insert(&store, &k, &[("old.py", "x")]);
    fs::remove_dir_all(t.0.join(".manifests")).unwrap(); // as if stored by a cairn without hashes
    let lock = store.lock_shared().unwrap();
    assert_eq!(store.verify(&k, &lock).unwrap(), Integrity::Unverified);
    store.record_baseline(&k, &lock).unwrap();
    assert_eq!(store.verify(&k, &lock).unwrap(), Integrity::Intact);
}

#[test]
fn removing_an_entry_removes_its_hashes_too() {
    let t = TempDir::new();
    let store = FsStore::open(&t.0).unwrap();
    let k = key("gone", "1.0");
    insert(&store, &k, &[("g.py", "x")]);
    assert!(t.0.join(".manifests/python/gone/1.0/py3-none-any.sha256").is_file());
    store.remove(&k, &store.lock_exclusive().unwrap()).unwrap();
    assert!(
        !t.0.join(".manifests/python").exists(),
        "empty manifest dirs are pruned"
    );
    assert!(store.keys().unwrap().is_empty(), ".manifests is not an ecosystem");
}
