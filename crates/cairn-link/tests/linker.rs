use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cairn_core::{
    EcosystemId, EnvRoot, FileAction, LinkMode, Linker, Materialization, PackageName, ProjectId, Store, StoreKey,
    StoredArtifact, Variant,
};
use cairn_core::{Receipt, Receipts};
use cairn_link::receipt::JsonReceipts;
use cairn_link::FsLinker;
use cairn_store::{force_remove_all, FsStore};

static N: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        Self::in_dir(&std::env::temp_dir())
    }
    fn in_dir(base: &Path) -> Self {
        let p = base.join(format!(
            "cairn-link-test-{}-{}",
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

fn key(name: &str) -> StoreKey {
    StoreKey {
        eco: EcosystemId::new("python"),
        name: PackageName::from_normalized(name.into()),
        version: "1.0".into(),
        variant: Variant("py3-none-any".into()),
    }
}

/// Commits `files` into a store under `store_dir` and returns the artifact.
fn artifact(store_dir: &Path, name: &str, files: &[(&str, &str)]) -> (FsStore, StoredArtifact) {
    let store = FsStore::open(store_dir).unwrap();
    let k = key(name);
    let lock = store.lock_shared().unwrap();
    let staging = store.stage(&k, &lock).unwrap();
    for (rel, body) in files {
        let p = staging.path.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    let art = store.commit(staging, &lock).unwrap();
    drop(lock);
    (store, art)
}

fn link(from: &str, to: &str) -> FileAction {
    FileAction::Link {
        from: from.into(),
        to: to.into(),
    }
}
fn mat(art: &StoredArtifact, actions: Vec<FileAction>) -> Materialization {
    Materialization {
        key: art.key.clone(),
        actions,
    }
}
fn new_env(t: &TempDir) -> EnvRoot {
    let root = t.0.join("venv");
    fs::create_dir_all(root.join("lib/site-packages")).unwrap();
    EnvRoot(root)
}
fn read(env: &EnvRoot, rel: &str) -> String {
    fs::read_to_string(env.0.join(rel)).unwrap()
}
fn ino(p: &Path) -> (u64, u64) {
    let m = fs::metadata(p).unwrap();
    (m.dev(), m.ino())
}

const SP: &str = "lib/site-packages";

// ───────────── modes ─────────────

#[test]
fn hardlink_shares_inodes_and_store_sees_the_links_come_and_go() {
    let t = TempDir::new();
    let (store, art) = artifact(&t.0.join("store"), "six", &[("six.py", "v1"), ("data/x.txt", "d")]);
    let env = new_env(&t);
    let m = mat(
        &art,
        vec![
            link("six.py", &format!("{SP}/six.py")),
            link("data/x.txt", &format!("{SP}/six/data/x.txt")),
        ],
    );

    let out = FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).unwrap();
    assert_eq!(out.mode, LinkMode::Hardlink);
    assert_eq!(ino(&art.root.join("six.py")), ino(&env.0.join(SP).join("six.py")));
    assert_eq!(store.external_links(&art.key).unwrap(), Some(2));

    FsLinker::default().remove(&env, &out).unwrap();
    // The "dead venv" case: the OS already released the references.
    assert_eq!(store.external_links(&art.key).unwrap(), Some(0));
    assert!(!env.0.join(SP).join("six.py").exists());
}

#[test]
fn symlink_points_at_the_store_with_an_absolute_target() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "attrs", &[("attrs.py", "A")]);
    let env = new_env(&t);
    let m = mat(&art, vec![link("attrs.py", &format!("{SP}/attrs.py"))]);

    let out = FsLinker::default().apply(&art, &env, &m, LinkMode::Symlink).unwrap();
    assert_eq!(out.mode, LinkMode::Symlink);
    let dst = env.0.join(SP).join("attrs.py");
    assert!(fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_link(&dst).unwrap(), art.root.join("attrs.py"));
    assert_eq!(read(&env, &format!("{SP}/attrs.py")), "A");
}

#[test]
fn copy_mode_is_independent_and_writable_even_from_a_readonly_store() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "rich", &[("rich.py", "R")]);
    let env = new_env(&t);
    let m = mat(&art, vec![link("rich.py", &format!("{SP}/rich.py"))]);

    let out = FsLinker::default().apply(&art, &env, &m, LinkMode::Copy).unwrap();
    assert_eq!(out.mode, LinkMode::Copy);
    let dst = env.0.join(SP).join("rich.py");
    assert_ne!(ino(&art.root.join("rich.py")), ino(&dst));
    assert_ne!(
        fs::metadata(&dst).unwrap().permissions().mode() & 0o200,
        0,
        "copy must be writable"
    );
}

#[test]
fn copy_and_write_actions_create_real_files_regardless_of_link_mode() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "click", &[("click-1.0.dist-info/RECORD", "rec")]);
    let env = new_env(&t);
    let m = mat(
        &art,
        vec![
            FileAction::Copy {
                from: "click-1.0.dist-info/RECORD".into(),
                to: format!("{SP}/click-1.0.dist-info/RECORD").into(),
            },
            FileAction::Write {
                to: "bin/click".into(),
                contents: b"#!/venv/bin/python\n".to_vec(),
                executable: true,
            },
        ],
    );
    FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).unwrap();

    let rec = env.0.join(SP).join("click-1.0.dist-info/RECORD");
    assert_ne!(
        ino(&art.root.join("click-1.0.dist-info/RECORD")),
        ino(&rec),
        "dist-info is copied, not linked"
    );
    let script = env.0.join("bin/click");
    assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(read(&env, "bin/click"), "#!/venv/bin/python\n");
}

// ───────────── fallback ─────────────

/// Only runs where /dev/shm exists on a different device than the temp dir.
fn cross_device_dirs() -> Option<(TempDir, TempDir)> {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        return None;
    }
    let a = TempDir::new();
    let b = TempDir::in_dir(shm);
    if fs::metadata(&a.0).unwrap().dev() == fs::metadata(&b.0).unwrap().dev() {
        eprintln!("skipping: /dev/shm shares a device with the temp dir");
        return None;
    }
    Some((a, b))
}

#[test]
fn hardlink_across_filesystems_falls_back_to_symlink() {
    let Some((env_dir, store_dir)) = cross_device_dirs() else {
        return;
    };
    let (_s, art) = artifact(&store_dir.0, "pkg", &[("a.py", "a"), ("b.py", "b")]);
    let env = new_env(&env_dir);
    let m = mat(
        &art,
        vec![link("a.py", &format!("{SP}/a.py")), link("b.py", &format!("{SP}/b.py"))],
    );

    let out = FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).unwrap();
    assert_eq!(out.mode, LinkMode::Symlink);
    for f in ["a.py", "b.py"] {
        assert!(
            fs::symlink_metadata(env.0.join(SP).join(f))
                .unwrap()
                .file_type()
                .is_symlink(),
            "one consistent mode per artifact"
        );
    }
}

#[test]
fn strict_linker_refuses_to_fall_back_and_leaves_nothing_behind() {
    let Some((env_dir, store_dir)) = cross_device_dirs() else {
        return;
    };
    let (_s, art) = artifact(&store_dir.0, "pkg", &[("a.py", "a")]);
    let env = new_env(&env_dir);
    let m = mat(&art, vec![link("a.py", &format!("{SP}/deep/a.py"))]);

    assert!(FsLinker::strict().apply(&art, &env, &m, LinkMode::Hardlink).is_err());
    assert!(
        !env.0.join(SP).join("deep").exists(),
        "directories created for the failed apply are rolled back"
    );
}

#[test]
fn fallbacks_only_go_downward() {
    // Requesting Copy must never "fall back" to symlink or hardlink, even if allowed in the list.
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a")]);
    let env = new_env(&t);
    let m = mat(&art, vec![link("a.py", &format!("{SP}/a.py"))]);
    let out = FsLinker::new(vec![LinkMode::Hardlink, LinkMode::Symlink])
        .apply(&art, &env, &m, LinkMode::Copy)
        .unwrap();
    assert_eq!(out.mode, LinkMode::Copy);
}

// ───────────── safety ─────────────

#[test]
fn path_traversal_and_absolute_paths_are_rejected_before_any_write() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "evil", &[("a.py", "a")]);
    let env = new_env(&t);
    let outside = t.0.join("outside.py");
    for to in [
        "../outside.py",
        "lib/../../outside.py",
        outside.to_str().unwrap(),
        "",
        "./x",
    ] {
        let m = mat(&art, vec![link("a.py", &format!("{SP}/ok.py")), link("a.py", to)]);
        assert!(
            FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).is_err(),
            "to={to:?}"
        );
        assert!(
            !env.0.join(SP).join("ok.py").exists(),
            "validation happens before the first write"
        );
    }
    let m = mat(&art, vec![link("../escape", &format!("{SP}/x.py"))]);
    assert!(
        FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).is_err(),
        "source traversal"
    );
    assert!(!outside.exists());
}

#[test]
fn refuses_to_write_through_a_symlinked_directory() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a")]);
    let env = new_env(&t);
    let outside = t.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, env.0.join(SP).join("trap")).unwrap();

    let m = mat(&art, vec![link("a.py", &format!("{SP}/trap/a.py"))]);
    assert!(FsLinker::default().apply(&art, &env, &m, LinkMode::Symlink).is_err());
    assert!(!outside.join("a.py").exists());
}

#[test]
fn symlinked_sources_are_rejected() {
    let t = TempDir::new();
    let store = FsStore::open(t.0.join("store")).unwrap();
    let k = key("p");
    let lock = store.lock_shared().unwrap();
    let staging = store.stage(&k, &lock).unwrap();
    symlink("/etc/passwd", staging.path.join("pw")).unwrap();
    let art = store.commit(staging, &lock).unwrap();
    let env = new_env(&t);
    let m = mat(&art, vec![link("pw", &format!("{SP}/pw"))]);
    assert!(FsLinker::default().apply(&art, &env, &m, LinkMode::Hardlink).is_err());
}

// ───────────── transactional behaviour ─────────────

#[test]
fn collision_with_another_package_fails_and_rolls_back_only_our_own_work() {
    let t = TempDir::new();
    let (_s1, a) = artifact(&t.0.join("s1"), "a", &[("init.py", "from-a"), ("only_a.py", "x")]);
    let (_s2, b) = artifact(&t.0.join("s2"), "b", &[("init.py", "from-b"), ("only_b.py", "y")]);
    let env = new_env(&t);
    let l = FsLinker::default();

    l.apply(
        &a,
        &env,
        &mat(&a, vec![link("init.py", &format!("{SP}/ns/__init__.py"))]),
        LinkMode::Hardlink,
    )
    .unwrap();

    // `b` ships the same path with different content; its first file is placed, then the collision hits.
    let mb = mat(
        &b,
        vec![
            link("only_b.py", &format!("{SP}/ns/only_b.py")),
            link("init.py", &format!("{SP}/ns/__init__.py")),
        ],
    );
    let err = l.apply(&b, &env, &mb, LinkMode::Hardlink).unwrap_err();
    assert!(err.0.contains("collision"), "{err:?}");

    assert!(
        !env.0.join(SP).join("ns/only_b.py").exists(),
        "b's partial work was rolled back"
    );
    assert_eq!(
        read(&env, &format!("{SP}/ns/__init__.py")),
        "from-a",
        "a's file is untouched"
    );
}

#[test]
fn reapplying_is_idempotent_and_does_not_get_rolled_back_by_a_later_failure() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a")]);
    let env = new_env(&t);
    let l = FsLinker::default();
    let m = mat(&art, vec![link("a.py", &format!("{SP}/p/a.py"))]);

    let first = l.apply(&art, &env, &m, LinkMode::Hardlink).unwrap();
    let second = l.apply(&art, &env, &m, LinkMode::Hardlink).unwrap();
    assert_eq!(first.files, second.files);
    assert!(second.dirs.is_empty(), "second run created no directories");

    // Now a re-apply that fails midway must not delete the files from the first, successful apply.
    let bad = mat(
        &art,
        vec![
            link("a.py", &format!("{SP}/p/a.py")),
            link("missing.py", &format!("{SP}/p/m.py")),
        ],
    );
    assert!(l.apply(&art, &env, &bad, LinkMode::Hardlink).is_err());
    assert_eq!(read(&env, &format!("{SP}/p/a.py")), "a");
}

#[test]
fn remove_prunes_only_directories_it_created_never_site_packages() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a")]);
    let env = new_env(&t);
    let l = FsLinker::default();
    let out = l
        .apply(
            &art,
            &env,
            &mat(&art, vec![link("a.py", &format!("{SP}/pkg/sub/a.py"))]),
            LinkMode::Hardlink,
        )
        .unwrap();
    assert_eq!(out.dirs.len(), 2);

    l.remove(&env, &out).unwrap();
    assert!(!env.0.join(SP).join("pkg").exists());
    assert!(env.0.join(SP).is_dir(), "pre-existing site-packages must survive");
    l.remove(&env, &out).unwrap(); // idempotent
}

#[test]
fn remove_keeps_directories_that_gained_other_content() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a")]);
    let env = new_env(&t);
    let l = FsLinker::default();
    let out = l
        .apply(
            &art,
            &env,
            &mat(&art, vec![link("a.py", &format!("{SP}/pkg/a.py"))]),
            LinkMode::Hardlink,
        )
        .unwrap();
    fs::write(env.0.join(SP).join("pkg/user_file.py"), "mine").unwrap();

    l.remove(&env, &out).unwrap();
    assert!(env.0.join(SP).join("pkg/user_file.py").exists());
}

#[test]
fn a_tampered_receipt_cannot_delete_outside_the_environment() {
    let t = TempDir::new();
    let env = new_env(&t);
    let victim = t.0.join("victim.txt");
    fs::write(&victim, "precious").unwrap();
    let evil = cairn_core::LinkOutcome {
        mode: LinkMode::Hardlink,
        files: vec!["../victim.txt".into()],
        dirs: vec![],
    };
    assert!(FsLinker::default().remove(&env, &evil).is_err());
    assert!(victim.exists());

    let outside = t.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("f"), "keep").unwrap();
    symlink(&outside, env.0.join("lib/trap")).unwrap();
    let evil = cairn_core::LinkOutcome {
        mode: LinkMode::Hardlink,
        files: vec!["lib/trap/f".into()],
        dirs: vec![],
    };
    assert!(FsLinker::default().remove(&env, &evil).is_err());
    assert!(outside.join("f").exists());
}

// ───────────── receipt ─────────────

#[test]
fn receipt_roundtrips_and_reports_installed_keys() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "six", &[("six.py", "s")]);
    let env = new_env(&t);
    let out = FsLinker::default()
        .apply(
            &art,
            &env,
            &mat(&art, vec![link("six.py", &format!("{SP}/six/six.py"))]),
            LinkMode::Hardlink,
        )
        .unwrap();

    assert_eq!(
        JsonReceipts.load(&env).unwrap(),
        Receipt::default(),
        "missing receipt = fresh env"
    );
    let mut r = Receipt::new(Some(ProjectId("proj-1".into())));
    r.record(art.key.clone(), out.clone());
    JsonReceipts.save(&env, &r).unwrap();

    let loaded = JsonReceipts.load(&env).unwrap();
    assert_eq!(loaded, r);
    assert_eq!(loaded.project_id, Some(ProjectId("proj-1".into())));
    assert!(loaded.installed().contains(&art.key));
    assert!(JsonReceipts.dangling(&env, &loaded).is_empty());
}

#[test]
fn receipt_detects_missing_files_and_dangling_symlinks() {
    let t = TempDir::new();
    let (_s, art) = artifact(&t.0.join("store"), "p", &[("a.py", "a"), ("b.py", "b")]);
    let env = new_env(&t);
    let out = FsLinker::default()
        .apply(
            &art,
            &env,
            &mat(
                &art,
                vec![link("a.py", &format!("{SP}/a.py")), link("b.py", &format!("{SP}/b.py"))],
            ),
            LinkMode::Symlink,
        )
        .unwrap();
    let mut r = Receipt::new(None);
    r.record(art.key.clone(), out);
    assert!(JsonReceipts.dangling(&env, &r).is_empty());

    fs::remove_file(env.0.join(SP).join("a.py")).unwrap(); // venv file deleted
    force_remove_all(&art.root).unwrap(); // store entry gone: b.py is now a dangling symlink
    let bad = JsonReceipts.dangling(&env, &r);
    assert_eq!(
        bad,
        vec![PathBuf::from(format!("{SP}/a.py")), PathBuf::from(format!("{SP}/b.py"))]
    );
}

#[test]
fn receipt_rejects_corrupt_and_future_versions_and_take_enables_removal() {
    let t = TempDir::new();
    let env = new_env(&t);
    fs::create_dir_all(env.0.join(".cairn")).unwrap();
    fs::write(JsonReceipts.path(&env), "{ not json").unwrap();
    assert!(JsonReceipts.load(&env).is_err());
    fs::write(
        JsonReceipts.path(&env),
        r#"{"version":99,"project_id":null,"entries":[]}"#,
    )
    .unwrap();
    assert!(JsonReceipts
        .load(&env)
        .unwrap_err()
        .0
        .contains("unsupported receipt version"));

    let mut r = Receipt::new(None);
    let k = key("x");
    r.record(
        k.clone(),
        cairn_core::LinkOutcome {
            mode: LinkMode::Copy,
            files: vec![],
            dirs: vec![],
        },
    );
    assert!(r.take(&k).is_some());
    assert!(r.take(&k).is_none());
    assert!(r.installed().is_empty());
}
