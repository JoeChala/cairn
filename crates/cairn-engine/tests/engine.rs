//! Engine behaviour against a *fake* ecosystem: no uv, no network, fully deterministic.
//! The real-uv path is covered by tests/e2e.rs.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cairn_core::{
    EcoError, Ecosystem, EcosystemId, EnvLayout, EnvOpts, EnvRoot, EnvState, FetchError, Fetcher, LinkMode, LockSet,
    LockedPackage, ManifestEditor, ManifestRef, Materialization, PackageName, ProjectOpts, Requirements, ResolveError,
    ResolveHints, Resolver, StoreKey, StoredArtifact, Variant,
};
use cairn_engine::{Engine, EngineError, Event, Options, Reporter, Silent};
use cairn_link::FsLinker;
use cairn_python::VenvLayout;
use cairn_registry::SqliteRegistry;
use cairn_store::{force_remove_all, FsStore};

const SP: &str = ".venv/lib/python3.12/site-packages";

// ───────────── the fake ecosystem ─────────────

struct World {
    specs: Mutex<Vec<String>>,
    version: Mutex<String>,
    fetches: AtomicUsize,
    fail_fetch_for: Mutex<Option<String>>,
    fail_add: AtomicBool,
}

impl World {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            specs: Mutex::new(Vec::new()),
            version: Mutex::new("1.0".into()),
            fetches: AtomicUsize::new(0),
            fail_fetch_for: Mutex::new(None),
            fail_add: AtomicBool::new(false),
        })
    }
    fn set_specs(&self, names: &[&str]) {
        *self.specs.lock().unwrap() = names.iter().map(|s| s.to_string()).collect();
    }
}

struct Fake {
    resolver: FakeResolver,
    fetcher: FakeFetcher,
    layout: FakeLayout,
    editor: FakeEditor,
}

impl Fake {
    fn new(w: &Arc<World>) -> Self {
        Self {
            resolver: FakeResolver(w.clone()),
            fetcher: FakeFetcher(w.clone()),
            layout: FakeLayout(VenvLayout::default()),
            editor: FakeEditor(w.clone()),
        }
    }
}

impl Ecosystem for Fake {
    fn id(&self) -> EcosystemId {
        EcosystemId::new("fake")
    }
    fn detect(&self, dir: &Path) -> Option<ManifestRef> {
        let path = dir.join("pyproject.toml");
        path.is_file().then(|| ManifestRef { eco: self.id(), path })
    }
    fn normalize_name(&self, raw: &str) -> PackageName {
        PackageName::from_normalized(raw.to_lowercase())
    }
    fn read_requirements(&self, m: &ManifestRef) -> Result<Requirements, EcoError> {
        Ok(Requirements {
            manifest: m.clone(),
            direct: vec![],
        })
    }
    fn validate(&self, _: &LockSet) -> Result<(), EcoError> {
        Ok(())
    }
    fn resolver(&self) -> &dyn Resolver {
        &self.resolver
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }
    fn env(&self) -> &dyn EnvLayout {
        &self.layout
    }
    fn editor(&self) -> &dyn ManifestEditor {
        &self.editor
    }
}

fn key(name: &str, version: &str) -> StoreKey {
    StoreKey {
        eco: EcosystemId::new("fake"),
        name: PackageName::from_normalized(name.into()),
        version: version.into(),
        variant: Variant("py3-none-any".into()),
    }
}

struct FakeResolver(Arc<World>);
impl Resolver for FakeResolver {
    fn resolve(&self, _: &Requirements, hints: &ResolveHints) -> Result<LockSet, ResolveError> {
        assert!(
            hints.env.is_some(),
            "the engine must say which environment it resolves for"
        );
        let version = self.0.version.lock().unwrap().clone();
        let mut set = LockSet::default();
        for name in self.0.specs.lock().unwrap().iter() {
            let k = key(name, &version);
            set.0.insert(
                k.clone(),
                LockedPackage {
                    key: k,
                    hashes: vec!["h".into()],
                },
            );
        }
        Ok(set)
    }
}

struct FakeFetcher(Arc<World>);
impl Fetcher for FakeFetcher {
    fn fetch(&self, pkg: &LockedPackage, env: &EnvRoot, staging: &Path) -> Result<(), FetchError> {
        assert!(env.0.join("pyvenv.cfg").is_file(), "fetch happens after the env exists");
        self.0.fetches.fetch_add(1, Ordering::SeqCst);
        let name = pkg.key.name.as_str();
        // Half-write something first, so a failure proves the staging dir is cleaned up.
        let pkg_dir = staging.join(name);
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("__init__.py"), format!("version={}", pkg.key.version)).unwrap();
        if self.0.fail_fetch_for.lock().unwrap().as_deref() == Some(name) {
            return Err(FetchError(format!("simulated network failure fetching {name}")));
        }
        let di = staging.join(format!("{name}-{}.dist-info", pkg.key.version));
        fs::create_dir_all(&di).unwrap();
        fs::write(di.join("METADATA"), "Name: x").unwrap();
        Ok(())
    }
}

struct FakeLayout(VenvLayout);
impl EnvLayout for FakeLayout {
    fn create(&self, root: &EnvRoot, _: &EnvOpts) -> Result<(), EcoError> {
        fs::create_dir_all(root.0.join("lib/python3.12/site-packages")).unwrap();
        fs::create_dir_all(root.0.join("bin")).unwrap();
        fs::write(root.0.join("pyvenv.cfg"), "home = /fake\n").unwrap();
        Ok(())
    }
    fn materialize(&self, env: &EnvRoot, art: &StoredArtifact) -> Result<Materialization, EcoError> {
        self.0.materialize(env, art)
    }
    fn scan(&self, root: &EnvRoot) -> Result<EnvState, EcoError> {
        self.0.scan(root)
    }
}

struct FakeEditor(Arc<World>);
impl ManifestEditor for FakeEditor {
    fn create(&self, dir: &Path, _: &ProjectOpts) -> Result<ManifestRef, EcoError> {
        let path = dir.join("pyproject.toml");
        fs::write(&path, "[project]\nname = \"x\"\n").unwrap();
        Ok(ManifestRef {
            eco: EcosystemId::new("fake"),
            path,
        })
    }
    fn add(&self, _: &ManifestRef, specs: &[String], _: &ProjectOpts) -> Result<(), ResolveError> {
        if self.0.fail_add.load(Ordering::SeqCst) {
            return Err(ResolveError::Conflict(cairn_core::Conflict {
                involved: vec![],
                explanation: "unsatisfiable".into(),
            }));
        }
        self.0.specs.lock().unwrap().extend(specs.iter().cloned());
        Ok(())
    }
}

// ───────────── rig ─────────────

static N: AtomicU64 = AtomicU64::new(0);

struct Rig {
    root: PathBuf,
    engine: Engine,
    w: Arc<World>,
}

impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cairn-engine-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("projects")).unwrap();
        let w = World::new();
        let engine = Engine::new(
            vec![Box::new(Fake::new(&w))],
            Box::new(FsStore::open(root.join("home/store")).unwrap()),
            Box::new(FsLinker::default()),
            Box::new(SqliteRegistry::open(root.join("home/registry.db")).unwrap()),
        );
        Self { root, engine, w }
    }
    fn project(&self, name: &str) -> PathBuf {
        let p = self.root.join("projects").join(name);
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn serve(&self, dir: &Path, specs: &[&str]) -> Result<cairn_engine::Report, EngineError> {
        let specs: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
        self.engine.serve(dir, &specs, &Options::default(), &Silent)
    }
    fn init(&self, dir: &Path) -> Result<cairn_engine::Report, EngineError> {
        self.engine.init(dir, &Options::default(), &Silent)
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = force_remove_all(&self.root);
    }
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap()
}

struct Recorder(Mutex<Vec<String>>);
impl Reporter for Recorder {
    fn event(&self, e: Event<'_>) {
        let s = match e {
            Event::CreatedManifest(_) => "manifest".to_string(),
            Event::Adding(s) => format!("add {}", s.join(",")),
            Event::CreatedEnv(_) => "env".to_string(),
            Event::Resolving => "resolve".to_string(),
            Event::Unlinking { name, version } => format!("unlink {name} {version}"),
            Event::Fetching { name, version } => format!("fetch {name} {version}"),
            Event::Linking { name, version } => format!("link {name} {version}"),
        };
        self.0.lock().unwrap().push(s);
    }
}

// ───────────── tests ─────────────

#[test]
fn serve_creates_manifest_env_and_links_packages_into_the_shared_store() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let r = rig.serve(&dir, &["alpha", "beta"]).unwrap();

    assert!(r.manifest_created && r.env_created);
    assert_eq!((r.total, r.fetched, r.linked, r.unlinked), (2, 2, 2, 0));
    assert_eq!(r.modes, vec![LinkMode::Hardlink]);
    assert!(dir.join("pyproject.toml").is_file());
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=1.0");

    // The venv file is a hardlink into the store (same inode, link count 2).
    let in_store = rig
        .engine
        .store()
        .get(&key("alpha", "1.0"))
        .unwrap()
        .root
        .join("alpha/__init__.py");
    let in_venv = dir.join(SP).join("alpha/__init__.py");
    assert_eq!(
        fs::metadata(&in_store).unwrap().ino(),
        fs::metadata(&in_venv).unwrap().ino()
    );
    assert_eq!(fs::metadata(&in_venv).unwrap().nlink(), 2);

    // Registry knows the project and exactly what it uses.
    let projects = rig.engine.registry().projects().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].project_dir, dir);
    assert_eq!(projects[0].id, r.project_id);
    let used = rig.engine.registry().referenced_keys(&r.project_id).unwrap();
    assert_eq!(
        used.into_iter().collect::<Vec<_>>(),
        vec![key("alpha", "1.0"), key("beta", "1.0")]
    );
    assert!(dir.join(".venv/.cairn/receipt.json").is_file());
}

#[test]
fn a_second_project_reuses_the_store_and_downloads_nothing() {
    let rig = Rig::new();
    rig.serve(&rig.project("a"), &["alpha", "beta"]).unwrap();
    assert_eq!(rig.w.fetches.load(Ordering::SeqCst), 2);

    let b = rig.project("b");
    rig.w.set_specs(&[]); // a fresh project starts empty
    let r = rig.serve(&b, &["alpha", "beta"]).unwrap();

    assert_eq!((r.fetched, r.linked), (0, 2), "linked from the store, not downloaded");
    assert_eq!(rig.w.fetches.load(Ordering::SeqCst), 2);
    assert_eq!(
        rig.engine.store().keys().unwrap().len(),
        2,
        "one copy per package version"
    );
    assert_eq!(rig.engine.registry().projects().unwrap().len(), 2);
    let f = rig
        .engine
        .store()
        .get(&key("alpha", "1.0"))
        .unwrap()
        .root
        .join("alpha/__init__.py");
    assert_eq!(fs::metadata(f).unwrap().nlink(), 3, "store + two venvs");
}

#[test]
fn running_again_changes_nothing() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    let r = rig.init(&dir).unwrap();
    assert_eq!((r.fetched, r.linked, r.unlinked), (0, 0, 0));
    assert!(!r.manifest_created && !r.env_created);
}

#[test]
fn an_upgrade_unlinks_the_old_version_first_so_the_new_files_do_not_collide() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=1.0");

    *rig.w.version.lock().unwrap() = "2.0".into();
    let rec = Recorder(Mutex::new(vec![]));
    let r = rig.engine.init(&dir, &Options::default(), &rec).unwrap();

    assert_eq!((r.unlinked, r.fetched, r.linked), (1, 1, 1));
    assert_eq!(
        rec.0.into_inner().unwrap(),
        ["resolve", "unlink alpha 1.0", "fetch alpha 2.0", "link alpha 2.0"]
    );
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=2.0");
    assert!(dir.join(SP).join("alpha-2.0.dist-info").is_dir() && !dir.join(SP).join("alpha-1.0.dist-info").exists());
    // The old version stays in the store for other projects (and for GC to decide about).
    assert_eq!(
        rig.engine.store().keys().unwrap(),
        vec![key("alpha", "1.0"), key("alpha", "2.0")]
    );
    let used = rig.engine.registry().referenced_keys(&r.project_id).unwrap();
    assert_eq!(used.into_iter().collect::<Vec<_>>(), vec![key("alpha", "2.0")]);
}

#[test]
fn a_dropped_dependency_is_unlinked_but_stays_in_the_store() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha", "beta"]).unwrap();
    rig.w.set_specs(&["alpha"]);
    let r = rig.init(&dir).unwrap();
    assert_eq!((r.unlinked, r.linked), (1, 0));
    assert!(!dir.join(SP).join("beta").exists());
    assert!(dir.join(SP).join("alpha").is_dir());
    assert!(rig.engine.store().get(&key("beta", "1.0")).is_some());
}

#[test]
fn init_needs_a_manifest_and_creates_nothing_without_one() {
    let rig = Rig::new();
    let dir = rig.project("empty");
    let err = rig.init(&dir).unwrap_err();
    assert!(matches!(err, EngineError::NoManifest(_)), "{err}");
    assert!(
        err.to_string().contains("cairn serve"),
        "the error says what to do instead"
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn init_sets_up_the_environment_for_an_existing_manifest() {
    let rig = Rig::new();
    let dir = rig.project("existing");
    fs::write(dir.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    rig.w.set_specs(&["gamma"]);
    let r = rig.init(&dir).unwrap();
    assert!(!r.manifest_created && r.env_created);
    assert_eq!(read(&dir, &format!("{SP}/gamma/__init__.py")), "version=1.0");
}

#[test]
fn serve_without_packages_or_manifest_creates_nothing_but_syncs_an_existing_project() {
    let rig = Rig::new();
    let empty = rig.project("empty");
    let err = rig.serve(&empty, &[]).unwrap_err();
    assert!(matches!(err, EngineError::NothingToServe), "{err}");
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);

    let proj = rig.project("proj");
    fs::write(proj.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    rig.w.set_specs(&["alpha"]);
    assert_eq!(rig.serve(&proj, &[]).unwrap().linked, 1);
}

#[test]
fn a_failed_first_serve_leaves_no_half_made_project_but_never_deletes_an_existing_manifest() {
    let rig = Rig::new();
    rig.w.fail_add.store(true, Ordering::SeqCst);

    let fresh = rig.project("fresh");
    let err = rig.serve(&fresh, &["nope"]).unwrap_err();
    assert!(matches!(err, EngineError::Resolve(ResolveError::Conflict(_))), "{err}");
    assert!(
        !fresh.join("pyproject.toml").exists(),
        "manifest we created is rolled back"
    );
    assert!(!fresh.join(".venv").exists());

    let existing = rig.project("existing");
    fs::write(existing.join("pyproject.toml"), "[project]\nname='mine'\n").unwrap();
    assert!(rig.serve(&existing, &["nope"]).is_err());
    assert_eq!(
        read(&existing, "pyproject.toml"),
        "[project]\nname='mine'\n",
        "the user's manifest is untouched"
    );
}

#[test]
fn a_failed_fetch_keeps_earlier_progress_leaves_no_partial_entry_and_a_rerun_finishes() {
    let rig = Rig::new();
    let dir = rig.project("app");
    *rig.w.fail_fetch_for.lock().unwrap() = Some("beta".into());

    let err = rig.serve(&dir, &["alpha", "beta"]).unwrap_err();
    assert!(matches!(err, EngineError::Fetch(_)), "{err}");

    // alpha made it all the way; beta left nothing behind.
    assert!(dir.join(SP).join("alpha").is_dir() && !dir.join(SP).join("beta").exists());
    assert_eq!(rig.engine.store().keys().unwrap(), vec![key("alpha", "1.0")]);
    assert_eq!(fs::read_dir(rig.root.join("home/store/.staging")).unwrap().count(), 0);
    let id = rig.engine.registry().projects().unwrap()[0].id.clone();
    assert_eq!(
        rig.engine.registry().referenced_keys(&id).unwrap().len(),
        1,
        "registry reflects what is really linked"
    );

    *rig.w.fail_fetch_for.lock().unwrap() = None;
    let r = rig.init(&dir).unwrap();
    assert_eq!((r.fetched, r.linked), (1, 1), "only the missing package is fetched");
    assert_eq!(rig.engine.registry().referenced_keys(&id).unwrap().len(), 2);
}

#[test]
fn only_one_cairn_may_work_on_a_project_at_a_time() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();

    let held = fs::OpenOptions::new()
        .write(true)
        .open(dir.join(".venv/.cairn/lock"))
        .unwrap();
    held.lock().unwrap();
    let err = rig.init(&dir).unwrap_err();
    assert!(matches!(err, EngineError::Busy(_)), "{err}");
    drop(held);
    assert!(rig.init(&dir).is_ok(), "released lock => works again");
}

#[test]
fn an_existing_dot_venv_that_is_not_a_venv_is_never_clobbered() {
    let rig = Rig::new();
    let dir = rig.project("app");
    fs::create_dir_all(dir.join(".venv")).unwrap();
    fs::write(dir.join(".venv/precious.txt"), "keep me").unwrap();
    let err = rig.serve(&dir, &["alpha"]).unwrap_err();
    assert!(matches!(err, EngineError::NotAnEnvironment(_)), "{err}");
    assert_eq!(read(&dir, ".venv/precious.txt"), "keep me");
}

#[test]
fn an_unsupported_language_is_reported_before_anything_happens() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let opts = Options {
        lang: Some("rust".into()),
        ..Options::default()
    };
    let err = rig.engine.serve(&dir, &["serde".into()], &opts, &Silent).unwrap_err();
    assert!(
        matches!(err, EngineError::UnsupportedLanguage(ref l) if l == "rust"),
        "{err}"
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn a_moved_project_keeps_its_identity_and_the_registry_follows_it() {
    let rig = Rig::new();
    let old = rig.project("old-name");
    let first = rig.serve(&old, &["alpha"]).unwrap();

    let new = rig.root.join("projects/new-name");
    fs::rename(&old, &new).unwrap();
    let again = rig.init(&new).unwrap();

    assert_eq!(first.project_id, again.project_id, "identity lives in the env receipt");
    let projects = rig.engine.registry().projects().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].project_dir, new);
    assert_eq!(
        again.linked, 0,
        "everything was already linked; the receipt uses relative paths"
    );
}

#[test]
fn symlink_requests_are_honoured_and_reported() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let opts = Options {
        link_mode: LinkMode::Symlink,
        ..Options::default()
    };
    let r = rig.engine.serve(&dir, &["alpha".into()], &opts, &Silent).unwrap();
    assert_eq!(r.modes, vec![LinkMode::Symlink]);
    assert!(fs::symlink_metadata(dir.join(SP).join("alpha/__init__.py"))
        .unwrap()
        .file_type()
        .is_symlink());
}
