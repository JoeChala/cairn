use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cairn_core::{
    plan_gc, EcosystemId, EnvRoot, FsProbe, GcPolicy, PackageName, ProjectId, ProjectRecord, Registry, StoreKey,
    Variant,
};
use cairn_registry::SqliteRegistry;

static N: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "cairn-registry-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const DAY: Duration = Duration::from_secs(86_400);

/// Whole seconds only: the registry stores seconds.
fn secs_ago(d: Duration) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()) - d
}

fn key(name: &str, version: &str) -> StoreKey {
    StoreKey {
        eco: EcosystemId::new("python"),
        name: PackageName::from_normalized(name.into()),
        version: version.into(),
        variant: Variant("py3-none-any".into()),
    }
}
fn project(id: &str, dir: &str, last_seen: SystemTime) -> ProjectRecord {
    ProjectRecord {
        id: ProjectId(id.into()),
        eco: EcosystemId::new("python"),
        project_dir: PathBuf::from(dir),
        env: EnvRoot(PathBuf::from(dir).join(".venv")),
        last_seen,
    }
}
fn set(keys: &[StoreKey]) -> BTreeSet<StoreKey> {
    keys.iter().cloned().collect()
}
fn pid(s: &str) -> ProjectId {
    ProjectId(s.into())
}

#[test]
fn upsert_and_list_roundtrip() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    assert!(r.projects().unwrap().is_empty());
    let a = project("a", "/work/a", secs_ago(DAY));
    let b = project("b", "/work/b", secs_ago(2 * DAY));
    r.upsert_project(&b).unwrap();
    r.upsert_project(&a).unwrap();

    let got = r.projects().unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(
        (
            got[0].id.clone(),
            got[0].project_dir.clone(),
            got[0].env.clone(),
            got[0].last_seen
        ),
        (a.id, a.project_dir, a.env, a.last_seen)
    );
    assert_eq!(got[1].id, b.id);
}

#[test]
fn upserting_the_same_id_updates_it_so_moved_projects_are_followed() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("a", "/old/a", secs_ago(10 * DAY))).unwrap();
    r.set_env_contents(&pid("a"), &set(&[key("six", "1.0")])).unwrap();

    r.upsert_project(&project("a", "/new/a", secs_ago(DAY))).unwrap();

    let got = r.projects().unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].project_dir, PathBuf::from("/new/a"));
    assert_eq!(got[0].env, EnvRoot(PathBuf::from("/new/a/.venv")));
    assert_eq!(
        r.referenced_keys(&pid("a")).unwrap(),
        set(&[key("six", "1.0")]),
        "moving keeps the project's entries"
    );
}

#[test]
fn a_new_id_at_an_existing_env_path_evicts_the_stale_record() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("old", "/work/p", secs_ago(30 * DAY)))
        .unwrap();
    r.set_env_contents(&pid("old"), &set(&[key("six", "1.0")])).unwrap();

    // The venv at /work/p/.venv was recreated and got a fresh id.
    r.upsert_project(&project("new", "/work/p", secs_ago(Duration::ZERO)))
        .unwrap();

    let ids: Vec<_> = r.projects().unwrap().into_iter().map(|p| p.id.0).collect();
    assert_eq!(ids, ["new"]);
    assert!(
        r.referenced_keys(&pid("old")).unwrap().is_empty(),
        "stale record's entries are gone too"
    );
}

#[test]
fn set_env_contents_replaces_rather_than_appends() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("a", "/work/a", secs_ago(DAY))).unwrap();

    r.set_env_contents(&pid("a"), &set(&[key("six", "1.0"), key("attrs", "23.2")]))
        .unwrap();
    assert_eq!(r.referenced_keys(&pid("a")).unwrap().len(), 2);

    r.set_env_contents(&pid("a"), &set(&[key("attrs", "24.1")])).unwrap();
    assert_eq!(r.referenced_keys(&pid("a")).unwrap(), set(&[key("attrs", "24.1")]));

    r.set_env_contents(&pid("a"), &BTreeSet::new()).unwrap();
    assert!(r.referenced_keys(&pid("a")).unwrap().is_empty());
}

#[test]
fn keys_roundtrip_every_field_and_distinguish_versions_and_variants() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("a", "/work/a", secs_ago(DAY))).unwrap();
    let mut native = key("numpy", "2.0.0");
    native.variant = Variant("cp312-cp312-manylinux_2_28_x86_64".into());
    let keys = set(&[key("numpy", "1.26.0"), key("numpy", "2.0.0"), native]);
    r.set_env_contents(&pid("a"), &keys).unwrap();
    assert_eq!(r.referenced_keys(&pid("a")).unwrap(), keys);
}

#[test]
fn shared_packages_are_found_by_reverse_lookup() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    for id in ["a", "b", "c"] {
        r.upsert_project(&project(id, &format!("/work/{id}"), secs_ago(DAY)))
            .unwrap();
    }
    r.set_env_contents(&pid("a"), &set(&[key("six", "1.0"), key("attrs", "23")]))
        .unwrap();
    r.set_env_contents(&pid("b"), &set(&[key("six", "1.0")])).unwrap();
    r.set_env_contents(&pid("c"), &set(&[key("six", "2.0")])).unwrap();

    assert_eq!(r.projects_using(&key("six", "1.0")).unwrap(), vec![pid("a"), pid("b")]);
    assert_eq!(r.projects_using(&key("six", "2.0")).unwrap(), vec![pid("c")]);
    assert!(r.projects_using(&key("six", "9.9")).unwrap().is_empty());
}

#[test]
fn forget_cascades_and_is_idempotent() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("a", "/work/a", secs_ago(DAY))).unwrap();
    r.upsert_project(&project("b", "/work/b", secs_ago(DAY))).unwrap();
    r.set_env_contents(&pid("a"), &set(&[key("six", "1.0")])).unwrap();
    r.set_env_contents(&pid("b"), &set(&[key("six", "1.0")])).unwrap();

    r.forget(&pid("a")).unwrap();
    r.forget(&pid("a")).unwrap();
    r.forget(&pid("never-existed")).unwrap();

    assert_eq!(r.projects().unwrap().len(), 1);
    assert!(r.referenced_keys(&pid("a")).unwrap().is_empty());
    assert_eq!(
        r.projects_using(&key("six", "1.0")).unwrap(),
        vec![pid("b")],
        "b is unaffected"
    );
}

#[test]
fn unknown_projects_are_errors_not_silent_noops() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    assert!(r.set_env_contents(&pid("ghost"), &set(&[key("six", "1.0")])).is_err());
    assert!(r.touch(&pid("ghost")).is_err());
    assert!(
        r.referenced_keys(&pid("ghost")).unwrap().is_empty(),
        "reading an unknown project is just empty"
    );
}

#[test]
fn touch_moves_last_seen_forward() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("a", "/work/a", secs_ago(90 * DAY))).unwrap();
    r.touch(&pid("a")).unwrap();
    let seen = r.projects().unwrap()[0].last_seen;
    assert!(SystemTime::now().duration_since(seen).unwrap() < Duration::from_secs(5));

    let t = secs_ago(3 * DAY);
    r.touch_at(&pid("a"), t).unwrap();
    assert_eq!(r.projects().unwrap()[0].last_seen, t);
}

#[test]
fn data_persists_across_reopen_and_parent_dirs_are_created() {
    let t = TempDir::new();
    let path = t.0.join("nested/dir/registry.db");
    {
        let r = SqliteRegistry::open(&path).unwrap();
        r.upsert_project(&project("a", "/work/a", secs_ago(DAY))).unwrap();
        r.set_env_contents(&pid("a"), &set(&[key("six", "1.0")])).unwrap();
    }
    let r = SqliteRegistry::open(&path).unwrap();
    assert_eq!(r.projects().unwrap().len(), 1);
    assert_eq!(r.referenced_keys(&pid("a")).unwrap(), set(&[key("six", "1.0")]));
}

#[test]
fn refuses_a_database_from_a_newer_cairn() {
    let t = TempDir::new();
    let path = t.0.join("registry.db");
    drop(SqliteRegistry::open(&path).unwrap());
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("PRAGMA user_version = 99;").unwrap();
    drop(raw);
    let err = SqliteRegistry::open(&path).err().expect("must refuse");
    assert!(err.0.contains("newer"), "{err:?}");
}

#[test]
fn concurrent_writers_from_separate_handles_do_not_lose_updates_or_hit_locked_errors() {
    let t = TempDir::new();
    let path = Arc::new(t.0.join("registry.db"));
    SqliteRegistry::open(&*path).unwrap(); // create schema once

    let threads: Vec<_> = (0..4)
        .map(|w| {
            let path = Arc::clone(&path);
            std::thread::spawn(move || {
                let r = SqliteRegistry::open(&*path).unwrap(); // each worker = its own connection, like its own process
                for i in 0..25 {
                    let id = format!("w{w}-p{i}");
                    r.upsert_project(&project(&id, &format!("/work/{id}"), secs_ago(DAY)))
                        .unwrap();
                    r.set_env_contents(&pid(&id), &set(&[key("six", "1.0"), key(&format!("pkg{w}"), "1")]))
                        .unwrap();
                }
            })
        })
        .collect();
    for th in threads {
        th.join().unwrap();
    }

    let r = SqliteRegistry::open(&*path).unwrap();
    assert_eq!(r.projects().unwrap().len(), 100);
    assert_eq!(r.projects_using(&key("six", "1.0")).unwrap().len(), 100);
}

// ───────────── end to end with the core GC planner ─────────────

struct Probe {
    alive: BTreeSet<String>,
}
impl FsProbe for Probe {
    fn project_alive(&self, p: &ProjectRecord) -> bool {
        self.alive.contains(&p.id.0)
    }
    fn entry_age(&self, _: &StoreKey) -> Duration {
        365 * DAY
    }
}

#[test]
fn registry_feeds_plan_gc_end_to_end() {
    let r = SqliteRegistry::open_in_memory().unwrap();
    r.upsert_project(&project("live", "/work/live", secs_ago(DAY))).unwrap();
    r.upsert_project(&project("dead", "/work/dead", secs_ago(90 * DAY)))
        .unwrap();
    r.upsert_project(&project("recent-but-missing", "/work/rm", secs_ago(2 * DAY)))
        .unwrap();

    let (shared, dead_only, rm_only, orphan) = (
        key("shared", "1"),
        key("dead-only", "1"),
        key("rm-only", "1"),
        key("orphan", "1"),
    );
    r.set_env_contents(&pid("live"), &set(std::slice::from_ref(&shared)))
        .unwrap();
    r.set_env_contents(&pid("dead"), &set(&[shared.clone(), dead_only.clone()]))
        .unwrap();
    r.set_env_contents(&pid("recent-but-missing"), &set(std::slice::from_ref(&rm_only)))
        .unwrap();

    let projects = r.projects().unwrap();
    let refs = |id: &ProjectId| r.referenced_keys(id).unwrap();
    let all = vec![shared.clone(), dead_only.clone(), rm_only.clone(), orphan.clone()];
    let policy = GcPolicy {
        project_ttl: 30 * DAY,
        entry_grace: DAY,
    };
    let probe = Probe {
        alive: ["live".to_string()].into(),
    };

    let plan = plan_gc(&projects, &refs, &all, &|_| Some(0), &probe, &policy, SystemTime::now());

    assert_eq!(
        plan.dead_projects,
        vec![pid("dead")],
        "missing + past TTL => dead; missing but recent => kept"
    );
    let mut removable = plan.removable.clone();
    removable.sort();
    let mut expected = vec![dead_only, orphan];
    expected.sort();
    assert_eq!(
        removable, expected,
        "shared stays (live uses it), rm-only stays (project still within TTL)"
    );

    // The engine would now forget dead projects; afterwards nothing references dead-only.
    for id in &plan.dead_projects {
        r.forget(id).unwrap();
    }
    assert_eq!(r.projects().unwrap().len(), 2);
}
