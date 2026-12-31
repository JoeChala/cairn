//! Engine behaviour against a *fake* ecosystem: no uv, no network, fully deterministic.
//! The real-uv path is covered by tests/e2e.rs.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cairn_core::{
    EcoError, Ecosystem, EcosystemId, EnvLayout, EnvOpts, EnvRoot, FetchError, Fetcher, LinkMode, LockSet,
    LockedPackage, ManifestEditor, ManifestRef, Materialization, PackageName, ProjectOpts, Receipts, Requirements,
    ResolveError, ResolveHints, Resolver, StoreKey, StoredArtifact, Variant,
};
use cairn_engine::{
    AbortDecider, AdoptOptions, AdoptOutcome, AutoDecider, Engine, EngineError, Event, FileAuditLog, FindingKind,
    GcOptions, Options, Reporter, Silent,
};
use cairn_link::receipt::JsonReceipts;
use cairn_link::FsLinker;
use cairn_python::VenvLayout;
use cairn_registry::SqliteRegistry;
use cairn_store::{force_remove_all, FsStore};

/// Where the fake ecosystem's adopt keeps the old environment.
const BACKUP_DIR: &str = ".venv.pre-cairn";
const SP: &str = ".venv/lib/python3.12/site-packages";

// ───────────── the fake ecosystem ─────────────

struct World {
    specs: Mutex<Vec<String>>,
    version: Mutex<String>,
    fetches: AtomicUsize,
    /// Downloads running right now, and the most there ever were at once.
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    /// What `accepts` answers: `None` = cannot tell, otherwise yes for exactly these versions.
    accepts: Mutex<Option<Vec<String>>>,
    fail_fetch_for: Mutex<Option<String>>,
    fail_add: AtomicBool,
    /// While set, resolving conflicts until the manifest was given exactly this spec.
    fix: Mutex<Option<String>>,
    /// The dependency group of every add/remove the editor was asked for.
    groups: Mutex<Vec<Option<String>>>,
}

impl World {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            specs: Mutex::new(Vec::new()),
            version: Mutex::new("1.0".into()),
            fetches: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            accepts: Mutex::new(None),
            fail_fetch_for: Mutex::new(None),
            fail_add: AtomicBool::new(false),
            fix: Mutex::new(None),
            groups: Mutex::new(Vec::new()),
        })
    }
    fn set_specs(&self, names: &[&str]) {
        *self.specs.lock().unwrap() = names.iter().map(|s| s.to_string()).collect();
    }
}

struct Fake {
    w: Arc<World>,
    resolver: FakeResolver,
    fetcher: FakeFetcher,
    layout: FakeLayout,
    editor: FakeEditor,
}

impl Fake {
    fn new(w: &Arc<World>) -> Self {
        Self {
            w: w.clone(),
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

    fn env_dir(&self) -> &str {
        ".venv"
    }
    fn accepts(&self, _dir: &Path, _env: &Path, key: &StoreKey, _offline: bool) -> cairn_core::Accepts {
        match &*self.w.accepts.lock().unwrap() {
            None => cairn_core::Accepts::Unknown("cannot tell".into()),
            Some(v) if v.contains(&key.version) => cairn_core::Accepts::Yes,
            Some(_) => cairn_core::Accepts::No,
        }
    }
    fn is_environment(&self, path: &Path) -> bool {
        path.join("pyvenv.cfg").is_file()
    }
    fn manifest_name(&self) -> &str {
        "pyproject.toml"
    }
    fn foreign_packages(&self, env: &Path) -> usize {
        cairn_python::foreign_packages(env)
    }
    fn other_manifest(&self, dir: &Path) -> Option<&str> {
        dir.join("package.json").is_file().then_some("package.json")
    }
    fn foreign_locks(&self) -> &[&str] {
        &["poetry.lock"]
    }
    fn import_source(&self, dir: &Path) -> Option<PathBuf> {
        let f = dir.join("requirements.txt");
        f.is_file().then_some(f)
    }
    fn parse_import(&self, file: &Path) -> Result<Vec<String>, EcoError> {
        cairn_python::parse_requirements_file(file)
    }
    fn skip_dirs(&self) -> &[&str] {
        &["node_modules", "target"]
    }
    fn export_line(&self, key: &StoreKey) -> String {
        format!("{}=={}", key.name.as_str(), key.version)
    }

    fn propose(&self, _: &cairn_core::Conflict, _: &Requirements) -> Vec<cairn_core::Proposal> {
        match self.w.fix.lock().unwrap().as_deref() {
            // A proposal that offers "alpha>=2" regardless of what the world really wants.
            Some(_) => vec![cairn_core::Proposal {
                change: cairn_core::ManifestChange::Override(cairn_core::Requirement {
                    name: self.normalize_name("alpha"),
                    spec: ">=2".into(),
                }),
                reason: "alpha must be at least 2".into(),
            }],
            None => Vec::new(),
        }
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
        if let Some(fix) = self.0.fix.lock().unwrap().as_ref() {
            if !self.0.specs.lock().unwrap().contains(fix) {
                return Err(ResolveError::Conflict(cairn_core::Conflict {
                    involved: vec![],
                    explanation: "alpha is pinned too low".into(),
                }));
            }
        }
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
        let now = self.0.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(30)); // long enough for the others to start
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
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
    fn remove(&self, m: &ManifestRef, names: &[String], o: &ProjectOpts) -> Result<(), ResolveError> {
        self.0.groups.lock().unwrap().push(o.group.clone());
        self.0.specs.lock().unwrap().retain(|s| !names.contains(s));
        let mut text = fs::read_to_string(&m.path).unwrap_or_default();
        for n in names {
            text.push_str(&format!("# removed {n}\n"));
        }
        fs::write(&m.path, text).unwrap();
        Ok(())
    }
    fn upgrade(&self, _: &ManifestRef, _: &[String], _: &ProjectOpts) -> Result<(), ResolveError> {
        *self.0.version.lock().unwrap() = "2.0".into();
        Ok(())
    }
    fn add(&self, m: &ManifestRef, specs: &[String], o: &ProjectOpts) -> Result<(), ResolveError> {
        self.0.groups.lock().unwrap().push(o.group.clone());
        if self.0.fail_add.load(Ordering::SeqCst) {
            return Err(ResolveError::Conflict(cairn_core::Conflict {
                involved: vec![],
                explanation: "unsatisfiable".into(),
            }));
        }
        self.0.specs.lock().unwrap().extend(specs.iter().cloned());
        let mut text = fs::read_to_string(&m.path).unwrap_or_default();
        for spec in specs {
            text.push_str(&format!("# added {spec}\n"));
        }
        fs::write(&m.path, text).unwrap();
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
        Self::new_with(|e| e)
    }
    fn new_with(tune: impl FnOnce(Engine) -> Engine) -> Self {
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
            Box::new(JsonReceipts),
            Box::new(SqliteRegistry::open(root.join("home/registry.db")).unwrap()),
        );
        let engine = tune(engine);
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
            Event::Fetching { name, version, .. } => format!("fetch {name} {version}"),
            Event::Adopting(_) | Event::Removing(_) | Event::Upgrading(_) | Event::Checking { .. } => return,
            Event::Fetched { .. } => return, // timing detail; sequences are asserted without it
            Event::Linking { name, version } => format!("link {name} {version}"),
            Event::ApplyingProposal(why) => format!("fix {why}"),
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
fn downloads_overlap_and_one_failure_keeps_every_earlier_package() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let names = ["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"];
    *rig.w.fail_fetch_for.lock().unwrap() = Some("p6".into());

    let err = rig.serve(&dir, &names).unwrap_err();
    assert!(matches!(err, EngineError::Fetch(_)), "{err}");
    let peak = rig.w.peak.load(Ordering::SeqCst);
    assert!(
        (2..=4).contains(&peak),
        "downloads should overlap, but never more than 4: {peak}"
    );
    for n in &names[..5] {
        assert!(
            dir.join(SP).join(n).is_dir(),
            "{n} comes before the failure, so it is linked"
        );
    }
    assert!(!dir.join(SP).join("p6").exists());
    assert_eq!(fs::read_dir(rig.root.join("home/store/.staging")).unwrap().count(), 0);

    *rig.w.fail_fetch_for.lock().unwrap() = None;
    let r = rig.init(&dir).unwrap();
    assert_eq!(r.linked, 3, "p6 to p8 are left");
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
        // Downloads start before anything is unlinked (they run side by side); what must hold is unlink before link.
        ["resolve", "fetch alpha 2.0", "unlink alpha 1.0", "link alpha 2.0"]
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

// ───────────── gc and ls ─────────────

/// Entry age is judged from file mtimes; make sure "now" is strictly later than the commit.
fn let_entries_age() {
    std::thread::sleep(Duration::from_millis(30));
}

fn eager() -> GcOptions {
    GcOptions {
        entry_grace: Duration::ZERO,
        ..GcOptions::default()
    }
}

/// alpha is used by the project; beta was installed, then dropped, so only the store still has it.
fn app_with_an_orphaned_beta(rig: &Rig) -> PathBuf {
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha", "beta"]).unwrap();
    rig.w.set_specs(&["alpha"]);
    rig.init(&dir).unwrap();
    let_entries_age();
    dir
}

#[test]
fn gc_removes_only_what_nothing_references_and_a_dry_run_changes_nothing() {
    let rig = Rig::new();
    let dir = app_with_an_orphaned_beta(&rig);

    let dry = rig
        .engine
        .gc(&GcOptions {
            dry_run: true,
            ..eager()
        })
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(
        dry.removed.iter().map(|r| r.key.clone()).collect::<Vec<_>>(),
        vec![key("beta", "1.0")]
    );
    assert!(dry.reclaimed_bytes() > 0);
    assert_eq!(rig.engine.store().keys().unwrap().len(), 2, "dry run removes nothing");

    let real = rig.engine.gc(&eager()).unwrap();
    assert_eq!(real.removed.len(), 1);
    assert_eq!(real.kept, 1);
    assert_eq!(rig.engine.store().keys().unwrap(), vec![key("alpha", "1.0")]);
    assert_eq!(
        read(&dir, &format!("{SP}/alpha/__init__.py")),
        "version=1.0",
        "the live venv is untouched"
    );

    assert!(
        rig.engine.gc(&eager()).unwrap().removed.is_empty(),
        "a second run has nothing to do"
    );
}

#[test]
fn the_grace_period_protects_fresh_entries() {
    let rig = Rig::new();
    app_with_an_orphaned_beta(&rig);
    let r = rig.engine.gc(&GcOptions::default()).unwrap(); // default grace: one day
    assert!(r.removed.is_empty());
    assert_eq!(r.kept, 2);
}

#[test]
fn references_come_from_the_receipt_even_if_the_registry_forgot_them() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let report = rig.serve(&dir, &["alpha"]).unwrap();
    // Simulate a registry that is behind (e.g. a crash between linking and recording).
    rig.engine
        .registry()
        .set_env_contents(&report.project_id, &Default::default())
        .unwrap();
    let_entries_age();

    let r = rig.engine.gc(&eager()).unwrap();
    assert!(r.removed.is_empty(), "the venv's own receipt still protects alpha");
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=1.0");
}

#[test]
fn an_entry_hardlinked_by_an_unknown_venv_is_kept_until_that_link_is_gone() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    rig.w.set_specs(&[]);
    rig.init(&dir).unwrap(); // alpha is now unreferenced by anything cairn knows about
    let_entries_age();

    let stray = rig.root.join("some-other-venv-file.py");
    let in_store = rig
        .engine
        .store()
        .get(&key("alpha", "1.0"))
        .unwrap()
        .root
        .join("alpha/__init__.py");
    fs::hard_link(&in_store, &stray).unwrap();

    assert!(
        rig.engine.gc(&eager()).unwrap().removed.is_empty(),
        "the kernel link count vetoes removal"
    );
    fs::remove_file(&stray).unwrap();
    assert_eq!(rig.engine.gc(&eager()).unwrap().removed.len(), 1);
}

#[test]
fn an_upgrade_leaves_the_old_version_for_gc_without_breaking_the_venv() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    *rig.w.version.lock().unwrap() = "2.0".into();
    rig.init(&dir).unwrap();
    let_entries_age();

    let r = rig.engine.gc(&eager()).unwrap();
    assert_eq!(
        r.removed.iter().map(|x| x.key.clone()).collect::<Vec<_>>(),
        vec![key("alpha", "1.0")]
    );
    assert_eq!(rig.engine.store().keys().unwrap(), vec![key("alpha", "2.0")]);
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=2.0");
}

#[test]
fn ls_reports_who_uses_each_entry_and_what_gc_would_reclaim() {
    let rig = Rig::new();
    let a = rig.project("a");
    rig.serve(&a, &["alpha", "beta"]).unwrap();
    rig.w.set_specs(&["alpha"]);
    rig.init(&a).unwrap(); // a drops beta
    rig.serve(&rig.project("b"), &["alpha"]).unwrap();
    let_entries_age();

    let rows = rig.engine.list(GcOptions::default().project_ttl).unwrap();
    let row = |name: &str| rows.iter().find(|r| r.key.name.as_str() == name).unwrap();
    assert_eq!((row("alpha").used_by, row("alpha").unused), (2, false));
    assert_eq!((row("beta").used_by, row("beta").unused), (0, true));
    assert!(row("alpha").bytes > 0);
}

// ───────────── dead projects ─────────────

/// Treat every vanished project as past its TTL (and entries as past their grace period).
fn impatient() -> GcOptions {
    GcOptions {
        project_ttl: Duration::ZERO,
        entry_grace: Duration::ZERO,
        dry_run: false,
    }
}

/// Projects `a` (alpha, beta) and `b` (alpha): beta is used only by `a`.
fn two_projects(rig: &Rig) -> (PathBuf, PathBuf) {
    let a = rig.project("a");
    rig.serve(&a, &["alpha", "beta"]).unwrap();
    let b = rig.project("b");
    rig.w.set_specs(&[]); // the fake's specs are global; b starts from nothing
    rig.serve(&b, &["alpha"]).unwrap();
    let_entries_age();
    (a, b)
}

fn project_dirs(rig: &Rig) -> Vec<PathBuf> {
    rig.engine
        .registry()
        .projects()
        .unwrap()
        .into_iter()
        .map(|p| p.project_dir)
        .collect()
}

#[test]
fn a_vanished_project_past_its_ttl_is_forgotten_and_only_its_exclusive_packages_are_reclaimed() {
    let rig = Rig::new();
    let (a, b) = two_projects(&rig);
    fs::remove_dir_all(&a).unwrap();

    let r = rig.engine.gc(&impatient()).unwrap();
    assert_eq!(
        r.dead_projects
            .iter()
            .map(|p| p.project_dir.clone())
            .collect::<Vec<_>>(),
        vec![a]
    );
    assert_eq!(
        r.removed.iter().map(|x| x.key.clone()).collect::<Vec<_>>(),
        vec![key("beta", "1.0")]
    );
    assert_eq!(
        rig.engine.store().keys().unwrap(),
        vec![key("alpha", "1.0")],
        "b still uses alpha"
    );
    assert_eq!(project_dirs(&rig), vec![b.clone()]);
    assert_eq!(read(&b, &format!("{SP}/alpha/__init__.py")), "version=1.0");
}

#[test]
fn a_recently_vanished_project_keeps_protecting_its_packages_until_the_ttl_passes() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::remove_dir_all(&a).unwrap(); // e.g. an unmounted drive or a folder about to be restored

    let r = rig
        .engine
        .gc(&GcOptions {
            entry_grace: Duration::ZERO,
            ..GcOptions::default()
        })
        .unwrap();
    assert!(
        r.dead_projects.is_empty() && r.removed.is_empty(),
        "still within the 30 day TTL"
    );
    assert_eq!(project_dirs(&rig).len(), 2);
}

#[test]
fn a_dry_run_reports_dead_projects_without_forgetting_them() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::remove_dir_all(&a).unwrap();
    let r = rig
        .engine
        .gc(&GcOptions {
            dry_run: true,
            ..impatient()
        })
        .unwrap();
    assert_eq!((r.dead_projects.len(), r.removed.len()), (1, 1));
    assert_eq!(project_dirs(&rig).len(), 2);
    assert_eq!(rig.engine.store().keys().unwrap().len(), 2);
}

#[test]
fn a_deleted_venv_makes_a_project_dead_even_if_the_project_folder_remains() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::remove_dir_all(a.join(".venv")).unwrap();
    assert!(a.join("pyproject.toml").exists());

    let r = rig.engine.gc(&impatient()).unwrap();
    assert_eq!(r.dead_projects.len(), 1);
    assert_eq!(r.removed.len(), 1, "beta, which only the deleted venv used");
}

#[test]
fn a_venv_recreated_by_something_else_is_dead_to_cairn_because_it_links_nothing() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::remove_dir_all(a.join(".venv/.cairn")).unwrap(); // a plain `uv venv` over the top would do this
    assert_eq!(rig.engine.gc(&impatient()).unwrap().dead_projects.len(), 1);
}

#[test]
fn an_env_whose_receipt_names_another_project_makes_this_record_stale() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    let env = EnvRoot(a.join(".venv"));
    JsonReceipts
        .save(
            &env,
            &cairn_core::Receipt::new(Some(cairn_core::ProjectId("someone-else".into()))),
        )
        .unwrap();
    assert_eq!(rig.engine.gc(&impatient()).unwrap().dead_projects.len(), 1);
}

#[test]
fn an_unreadable_receipt_counts_as_alive_so_packages_are_never_reclaimed_on_a_guess() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::write(a.join(".venv/.cairn/receipt.json"), "{ corrupt").unwrap();

    let r = rig.engine.gc(&impatient()).unwrap();
    assert!(r.dead_projects.is_empty() && r.removed.is_empty());
    assert_eq!(rig.engine.store().keys().unwrap().len(), 2);
}

#[test]
fn a_project_that_deleted_its_manifest_but_kept_its_venv_is_still_alive() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    fs::remove_file(a.join("pyproject.toml")).unwrap();
    let r = rig.engine.gc(&impatient()).unwrap();
    assert!(
        r.dead_projects.is_empty() && r.removed.is_empty(),
        "the venv still works, so it still counts"
    );
}

// ───────────── doctor ─────────────

#[test]
fn doctor_finds_nothing_wrong_with_a_healthy_setup() {
    let rig = Rig::new();
    two_projects(&rig);
    let r = rig.engine.doctor(false).unwrap();
    assert_eq!(r.projects_checked, 2);
    assert!(r.is_healthy(), "{:?}", r.findings);
}

#[test]
fn doctor_repairs_registry_drift_from_the_receipt() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    let id = rig
        .engine
        .registry()
        .projects()
        .unwrap()
        .into_iter()
        .find(|p| p.project_dir == a)
        .unwrap()
        .id;
    rig.engine
        .registry()
        .set_env_contents(&id, &Default::default())
        .unwrap();

    let looked = rig.engine.doctor(false).unwrap();
    assert_eq!(looked.findings.len(), 1);
    assert_eq!(
        looked.findings[0].kind,
        FindingKind::RegistryDrift {
            registry: 0,
            receipt: 2
        }
    );
    assert!(!looked.findings[0].fixed);
    assert_eq!(
        rig.engine.registry().referenced_keys(&id).unwrap().len(),
        0,
        "report-only changes nothing"
    );

    let fixed = rig.engine.doctor(true).unwrap();
    assert!(fixed.findings[0].fixed && fixed.unresolved() == 0);
    assert_eq!(rig.engine.registry().referenced_keys(&id).unwrap().len(), 2);
    assert!(rig.engine.doctor(false).unwrap().is_healthy());
}

#[test]
fn doctor_reports_without_fix_and_leaves_an_environment_that_is_gone_for_gc() {
    let rig = Rig::new();
    let (a, _b) = two_projects(&rig);
    let alpha = a.join(format!("{SP}/alpha/__init__.py"));

    fs::remove_file(&alpha).unwrap(); // a linked file vanished from the venv
    let r = rig.engine.doctor(false).unwrap();
    assert!(matches!(r.findings[0].kind, FindingKind::Dangling(1)));
    assert_eq!(r.unresolved(), 1);
    assert!(!alpha.exists(), "report-only changes nothing");

    fs::remove_dir_all(a.join(".venv")).unwrap();
    let r = rig.engine.doctor(true).unwrap();
    assert!(
        r.findings.iter().any(|f| f.kind == FindingKind::EnvGone && !f.fixed),
        "nothing to repair there"
    );
    assert_eq!(
        rig.engine.registry().projects().unwrap().len(),
        2,
        "the registry row is left for gc"
    );
}

#[test]
fn doctor_fix_relinks_a_vanished_file_and_refetches_an_entry_the_store_lost() {
    let rig = Rig::new();
    let (a, b) = two_projects(&rig);
    let alpha = a.join(format!("{SP}/alpha/__init__.py"));
    fs::remove_file(&alpha).unwrap();

    let r = rig.engine.doctor(true).unwrap();
    assert!(r.findings.iter().all(|f| f.fixed), "{:?}", r.findings);
    assert_eq!(fs::read_to_string(&alpha).unwrap(), "version=1.0");

    // alpha's store entry is lost; both projects still hold their own hardlinked files
    cairn_store::force_remove_all(&rig.root.join("home/store/fake/alpha")).unwrap();
    assert!(rig
        .engine
        .doctor(false)
        .unwrap()
        .findings
        .iter()
        .any(|f| matches!(f.kind, FindingKind::MissingFromStore(_))));
    let before = rig.w.fetches.load(std::sync::atomic::Ordering::SeqCst);
    let r = rig.engine.doctor(true).unwrap();
    assert!(r.findings.iter().all(|f| f.fixed), "{:?}", r.findings);
    assert_eq!(
        rig.w.fetches.load(std::sync::atomic::Ordering::SeqCst),
        before + 1,
        "fetched once for both projects"
    );
    assert!(rig.engine.store().get(&key("alpha", "1.0")).is_some());
    assert_eq!(read(&b, &format!("{SP}/alpha/__init__.py")), "version=1.0");
    assert!(rig.engine.doctor(false).unwrap().is_healthy());
}

#[test]
fn plain_init_also_heals_what_doctor_would_report() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    let f = dir.join(format!("{SP}/alpha/__init__.py"));
    fs::remove_file(&f).unwrap();

    let r = rig.init(&dir).unwrap();
    assert_eq!(
        (r.linked, r.fetched),
        (1, 0),
        "re-linked from the store, nothing downloaded"
    );
    assert_eq!(fs::read_to_string(&f).unwrap(), "version=1.0");
}

#[test]
fn doctor_reports_an_unreadable_receipt_and_a_package_missing_from_the_store() {
    let rig = Rig::new();
    let (a, b) = two_projects(&rig);
    fs::write(a.join(".venv/.cairn/receipt.json"), "{ corrupt").unwrap();

    let gone = key("alpha", "1.0");
    cairn_store::force_remove_all(&rig.root.join("home/store/fake/alpha")).unwrap();
    let r = rig.engine.doctor(false).unwrap();
    assert!(r
        .findings
        .iter()
        .any(|f| matches!(f.kind, FindingKind::ReceiptUnreadable(_))));
    assert!(r
        .findings
        .iter()
        .any(|f| f.project.project_dir == b && f.kind == FindingKind::MissingFromStore(vec![gone.clone()])));
}

// ───────────── import ─────────────

#[test]
fn import_creates_the_project_from_a_requirements_file() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let req = dir.join("requirements.txt");
    fs::write(&req, "# deps\nalpha\nbeta\n").unwrap();

    let r = rig.engine.import(&dir, &req, &Options::default(), &Silent).unwrap();
    assert!(r.manifest_created && r.env_created);
    assert_eq!(r.total, 2);
    assert_eq!(read(&dir, &format!("{SP}/beta/__init__.py")), "version=1.0");
}

#[test]
fn import_refuses_unsupported_lines_before_creating_anything() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let req = dir.join("requirements.txt");
    fs::write(&req, "alpha\n-e .\n").unwrap();

    let err = rig.engine.import(&dir, &req, &Options::default(), &Silent).unwrap_err();
    assert!(matches!(err, EngineError::Requirements(_)), "{err}");
    assert!(!dir.join("pyproject.toml").exists() && !dir.join(".venv").exists());

    fs::write(&req, "# nothing\n").unwrap();
    let err = rig.engine.import(&dir, &req, &Options::default(), &Silent).unwrap_err();
    assert!(err.to_string().contains("no requirements"), "{err}");
}

// ───────────── conflict proposals ─────────────

/// A project whose resolve conflicts until the manifest says `alpha>=2`.
fn conflicted(rig: &Rig) -> (PathBuf, String) {
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    let before = fs::read_to_string(dir.join("pyproject.toml")).unwrap();
    *rig.w.fix.lock().unwrap() = Some("alpha>=2".into());
    (dir, before)
}

#[test]
fn by_default_a_conflict_is_an_error_and_the_manifest_is_untouched() {
    let rig = Rig::new_with(|e| e.with_decider(Box::new(AbortDecider)));
    let (dir, before) = conflicted(&rig);
    let err = rig.init(&dir).unwrap_err();
    assert!(
        matches!(err, EngineError::Resolve(cairn_core::ResolveError::Conflict(_))),
        "{err}"
    );
    assert_eq!(fs::read_to_string(dir.join("pyproject.toml")).unwrap(), before);
}

#[test]
fn an_accepted_proposal_edits_the_manifest_resolves_again_and_is_audited() {
    let audit = std::env::temp_dir().join(format!("cairn-audit-{}-accept", std::process::id()));
    let _ = fs::remove_file(&audit);
    let a2 = audit.clone();
    let rig = Rig::new_with(move |e| {
        e.with_decider(Box::new(AutoDecider))
            .with_audit(Box::new(FileAuditLog::new(a2)))
    });
    let (dir, before) = conflicted(&rig);

    // (the fake treats each spec as a package name, so the applied spec shows up as one more package)
    let r = rig.init(&dir).unwrap();
    assert_eq!(r.total, 2);
    let after = fs::read_to_string(dir.join("pyproject.toml")).unwrap();
    assert_eq!(after, format!("{before}# added alpha>=2\n"));

    let log = fs::read_to_string(&audit).unwrap();
    let _ = fs::remove_file(&audit);
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.contains("proposal-applied\talpha>=2 (alpha must be at least 2)"),
        "{log}"
    );
}

#[test]
fn a_declined_proposal_is_audited_and_changes_nothing() {
    struct Declines;
    impl cairn_core::Decider for Declines {
        fn decide(&self, c: &cairn_core::Conflict, ps: &[cairn_core::Proposal]) -> cairn_core::Decision {
            assert_eq!(c.explanation, "alpha is pinned too low");
            assert_eq!(ps.len(), 1);
            cairn_core::Decision::Abort
        }
    }
    let audit = std::env::temp_dir().join(format!("cairn-audit-{}-decline", std::process::id()));
    let _ = fs::remove_file(&audit);
    let a2 = audit.clone();
    let rig = Rig::new_with(move |e| {
        e.with_decider(Box::new(Declines))
            .with_audit(Box::new(FileAuditLog::new(a2)))
    });
    let (dir, before) = conflicted(&rig);

    assert!(rig.init(&dir).is_err());
    assert_eq!(fs::read_to_string(dir.join("pyproject.toml")).unwrap(), before);
    let log = fs::read_to_string(&audit).unwrap();
    let _ = fs::remove_file(&audit);
    assert!(log.contains("proposal-rejected\talpha>=2"), "{log}");
    assert!(!log.contains("proposal-applied"), "{log}");
}

#[test]
fn a_fix_that_never_works_gives_up_after_the_round_limit_and_restores_the_manifest() {
    let rig = Rig::new_with(|e| e.with_decider(Box::new(AutoDecider)));
    let (dir, before) = conflicted(&rig);
    *rig.w.fix.lock().unwrap() = Some("alpha>=3".into()); // the proposals offer >=2, which never satisfies this

    let err = rig.init(&dir).unwrap_err();
    assert!(
        matches!(err, EngineError::Resolve(cairn_core::ResolveError::Conflict(_))),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("pyproject.toml")).unwrap(),
        before,
        "every edit made while trying is undone"
    );
}

// ───────────── adopt ─────────────

/// A project as it looks before cairn: a manifest and a hand-made venv with a marker file in it.
fn legacy_project(rig: &Rig, name: &str) -> PathBuf {
    let dir = rig.project(name);
    fs::write(dir.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    let venv = dir.join(".venv");
    fs::create_dir_all(venv.join("lib")).unwrap();
    fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\nversion = 3.12.3\n").unwrap();
    fs::write(venv.join("lib/old-marker.txt"), "old").unwrap();
    dir
}

fn adopt(rig: &Rig, a: &AdoptOptions) -> Vec<(PathBuf, AdoptOutcome)> {
    rig.engine
        .adopt(&rig.root.join("projects"), a, &Options::default(), &Silent)
        .unwrap()
        .into_iter()
        .map(|e| (e.dir, e.outcome))
        .collect()
}

fn marker(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(".venv/lib/old-marker.txt")).ok()
}

#[test]
fn adopt_replaces_the_old_venv_with_a_cairn_one_and_keeps_the_old_as_a_backup() {
    let rig = Rig::new();
    let dir = legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);

    let r = adopt(&rig, &AdoptOptions::default());
    assert_eq!(r.len(), 1);
    let AdoptOutcome::Adopted { total, backup, .. } = &r[0].1 else {
        panic!("{:?}", r[0].1)
    };
    assert_eq!(*total, 1);
    assert_eq!(backup.as_deref(), Some(dir.join(BACKUP_DIR).as_path()));

    assert!(
        JsonReceipts.path(&EnvRoot(dir.join(".venv"))).is_file(),
        "the new venv is cairn's"
    );
    assert_eq!(marker(&dir), None, "the old files are not in the new venv");
    assert_eq!(
        fs::read_to_string(dir.join(BACKUP_DIR).join("lib/old-marker.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(dir.join(BACKUP_DIR).join(".gitignore")).unwrap(),
        "*\n",
        "git must not pick the backup up"
    );
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=1.0");
    assert_eq!(rig.engine.registry().projects().unwrap().len(), 1);
}

#[test]
fn a_dry_run_reports_what_would_happen_and_changes_nothing() {
    let rig = Rig::new();
    let dir = legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);

    let r = adopt(
        &rig,
        &AdoptOptions {
            dry_run: true,
            ..AdoptOptions::default()
        },
    );
    assert!(
        matches!(
            r[0].1,
            AdoptOutcome::WouldAdopt {
                replaces_venv: true,
                from_requirements: false,
                ..
            }
        ),
        "{:?}",
        r[0].1
    );
    assert_eq!(marker(&dir).as_deref(), Some("old"));
    assert!(!dir.join(BACKUP_DIR).exists());
    assert!(!JsonReceipts.path(&EnvRoot(dir.join(".venv"))).exists());
    assert!(rig.engine.registry().projects().unwrap().is_empty());
}

#[test]
fn a_failed_adoption_puts_the_old_venv_back_exactly_as_it_was() {
    let rig = Rig::new();
    let dir = legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);
    *rig.w.fail_fetch_for.lock().unwrap() = Some("alpha".into());

    let r = adopt(&rig, &AdoptOptions::default());
    let AdoptOutcome::Failed { restored, error } = &r[0].1 else {
        panic!("{:?}", r[0].1)
    };
    assert!(*restored, "{error}");
    assert_eq!(
        marker(&dir).as_deref(),
        Some("old"),
        "the project still has its original environment"
    );
    assert!(!dir.join(BACKUP_DIR).exists());
    assert!(!JsonReceipts.path(&EnvRoot(dir.join(".venv"))).exists());

    // and the failure is not sticky: fix the cause and adopt again
    *rig.w.fail_fetch_for.lock().unwrap() = None;
    assert!(matches!(
        adopt(&rig, &AdoptOptions::default())[0].1,
        AdoptOutcome::Adopted { .. }
    ));
}

#[test]
fn adopting_twice_skips_projects_that_are_already_cairns() {
    let rig = Rig::new();
    legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);
    adopt(&rig, &AdoptOptions::default());
    assert_eq!(adopt(&rig, &AdoptOptions::default())[0].1, AdoptOutcome::AlreadyAdopted);
}

#[test]
fn delete_old_removes_the_backup_only_after_success() {
    let rig = Rig::new();
    let dir = legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);
    let r = adopt(
        &rig,
        &AdoptOptions {
            delete_old: true,
            ..AdoptOptions::default()
        },
    );
    assert!(
        matches!(&r[0].1, AdoptOutcome::Adopted { backup: None, .. }),
        "{:?}",
        r[0].1
    );
    assert!(!dir.join(BACKUP_DIR).exists());

    let rig = Rig::new();
    let dir = legacy_project(&rig, "app");
    rig.w.set_specs(&["alpha"]);
    *rig.w.fail_fetch_for.lock().unwrap() = Some("alpha".into());
    adopt(
        &rig,
        &AdoptOptions {
            delete_old: true,
            ..AdoptOptions::default()
        },
    );
    assert_eq!(
        marker(&dir).as_deref(),
        Some("old"),
        "a failure never deletes the old environment"
    );
}

#[test]
fn an_existing_backup_or_a_non_venv_dot_venv_is_skipped_untouched_and_the_rest_still_run() {
    let rig = Rig::new();
    let with_backup = legacy_project(&rig, "a-has-backup");
    fs::create_dir_all(with_backup.join(BACKUP_DIR)).unwrap();
    let not_a_venv = rig.project("b-not-a-venv");
    fs::write(not_a_venv.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    fs::create_dir_all(not_a_venv.join(".venv")).unwrap();
    fs::write(not_a_venv.join(".venv/precious.txt"), "keep").unwrap();
    let good = legacy_project(&rig, "c-good");
    rig.w.set_specs(&["alpha"]);

    let r = adopt(&rig, &AdoptOptions::default());
    assert_eq!(r.len(), 3);
    assert!(
        matches!(&r[0].1, AdoptOutcome::Skipped(m) if m.contains(BACKUP_DIR)),
        "{:?}",
        r[0].1
    );
    assert!(
        matches!(&r[1].1, AdoptOutcome::Skipped(m) if m.contains("not a working environment")),
        "{:?}",
        r[1].1
    );
    assert!(matches!(r[2].1, AdoptOutcome::Adopted { .. }), "{:?}", r[2].1);
    assert_eq!(marker(&with_backup).as_deref(), Some("old"));
    assert_eq!(
        fs::read_to_string(not_a_venv.join(".venv/precious.txt")).unwrap(),
        "keep"
    );
    assert!(JsonReceipts.path(&EnvRoot(good.join(".venv"))).is_file());
}

#[test]
fn a_project_without_a_venv_is_adopted_too_and_has_nothing_to_back_up() {
    let rig = Rig::new();
    let dir = rig.project("fresh");
    fs::write(dir.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    rig.w.set_specs(&["alpha"]);
    let r = adopt(&rig, &AdoptOptions::default());
    assert!(
        matches!(&r[0].1, AdoptOutcome::Adopted { backup: None, .. }),
        "{:?}",
        r[0].1
    );
    assert!(!dir.join(BACKUP_DIR).exists());
}

#[test]
fn a_requirements_only_folder_needs_an_explicit_opt_in_because_it_creates_a_manifest() {
    let rig = Rig::new();
    let dir = rig.project("old-style");
    fs::write(dir.join("requirements.txt"), "alpha\n").unwrap();

    let r = adopt(&rig, &AdoptOptions::default());
    assert!(
        matches!(&r[0].1, AdoptOutcome::Skipped(m) if m.contains("--import-requirements")),
        "{:?}",
        r[0].1
    );
    assert!(!dir.join("pyproject.toml").exists() && !dir.join(".venv").exists());

    rig.w.set_specs(&[]);
    let r = adopt(
        &rig,
        &AdoptOptions {
            import_requirements: true,
            ..AdoptOptions::default()
        },
    );
    assert!(matches!(r[0].1, AdoptOutcome::Adopted { .. }), "{:?}", r[0].1);
    assert!(dir.join("pyproject.toml").is_file());
}

#[test]
fn a_failed_requirements_adoption_leaves_no_manifest_behind() {
    let rig = Rig::new();
    let dir = rig.project("old-style");
    fs::write(dir.join("requirements.txt"), "alpha\n").unwrap();
    *rig.w.fail_fetch_for.lock().unwrap() = Some("alpha".into());

    let r = adopt(
        &rig,
        &AdoptOptions {
            import_requirements: true,
            ..AdoptOptions::default()
        },
    );
    assert!(
        matches!(r[0].1, AdoptOutcome::Failed { restored: true, .. }),
        "{:?}",
        r[0].1
    );
    assert!(!dir.join("pyproject.toml").exists() && !dir.join(".venv").exists());
    assert!(dir.join("requirements.txt").is_file());
}

#[test]
fn adopt_rejects_a_root_that_is_not_a_directory() {
    let rig = Rig::new();
    let err = rig
        .engine
        .adopt(
            &rig.root.join("nope"),
            &AdoptOptions::default(),
            &Options::default(),
            &Silent,
        )
        .unwrap_err();
    assert!(err.to_string().contains("not a directory"), "{err}");
}

// ───────────── foreign environments ─────────────

/// A venv some other tool filled: has packages, no cairn receipt.
fn pip_made_venv(dir: &Path, packages: &[&str]) {
    let sp = dir.join(".venv/lib/python3.12/site-packages");
    fs::create_dir_all(&sp).unwrap();
    fs::write(dir.join(".venv/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    for p in packages {
        fs::create_dir_all(sp.join(format!("{p}-1.0.dist-info"))).unwrap();
        fs::write(sp.join(format!("{p}-1.0.dist-info/INSTALLER")), "pip\n").unwrap();
    }
}

#[test]
fn a_venv_with_someone_elses_packages_is_refused_before_anything_is_linked() {
    let rig = Rig::new();
    let dir = rig.project("app");
    fs::write(dir.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    pip_made_venv(&dir, &["contourpy", "numpy"]);
    rig.w.set_specs(&["alpha"]);

    for result in [rig.init(&dir), rig.serve(&dir, &["alpha"])] {
        let err = result.unwrap_err();
        assert!(
            matches!(err, EngineError::ForeignEnvironment { packages: 2, .. }),
            "{err}"
        );
        assert!(err.to_string().contains("cairn adopt"), "{err}");
    }
    assert!(
        !JsonReceipts.path(&EnvRoot(dir.join(".venv"))).exists(),
        "no receipt was written"
    );
    assert!(
        !dir.join(".venv/lib/python3.12/site-packages/alpha").exists(),
        "nothing was linked"
    );
    assert!(rig.engine.store().keys().unwrap().is_empty(), "nothing was downloaded");
}

#[test]
fn the_tooling_a_plain_venv_ships_with_does_not_count_as_foreign() {
    let rig = Rig::new();
    let dir = rig.project("app");
    fs::write(dir.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    pip_made_venv(&dir, &["pip", "setuptools", "wheel"]);
    rig.w.set_specs(&["alpha"]);
    assert_eq!(rig.init(&dir).unwrap().total, 1);
}

#[test]
fn a_venv_cairn_made_is_never_foreign_and_adopt_is_the_way_out_for_one_that_is() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    assert!(rig.init(&dir).is_ok(), "re-running on cairn's own venv is fine");

    let legacy = rig.project("legacy");
    fs::write(legacy.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    pip_made_venv(&legacy, &["contourpy"]);
    assert!(rig.init(&legacy).is_err());
    let r = adopt(&rig, &AdoptOptions::default());
    assert!(
        r.iter()
            .any(|(d, o)| d == &legacy && matches!(o, AdoptOutcome::Adopted { .. })),
        "{r:?}"
    );
}

#[test]
fn serve_refuses_a_foreign_venv_before_creating_a_manifest_for_it() {
    let rig = Rig::new();
    let dir = rig.project("app");
    pip_made_venv(&dir, &["contourpy"]);
    let err = rig.serve(&dir, &["alpha"]).unwrap_err();
    assert!(matches!(err, EngineError::ForeignEnvironment { .. }), "{err}");
    assert!(
        !dir.join("pyproject.toml").exists(),
        "nothing was created in the project"
    );
}

#[test]
fn adopt_leaves_projects_with_another_tools_lock_file_alone() {
    let rig = Rig::new();
    let dir = legacy_project(&rig, "poetry-ish");
    fs::write(dir.join("poetry.lock"), "").unwrap();
    rig.w.set_specs(&["alpha"]);

    let r = adopt(&rig, &AdoptOptions::default());
    assert!(
        matches!(&r[0].1, AdoptOutcome::Skipped(m) if m.contains("poetry.lock") && m.contains("mv .venv")),
        "{:?}",
        r[0].1
    );
    assert_eq!(marker(&dir).as_deref(), Some("old"), "the project is untouched");
}

#[test]
fn gc_clears_abandoned_staging_but_a_dry_run_does_not() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new();
    let dead = rig.root.join("home/store/.staging/12345-0-1/pkg");
    fs::create_dir_all(&dead).unwrap();
    fs::write(dead.join("f.py"), "x").unwrap();
    fs::set_permissions(&dead, fs::Permissions::from_mode(0o555)).unwrap(); // as a half-committed entry would be

    let left = || fs::read_dir(rig.root.join("home/store/.staging")).unwrap().count();
    rig.engine
        .gc(&GcOptions {
            dry_run: true,
            ..eager()
        })
        .unwrap();
    assert_eq!(left(), 1);
    rig.engine.gc(&eager()).unwrap();
    assert_eq!(left(), 0);
    assert!(rig.root.join("home/store/.lock").exists(), "the lock file stays");
}

// ───────────── remove, upgrade, export ─────────────

#[test]
fn remove_takes_a_package_out_of_the_manifest_and_the_venv_but_not_the_store() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha", "beta"]).unwrap();

    let r = rig
        .engine
        .remove(&dir, &["beta".into()], &Options::default(), &Silent)
        .unwrap();
    assert_eq!((r.total, r.unlinked, r.fetched), (1, 1, 0));
    assert!(!dir.join(format!("{SP}/beta")).exists());
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=1.0");
    assert!(fs::read_to_string(dir.join("pyproject.toml"))
        .unwrap()
        .contains("# removed beta"));
    assert!(
        rig.engine.store().get(&key("beta", "1.0")).is_some(),
        "gc decides when it goes"
    );
}

#[test]
fn remove_and_upgrade_need_an_existing_project() {
    let rig = Rig::new();
    let dir = rig.project("empty");
    let o = Options::default();
    assert!(matches!(
        rig.engine.remove(&dir, &["x".into()], &o, &Silent),
        Err(EngineError::NoManifest(_))
    ));
    assert!(matches!(
        rig.engine.upgrade(&dir, &[], &o, &Silent),
        Err(EngineError::NoManifest(_))
    ));
}

#[test]
fn upgrade_moves_to_the_new_version_and_unlinks_the_old_one() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();

    let r = rig.engine.upgrade(&dir, &[], &Options::default(), &Silent).unwrap();
    assert_eq!((r.unlinked, r.fetched, r.linked), (1, 1, 1));
    assert_eq!(read(&dir, &format!("{SP}/alpha/__init__.py")), "version=2.0");
    assert_eq!(rig.engine.export(&dir).unwrap(), ["alpha==2.0"]);
}

#[test]
fn export_lists_exactly_what_is_installed_and_refuses_a_folder_without_cairn() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["beta", "alpha"]).unwrap();
    assert_eq!(
        rig.engine.export(&dir).unwrap(),
        ["alpha==1.0", "beta==1.0"],
        "sorted, pinned"
    );

    let err = rig.engine.export(&rig.project("none")).unwrap_err();
    assert!(err.to_string().contains("cairn init"), "{err}");
}

// ───────────── healing only what is broken; dependency groups ─────────────

#[test]
fn a_lost_store_entry_is_fetched_again_without_touching_the_links_that_still_work() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["alpha"]).unwrap();
    let file = dir.join(format!("{SP}/alpha/__init__.py"));
    let inode = fs::metadata(&file).unwrap().ino();
    cairn_store::force_remove_all(&rig.root.join("home/store/fake/alpha")).unwrap();

    let r = rig.init(&dir).unwrap();
    assert_eq!(
        (r.fetched, r.unlinked, r.linked),
        (1, 0, 0),
        "only the store is repaired"
    );
    assert_eq!(
        fs::metadata(&file).unwrap().ino(),
        inode,
        "the venv's file was never removed and re-made"
    );
    assert!(rig.engine.store().get(&key("alpha", "1.0")).is_some());
}

#[test]
fn serve_and_remove_pass_the_dependency_group_to_the_editor() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let dev = Options {
        group: Some("dev".into()),
        ..Options::default()
    };
    let specs = vec!["alpha".to_string()];

    rig.engine.serve(&dir, &specs, &Options::default(), &Silent).unwrap();
    rig.engine.serve(&dir, &["beta".to_string()], &dev, &Silent).unwrap();
    rig.engine.remove(&dir, &["beta".to_string()], &dev, &Silent).unwrap();
    rig.engine.remove(&dir, &specs, &Options::default(), &Silent).unwrap();

    assert_eq!(
        *rig.w.groups.lock().unwrap(),
        [None, Some("dev".to_string()), Some("dev".to_string()), None]
    );
}

#[test]
fn verify_finds_a_tampered_store_file_and_baseline_trusts_old_entries() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new();
    let a = rig.project("a");
    rig.serve(&a, &["alpha"]).unwrap();
    let clean = rig.engine.verify(false).unwrap();
    assert!(clean.checked > 0 && clean.damaged.is_empty() && clean.unverified.is_empty());

    let key = rig.engine.store().keys().unwrap().remove(0);
    let file = walk(&rig.engine.store().get(&key).unwrap().root).remove(0);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, "tampered").unwrap();
    let r = rig.engine.verify(false).unwrap();
    assert_eq!(r.damaged.len(), 1);
    assert_eq!(r.damaged[0].key, key);

    fs::remove_dir_all(rig.root.join("home/store/.manifests")).unwrap();
    assert!(rig.engine.verify(false).unwrap().damaged.is_empty());
    let r = rig.engine.verify(true).unwrap();
    assert_eq!((r.baselined, r.unverified.len()), (r.checked, 0));
    assert!(
        rig.engine.verify(false).unwrap().damaged.is_empty(),
        "the baseline is now the truth"
    );
}

struct FakeAdvisories {
    asked: Arc<Mutex<Vec<StoreKey>>>,
}
impl cairn_core::Advisories for FakeAdvisories {
    fn check(&self, packages: &[StoreKey]) -> Result<Vec<(StoreKey, Vec<String>)>, cairn_core::AdvisoryError> {
        *self.asked.lock().unwrap() = packages.to_vec();
        Ok(packages
            .iter()
            .filter(|k| k.name.as_str() == "alpha")
            .map(|k| (k.clone(), vec!["GHSA-b".into(), "GHSA-a".into()]))
            .collect())
    }
}

#[test]
fn audit_asks_once_per_version_and_names_every_project_that_holds_a_hit() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let rig = Rig::new_with(|e| e.with_advisories(Box::new(FakeAdvisories { asked: asked.clone() })));
    let (a, b) = two_projects(&rig);
    let r = rig.engine.audit().unwrap();
    assert_eq!(
        (r.checked, r.projects),
        (2, 2),
        "alpha and beta, each once, though alpha is in two projects"
    );
    assert_eq!(asked.lock().unwrap().len(), 2);
    assert_eq!(r.vulnerable.len(), 1);
    let hit = &r.vulnerable[0];
    assert_eq!(hit.advisories, vec!["GHSA-a", "GHSA-b"], "sorted");
    let dirs: Vec<&Path> = hit.projects.iter().map(|(p, _)| p.project_dir.as_path()).collect();
    assert_eq!(dirs, vec![a.as_path(), b.as_path()]);
}

#[test]
fn audit_without_an_advisory_source_says_so_instead_of_reporting_all_clear() {
    let rig = Rig::new();
    let a = rig.project("a");
    rig.serve(&a, &["alpha"]).unwrap();
    let err = rig.engine.audit().unwrap_err();
    assert!(err.to_string().contains("no advisory source"), "{err}");
}

/// Answers from `reply` and remembers how many times it was asked.
struct ScriptedAdvisories {
    asked: Arc<Mutex<usize>>,
    reply: Result<Vec<String>, String>,
}
impl cairn_core::Advisories for ScriptedAdvisories {
    fn check(&self, packages: &[StoreKey]) -> Result<Vec<(StoreKey, Vec<String>)>, cairn_core::AdvisoryError> {
        *self.asked.lock().unwrap() += 1;
        match &self.reply {
            Ok(ids) => Ok(packages
                .iter()
                .filter(|k| k.name.as_str() == "alpha")
                .map(|k| (k.clone(), ids.clone()))
                .collect()),
            Err(e) => Err(cairn_core::AdvisoryError(e.clone())),
        }
    }
}

fn checking() -> Options {
    Options {
        malware_check: true,
        ..Options::default()
    }
}

fn rig_with_reply(reply: Result<Vec<String>, String>) -> (Rig, Arc<Mutex<usize>>) {
    let asked = Arc::new(Mutex::new(0));
    let a = asked.clone();
    let rig = Rig::new_with(move |e| e.with_advisories(Box::new(ScriptedAdvisories { asked: a, reply })));
    (rig, asked)
}

#[test]
fn a_package_listed_as_malware_is_refused_before_anything_is_fetched_or_linked() {
    let (rig, _) = rig_with_reply(Ok(vec!["GHSA-x".into(), "MAL-2026-1".into()]));
    let dir = rig.project("app");
    let err = rig
        .engine
        .serve(&dir, &["alpha".to_string(), "beta".to_string()], &checking(), &Silent)
        .unwrap_err();
    assert!(
        matches!(&err, EngineError::KnownMalware(h) if h == &["alpha 1.0 (MAL-2026-1)"]),
        "{err}"
    );
    assert!(err.to_string().contains("--no-malware-check"), "{err}");
    assert!(
        !dir.join(format!(".venv/{SP}/alpha")).exists() && !dir.join(format!(".venv/{SP}/beta")).exists(),
        "beta is clean, but the whole install stops"
    );
    assert_eq!(
        rig.engine.list(GcOptions::default().project_ttl).unwrap().len(),
        0,
        "nothing in the store"
    );
}

#[test]
fn an_ordinary_vulnerability_does_not_block_an_install() {
    let (rig, asked) = rig_with_reply(Ok(vec!["GHSA-x".into(), "PYSEC-1".into()]));
    let dir = rig.project("app");
    let r = rig
        .engine
        .serve(&dir, &["alpha".to_string()], &checking(), &Silent)
        .unwrap();
    assert_eq!((r.linked, *asked.lock().unwrap()), (1, 1));
    assert!(r.notes.is_empty(), "{:?}", r.notes);
}

#[test]
fn an_unreachable_advisory_source_installs_and_says_the_check_did_not_happen() {
    let (rig, _) = rig_with_reply(Err("no route to osv.dev".into()));
    let dir = rig.project("app");
    let r = rig
        .engine
        .serve(&dir, &["alpha".to_string()], &checking(), &Silent)
        .unwrap();
    assert_eq!(r.linked, 1);
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("could not check") && n.contains("no route")),
        "{:?}",
        r.notes
    );
}

#[test]
fn the_malware_check_is_skipped_when_off_or_offline_and_only_asks_about_new_links() {
    let (rig, asked) = rig_with_reply(Ok(vec!["MAL-1".into()]));
    let dir = rig.project("app");
    rig.engine
        .serve(&dir, &["alpha".to_string()], &Options::default(), &Silent)
        .unwrap();
    assert_eq!(*asked.lock().unwrap(), 0, "off by default in the library");

    let offline = Options {
        offline: true,
        ..checking()
    };
    rig.engine.init(&dir, &offline, &Silent).unwrap();
    assert_eq!(*asked.lock().unwrap(), 0, "offline never asks");

    // alpha is already linked here, so a checked run has nothing new to ask about, even though the source says MAL.
    let r = rig.engine.init(&dir, &checking(), &Silent).unwrap();
    assert_eq!((r.linked, *asked.lock().unwrap()), (0, 0));
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn who_and_projects_answer_across_every_registered_project() {
    let rig = Rig::new();
    let (a, b) = two_projects(&rig);

    let alpha = rig.engine.who("alpha", None).unwrap();
    assert_eq!(alpha.len(), 2, "both projects hold alpha");
    assert_eq!(rig.engine.who("beta", None).unwrap().len(), 1, "only a holds beta");
    let v = alpha[0].key.version.clone();
    assert_eq!(rig.engine.who("alpha", Some(&v)).unwrap().len(), 2);
    assert!(rig.engine.who("alpha", Some("0.0.0-nope")).unwrap().is_empty());
    assert!(rig.engine.who("nothing", None).unwrap().is_empty());

    let projects = rig.engine.projects().unwrap();
    assert_eq!(projects.len(), 2);
    assert!(projects.iter().all(|p| p.live));
    let count = |dir: &Path| projects.iter().find(|p| p.record.project_dir == dir).unwrap().packages;
    assert_eq!((count(&a), count(&b)), (2, 1));

    fs::remove_dir_all(b.join(".venv")).unwrap();
    let gone: Vec<_> = rig
        .engine
        .who("alpha", None)
        .unwrap()
        .into_iter()
        .filter(|u| !u.live)
        .collect();
    assert_eq!(
        gone.len(),
        1,
        "b's env is gone but the registry still knows it held alpha"
    );
}

/// Three projects holding alpha at 1.0, 2.0 and 2.0; returns them in that order.
fn three_versions(rig: &Rig) -> [PathBuf; 3] {
    let dirs = ["a", "b", "c"].map(|n| rig.project(n));
    for (dir, version) in dirs.iter().zip(["1.0", "2.0", "2.0"]) {
        *rig.w.version.lock().unwrap() = version.into();
        rig.serve(dir, &["alpha"]).unwrap();
    }
    dirs
}

#[test]
fn unify_moves_the_odd_project_out_to_the_version_the_others_hold() {
    let rig = Rig::new();
    let [a, ..] = three_versions(&rig);
    *rig.w.accepts.lock().unwrap() = Some(vec!["1.0".into(), "2.0".into()]);

    let r = rig.engine.unify(None, false, &Silent).unwrap();
    assert_eq!((r.duplicated, r.unanswered), (1, 0));
    let g = &r.groups[0];
    assert_eq!(g.name.as_str(), "alpha");
    assert!(g.freed > 0 && g.keep.len() == 1 && g.drop.len() == 1);
    // keeping 2.0 moves one project; keeping 1.0 would move two
    assert_eq!(g.keep[0].0.version, "2.0");
    assert_eq!(
        (g.moves.len(), g.moves[0].project.project_dir.as_path()),
        (1, a.as_path())
    );
    assert_eq!(
        (g.moves[0].from.version.as_str(), g.moves[0].to.version.as_str()),
        ("1.0", "2.0")
    );
    assert!(rig
        .engine
        .unify(Some("beta"), false, &Silent)
        .unwrap()
        .groups
        .is_empty());
    // It only reports: a's environment still has 1.0.
    assert_eq!(read(&a, &format!("{SP}/alpha/__init__.py")), "version=1.0");
}

#[test]
fn unify_reports_nothing_when_no_project_accepts_another_version() {
    let rig = Rig::new();
    three_versions(&rig);
    *rig.w.accepts.lock().unwrap() = Some(vec![]);
    let r = rig.engine.unify(None, false, &Silent).unwrap();
    assert!(r.groups.is_empty());
    assert_eq!(r.duplicated, 1, "still counted as stored twice");
}

#[test]
fn unify_counts_questions_it_could_not_answer_as_no() {
    let rig = Rig::new();
    three_versions(&rig);
    let r = rig.engine.unify(None, false, &Silent).unwrap(); // the fake cannot tell
    assert!(r.groups.is_empty());
    assert_eq!(
        (r.asked, r.unanswered),
        (3, 3),
        "a asks about 2.0; b and c ask about 1.0"
    );
    assert_eq!(r.first_unanswered.as_deref(), Some("cannot tell"));
}

#[test]
fn unify_ignores_a_project_whose_environment_is_gone() {
    let rig = Rig::new();
    let [a, ..] = three_versions(&rig);
    *rig.w.accepts.lock().unwrap() = Some(vec!["1.0".into(), "2.0".into()]);
    fs::remove_dir_all(a.join(".venv")).unwrap();
    let r = rig.engine.unify(None, false, &Silent).unwrap();
    assert_eq!(r.duplicated, 0, "only 2.0 is held by a live project");
}

#[test]
fn locked_mode_never_applies_a_proposal_even_when_the_decider_would() {
    let rig = Rig::new_with(|e| e.with_decider(Box::new(AutoDecider)));
    let (dir, before) = conflicted(&rig);
    let opts = Options {
        locked: true,
        ..Options::default()
    };
    let err = rig.engine.init(&dir, &opts, &Silent).unwrap_err();
    assert!(
        matches!(err, EngineError::Resolve(cairn_core::ResolveError::Conflict(_))),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("pyproject.toml")).unwrap(),
        before,
        "no edit in CI"
    );
}

#[test]
fn mv_moves_the_folder_rebuilds_the_environment_and_forgets_the_old_place() {
    let rig = Rig::new();
    let from = rig.project("old");
    fs::write(from.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    rig.w.set_specs(&["gamma"]);
    rig.init(&from).unwrap();
    let to = rig.root.join("projects/new");

    let r = rig.engine.mv(&from, &to, &Options::default(), &Silent).unwrap();

    assert!(!from.exists(), "the old folder is gone");
    assert_eq!(read(&to, &format!("{SP}/gamma/__init__.py")), "version=1.0");
    assert!(r.env_created, "the environment is built again at the new place");
    let projects = rig.engine.projects().unwrap();
    assert_eq!(projects.len(), 1, "the old record is forgotten: {projects:?}");
    assert_eq!(projects[0].record.project_dir, to);
}

#[test]
fn mv_refuses_to_overwrite_an_existing_folder() {
    let rig = Rig::new();
    let from = rig.project("a");
    fs::write(from.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    rig.init(&from).unwrap();
    let taken = rig.project("taken");
    let err = rig.engine.mv(&from, &taken, &Options::default(), &Silent).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert!(from.join("pyproject.toml").exists(), "nothing moved");
}

struct Flags(&'static str);
impl cairn_core::Inspector for Flags {
    fn inspect(&self, _root: &Path) -> Vec<String> {
        vec![self.0.to_string()]
    }
}

#[test]
fn a_package_the_inspector_flags_is_stored_but_never_linked_unless_the_check_is_off() {
    let rig = Rig::new_with(|e| e.with_inspector(Box::new(Flags("evil.pth: runs code (pth-code)"))));
    let dir = rig.project("p");
    fs::write(dir.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    rig.w.set_specs(&["gamma"]);

    let checked = Options {
        malware_check: true,
        ..Options::default()
    };
    let err = rig.engine.init(&dir, &checked, &Silent).unwrap_err();
    assert!(
        matches!(&err, EngineError::Suspicious(h) if h[0].contains("gamma 1.0: evil.pth")),
        "{err}"
    );
    assert!(!dir.join(SP).join("gamma").exists(), "nothing was linked");
    assert!(err.to_string().contains("--no-malware-check"), "{err}");

    assert_eq!(rig.init(&dir).unwrap().linked, 1, "with the check off it installs");
}

#[test]
fn serve_will_not_start_a_project_next_to_another_languages_manifest_unless_told_the_language() {
    let rig = Rig::new();
    let dir = rig.project("web");
    fs::write(dir.join("package.json"), "{}").unwrap();

    let err = rig.serve(&dir, &["alpha"]).unwrap_err();
    assert!(matches!(err, EngineError::OtherLanguage(_)), "{err}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "nothing was created");

    let told = Options {
        lang: Some("fake".into()),
        ..Options::default()
    };
    rig.engine.serve(&dir, &["alpha".into()], &told, &Silent).unwrap();
}
