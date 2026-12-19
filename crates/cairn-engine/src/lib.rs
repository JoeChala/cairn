//! The engine turns "what the user asked for" into the reconcile loop:
//!
//! ```text
//! manifest -> resolve -> LockSet --plan--> [Unlink*, (Fetch, Link)*] --execute--> env + registry
//! ```
//!
//! It knows nothing about any one language; everything language-specific arrives through
//! [`cairn_core::Ecosystem`]. It is also where the cross-cutting safety rules live:
//! a per-project lock, a shared store lock held until the registry is updated (so GC can never
//! run in the gap), a receipt saved after every step, and the registry updated even on failure.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use cairn_core::{
    plan, AuditLog, Decider, EcoError, Ecosystem, EnvOpts, EnvRoot, FetchError, LinkError, LinkMode, Linker,
    ManifestRef, ProjectId, ProjectOpts, ProjectRecord, Registry, RegistryError, ResolveError, ResolveHints, Step,
    Store, StoreError, StoreKey,
};
use cairn_link::receipt::Receipt;
use cairn_link::FsLinker;
use cairn_python::PythonEcosystem;
use cairn_registry::SqliteRegistry;
use cairn_store::FsStore;

mod adopt;
pub use adopt::{AdoptEntry, AdoptOptions, AdoptOutcome, BACKUP_DIR};
mod conflict;
pub use conflict::{change_spec, AbortDecider, AutoDecider, FileAuditLog, NoAudit, MAX_ROUNDS};
mod doctor;
pub use doctor::{DoctorReport, Finding, FindingKind};
mod gc;
mod import;
pub use gc::{EntryInfo, GcOptions, GcReport, RemovedEntry};
pub use import::parse_requirements_file;

pub const ENV_DIR: &str = ".venv";

// ───────────── configuration ─────────────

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

#[derive(Clone, Debug)]
pub struct Options {
    /// Force an ecosystem ("python"); otherwise it is detected from the manifest.
    pub lang: Option<String>,
    /// Interpreter request passed through to the ecosystem (Python: `--python`).
    pub python: Option<String>,
    pub link_mode: LinkMode,
    pub offline: bool,
    /// Dependency group for `serve` and `remove` (`--dev` / `--group`); `None` = the main dependencies.
    pub group: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lang: None,
            python: None,
            link_mode: LinkMode::Hardlink,
            offline: false,
            group: None,
        }
    }
}

// ───────────── progress and results ─────────────

pub enum Event<'a> {
    CreatedManifest(&'a Path),
    Adding(&'a [String]),
    CreatedEnv(&'a Path),
    Resolving,
    Unlinking {
        name: &'a str,
        version: &'a str,
    },
    /// A download starts. `n` of `of` counts only the downloads this run needs.
    Fetching {
        name: &'a str,
        version: &'a str,
        n: usize,
        of: usize,
    },
    /// The download finished and the entry is in the store.
    Fetched {
        name: &'a str,
        version: &'a str,
        n: usize,
        of: usize,
        bytes: u64,
        elapsed: Duration,
    },
    Linking {
        name: &'a str,
        version: &'a str,
    },
    /// A conflict proposal was chosen and written to the manifest.
    ApplyingProposal(&'a str),
    /// `adopt` moves on to the next project.
    Adopting(&'a Path),
    Removing(&'a [String]),
    Upgrading(&'a [String]),
}

pub trait Reporter {
    fn event(&self, e: Event<'_>);
}

pub struct Silent;
impl Reporter for Silent {
    fn event(&self, _: Event<'_>) {}
}

#[derive(Debug, Clone)]
pub struct Report {
    pub project_id: ProjectId,
    pub env: EnvRoot,
    pub manifest_created: bool,
    pub env_created: bool,
    /// Packages the env should contain after this run.
    pub total: usize,
    /// Downloaded into the store during this run.
    pub fetched: usize,
    /// Linked into the env (fetched or already in the store).
    pub linked: usize,
    pub unlinked: usize,
    /// Link modes actually used (differs from the request after a fallback).
    pub modes: Vec<LinkMode>,
}

// ───────────── errors ─────────────

#[derive(Debug)]
pub enum EngineError {
    NoManifest(PathBuf),
    NothingToServe,
    UnsupportedLanguage(String),
    NotAnEnvironment(PathBuf),
    /// A virtualenv cairn did not make, already holding packages: linking into it would mix two installers.
    ForeignEnvironment {
        path: PathBuf,
        packages: usize,
    },
    Busy(PathBuf),
    Eco(EcoError),
    Resolve(ResolveError),
    Fetch(FetchError),
    Store(StoreError),
    Link(LinkError),
    Registry(RegistryError),
    Requirements(String),
    Io(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoManifest(d) => write!(
                f,
                "no pyproject.toml in {}; run `cairn serve <packages>` to start a project",
                d.display()
            ),
            Self::NothingToServe => write!(
                f,
                "nothing to serve: name at least one package, or run in a directory that has a pyproject.toml"
            ),
            Self::UnsupportedLanguage(l) => write!(f, "language `{l}` is not supported yet (only python)"),
            Self::ForeignEnvironment { path, packages } => write!(
                f,
                "{} already has {packages} package{} installed by something other than cairn; linking into it would mix \
                 the two.\n  With a pyproject.toml here: run `cairn adopt .` (the old venv is kept as .venv.pre-cairn).\n  \
                 Without one: run `mv .venv .venv.pre-cairn` and then your cairn command again.",
                path.display(),
                if *packages == 1 { "" } else { "s" }
            ),
            Self::NotAnEnvironment(p) => write!(
                f,
                "{} exists but is not a virtualenv; move it away or remove it",
                p.display()
            ),
            Self::Busy(p) => write!(
                f,
                "another cairn is already working on this project (lock: {})",
                p.display()
            ),
            Self::Eco(e) => write!(f, "{}", e.0),
            Self::Resolve(e) => match e {
                ResolveError::Conflict(c) => {
                    write!(
                        f,
                        "the requirements conflict:\n{}",
                        c.explanation.trim_start_matches("error: ")
                    )
                }
                ResolveError::NoCompatibleArtifact { name, detail } => {
                    write!(f, "no installable release of `{}` was found:\n{detail}", name.as_str())
                }
                ResolveError::BuildFailed { name, log } => write!(f, "building `{}` failed:\n{log}", name.as_str()),
                ResolveError::Network(m) => write!(
                    f,
                    "network problem (try --offline if everything is already cached):\n{m}"
                ),
                ResolveError::Tool(m) => write!(f, "{m}"),
            },
            Self::Fetch(e) => write!(f, "{}", e.0),
            Self::Store(e) => write!(f, "store: {}", e.0),
            Self::Link(e) => write!(f, "link: {}", e.0),
            Self::Registry(e) => write!(f, "registry: {}", e.0),
            Self::Requirements(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for EngineError {}

macro_rules! from_err {
    ($($t:ty => $v:ident),*) => { $(impl From<$t> for EngineError { fn from(e: $t) -> Self { Self::$v(e) } })* };
}
from_err!(EcoError => Eco, ResolveError => Resolve, FetchError => Fetch, StoreError => Store, LinkError => Link, RegistryError => Registry);

// ───────────── the engine ─────────────

pub struct Engine {
    ecosystems: Vec<Box<dyn Ecosystem>>,
    store: Box<dyn Store>,
    linker: Box<dyn Linker>,
    registry: Box<dyn Registry>,
    decider: Box<dyn Decider>,
    audit: Box<dyn AuditLog>,
}

impl Engine {
    pub fn new(
        ecosystems: Vec<Box<dyn Ecosystem>>,
        store: Box<dyn Store>,
        linker: Box<dyn Linker>,
        registry: Box<dyn Registry>,
    ) -> Self {
        Self {
            ecosystems,
            store,
            linker,
            registry,
            decider: Box::new(AbortDecider),
            audit: Box::new(NoAudit),
        }
    }

    /// The real thing: filesystem store, hardlink-first linker, SQLite registry, Python via uv.
    pub fn open_default(paths: &Paths) -> Result<Self, EngineError> {
        fs::create_dir_all(&paths.home)
            .map_err(|e| EngineError::Io(format!("create {}: {e}", paths.home.display())))?;
        Ok(Self::new(
            vec![Box::new(PythonEcosystem::default())],
            Box::new(FsStore::open(paths.store_dir())?),
            Box::new(FsLinker::default()),
            Box::new(SqliteRegistry::open(paths.registry_path())?),
        )
        .with_audit(Box::new(FileAuditLog::new(paths.audit_path()))))
    }

    pub fn registry(&self) -> &dyn Registry {
        self.registry.as_ref()
    }
    pub fn store(&self) -> &dyn Store {
        self.store.as_ref()
    }

    /// `cairn init`: set up the environment for an existing manifest.
    pub fn init(&self, dir: &Path, opts: &Options, rep: &dyn Reporter) -> Result<Report, EngineError> {
        let dir = abs(dir)?;
        let eco = self.ecosystem_for(&dir, opts.lang.as_deref())?;
        let manifest = eco.detect(&dir).ok_or_else(|| EngineError::NoManifest(dir.clone()))?;
        self.sync(&dir, eco, &manifest, false, opts, rep)
    }

    /// `cairn serve <specs>`: create the manifest if there is none, add the packages, then sync.
    /// With no specs it behaves like `init`, and fails if there is no manifest.
    pub fn serve(
        &self,
        dir: &Path,
        specs: &[String],
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let dir = abs(dir)?;
        refuse_foreign_env(&EnvRoot(dir.join(ENV_DIR)))?; // before a manifest is created for nothing
        let eco = self.ecosystem_for(&dir, opts.lang.as_deref())?;
        let popts = ProjectOpts {
            interpreter: opts.python.clone(),
            offline: opts.offline,
            group: opts.group.clone(),
        };

        let (manifest, created) = match eco.detect(&dir) {
            Some(m) => (m, false),
            None if specs.is_empty() => return Err(EngineError::NothingToServe),
            None => {
                let m = eco.editor().create(&dir, &popts)?;
                rep.event(Event::CreatedManifest(&m.path));
                (m, true)
            }
        };

        if !specs.is_empty() {
            rep.event(Event::Adding(specs));
            if let Err(e) = eco.editor().add(&manifest, specs, &popts) {
                if created {
                    // Do not leave a half-made project behind after a failed first `serve`.
                    let _ = fs::remove_file(&manifest.path);
                    let _ = fs::remove_file(dir.join("uv.lock"));
                }
                return Err(e.into());
            }
        }
        self.sync(&dir, eco, &manifest, created, opts, rep)
    }

    /// `cairn remove <packages>`: take packages out of the manifest, then bring the environment in line.
    pub fn remove(
        &self,
        dir: &Path,
        names: &[String],
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let (dir, eco, manifest, popts) = self.existing_project(dir, opts)?;
        rep.event(Event::Removing(names));
        eco.editor().remove(&manifest, names, &popts)?;
        self.sync(&dir, eco, &manifest, false, opts, rep)
    }

    /// `cairn upgrade [packages]`: newest allowed versions of the named packages (all if none named).
    pub fn upgrade(
        &self,
        dir: &Path,
        names: &[String],
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let (dir, eco, manifest, popts) = self.existing_project(dir, opts)?;
        rep.event(Event::Upgrading(names));
        eco.editor().upgrade(&manifest, names, &popts)?;
        self.sync(&dir, eco, &manifest, false, opts, rep)
    }

    /// `cairn export`: what is installed in this project's environment, pinned, one per line.
    /// Read from the receipt, so it needs no network and shows exactly what is linked.
    pub fn export(&self, dir: &Path) -> Result<Vec<String>, EngineError> {
        let env = EnvRoot(abs(dir)?.join(ENV_DIR));
        let receipt = Receipt::load(&env)?;
        if receipt.project_id.is_none() {
            return Err(EngineError::Io(format!(
                "no cairn environment in {}; run `cairn init` first",
                env.0.display()
            )));
        }
        // shortcut: the `name==version` form is Python's; make this an Ecosystem method with the second ecosystem.
        Ok(receipt
            .installed()
            .iter()
            .map(|k| format!("{}=={}", k.name.as_str(), k.version))
            .collect())
    }

    /// The common start of `remove` and `upgrade`: a project that already has a manifest and a usable venv.
    fn existing_project(
        &self,
        dir: &Path,
        opts: &Options,
    ) -> Result<(PathBuf, &dyn Ecosystem, ManifestRef, ProjectOpts), EngineError> {
        let dir = abs(dir)?;
        refuse_foreign_env(&EnvRoot(dir.join(ENV_DIR)))?;
        let eco = self.ecosystem_for(&dir, opts.lang.as_deref())?;
        let manifest = eco.detect(&dir).ok_or_else(|| EngineError::NoManifest(dir.clone()))?;
        let popts = ProjectOpts {
            interpreter: opts.python.clone(),
            offline: opts.offline,
            group: opts.group.clone(),
        };
        Ok((dir, eco, manifest, popts))
    }

    fn ecosystem_for(&self, dir: &Path, lang: Option<&str>) -> Result<&dyn Ecosystem, EngineError> {
        if let Some(l) = lang {
            return self
                .ecosystems
                .iter()
                .find(|e| e.id().as_str() == l)
                .map(|e| e.as_ref())
                .ok_or_else(|| EngineError::UnsupportedLanguage(l.to_string()));
        }
        self.ecosystems
            .iter()
            .find(|e| e.detect(dir).is_some())
            .or_else(|| self.ecosystems.first())
            .map(|e| e.as_ref())
            .ok_or_else(|| EngineError::UnsupportedLanguage("(none registered)".into()))
    }

    fn sync(
        &self,
        dir: &Path,
        eco: &dyn Ecosystem,
        manifest: &ManifestRef,
        manifest_created: bool,
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let env = EnvRoot(dir.join(ENV_DIR));

        // 1. The environment itself. Never clobber a directory that is not a venv.
        let mut env_created = false;
        if !env.0.join("pyvenv.cfg").is_file() {
            if env.0.exists() && fs::read_dir(&env.0).map(|mut d| d.next().is_some()).unwrap_or(true) {
                return Err(EngineError::NotAnEnvironment(env.0.clone()));
            }
            eco.env().create(
                &env,
                &EnvOpts {
                    interpreter: opts.python.clone(),
                },
            )?;
            rep.event(Event::CreatedEnv(&env.0));
            env_created = true;
        }
        refuse_foreign_env(&env)?;

        // 2. One cairn per project at a time.
        let _project_lock = lock_project(&env)?;

        // 3. Identity: the id lives in the receipt, so it follows the project if the folder moves.
        let mut receipt = Receipt::load(&env)?;
        let id = receipt
            .project_id
            .clone()
            .unwrap_or_else(|| ProjectId(uuid::Uuid::new_v4().to_string()));
        receipt.project_id = Some(id.clone());
        receipt.save(&env)?;

        // 4. Resolve.
        rep.event(Event::Resolving);
        let desired = self.resolve_with_proposals(
            eco,
            manifest,
            &ProjectOpts {
                interpreter: opts.python.clone(),
                offline: opts.offline,
                group: None, // resolving reads the manifest as it is
            },
            &ResolveHints {
                prefer_locked: None,
                offline: opts.offline,
                env: Some(env.clone()),
            },
            rep,
        )?;

        // 5. Take the shared store lock *before* planning and hold it until the registry is updated:
        //    GC takes the exclusive lock, so it can neither remove an entry the plan counts on nor
        //    observe links the registry does not know about yet.
        let shared = self.store.lock_shared()?;

        // Heal first: an entry whose files vanished would otherwise look "installed" and never be planned again.
        for key in receipt.broken(&env) {
            if let Some(outcome) = receipt.take(&key) {
                let _ = self.linker.remove(&env, &outcome); // what is left of it; missing files are fine
            }
        }

        // 6. Plan. Validation is what makes the plan executable.
        let installed = receipt.installed();
        let plan = plan(&desired, &installed, &|k| self.store.get(k).is_some()).validate(eco, &desired)?;
        let mut report = Report {
            project_id: id.clone(),
            env: env.clone(),
            manifest_created,
            env_created,
            total: desired.0.len(),
            fetched: 0,
            linked: 0,
            unlinked: 0,
            modes: Vec::new(),
        };

        let fetches = plan.steps.iter().filter(|s| matches!(s, Step::Fetch(_))).count();
        let run = (|| -> Result<(), EngineError> {
            for step in &plan.steps {
                match step {
                    Step::Unlink(key) => {
                        rep.event(Event::Unlinking {
                            name: key.name.as_str(),
                            version: &key.version,
                        });
                        if let Some(outcome) = receipt.take(key) {
                            self.linker.remove(&env, &outcome)?;
                        }
                        receipt.save(&env)?;
                        report.unlinked += 1;
                    }
                    Step::Fetch(pkg) => {
                        let (name, version) = (pkg.key.name.as_str(), pkg.key.version.as_str());
                        let n = report.fetched + 1;
                        rep.event(Event::Fetching {
                            name,
                            version,
                            n,
                            of: fetches,
                        });
                        let started = Instant::now();
                        let staging = self.store.stage(&pkg.key, &shared)?;
                        eco.fetcher().fetch(pkg, &env, &staging.path)?;
                        self.store.commit(staging, &shared)?; // a failed fetch drops `staging`: nothing is left behind
                        report.fetched += 1;
                        rep.event(Event::Fetched {
                            name,
                            version,
                            n,
                            of: fetches,
                            bytes: self.store.get(&pkg.key).map_or(0, |a| gc::tree_size(&a.root)),
                            elapsed: started.elapsed(),
                        });
                    }
                    Step::Link(key) => {
                        rep.event(Event::Linking {
                            name: key.name.as_str(),
                            version: &key.version,
                        });
                        let art = self.store.get(key).ok_or_else(|| {
                            EngineError::Store(StoreError(format!(
                                "{} {} vanished from the store",
                                key.name.as_str(),
                                key.version
                            )))
                        })?;
                        let materialization = eco.env().materialize(&env, &art)?;
                        let outcome = self.linker.apply(&art, &env, &materialization, opts.link_mode)?;
                        if !report.modes.contains(&outcome.mode) {
                            report.modes.push(outcome.mode);
                        }
                        receipt.record(key.clone(), outcome);
                        receipt.save(&env)?; // progress survives a crash
                        report.linked += 1;
                    }
                }
            }
            Ok(())
        })();

        // 7. Registry: always reflect what is *actually* linked, even if a step failed.
        let registered = self.record(&id, eco, dir, &env, &receipt.installed());
        drop(shared);
        run?;
        registered?;
        Ok(report)
    }

    fn record(
        &self,
        id: &ProjectId,
        eco: &dyn Ecosystem,
        dir: &Path,
        env: &EnvRoot,
        keys: &BTreeSet<StoreKey>,
    ) -> Result<(), EngineError> {
        self.registry.upsert_project(&ProjectRecord {
            id: id.clone(),
            eco: eco.id(),
            project_dir: dir.to_path_buf(),
            env: env.clone(),
            last_seen: SystemTime::now(),
        })?;
        self.registry.set_env_contents(id, keys)?;
        Ok(())
    }
}

/// A venv with packages in it that cairn did not put there: refuse before touching anything.
fn refuse_foreign_env(env: &EnvRoot) -> Result<(), EngineError> {
    if env.0.join("pyvenv.cfg").is_file() && !Receipt::path(env).is_file() {
        let packages = foreign_packages(&env.0);
        if packages > 0 {
            return Err(EngineError::ForeignEnvironment {
                path: env.0.clone(),
                packages,
            });
        }
    }
    Ok(())
}

/// How many packages `env` holds, ignoring the tooling every `python -m venv` ships with.
/// A rough count from the `*.dist-info` / `*.egg-info` folders in `lib/python*/site-packages`.
fn foreign_packages(env: &Path) -> usize {
    const TOOLING: [&str; 4] = ["pip", "setuptools", "wheel", "pkg_resources"];
    let Ok(lib) = fs::read_dir(env.join("lib")) else {
        return 0;
    };
    lib.filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("python"))
        .filter_map(|e| fs::read_dir(e.path().join("site-packages")).ok())
        .flat_map(|rd| rd.filter_map(Result::ok))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name
                .strip_suffix(".dist-info")
                .or_else(|| name.strip_suffix(".egg-info"))?;
            let pkg = stem
                .rsplit_once('-')
                .map_or(stem, |(n, _)| n)
                .to_lowercase()
                .replace('-', "_");
            (!TOOLING.contains(&pkg.as_str())).then_some(())
        })
        .count()
}

fn abs(p: &Path) -> Result<PathBuf, EngineError> {
    std::path::absolute(p).map_err(|e| EngineError::Io(format!("resolve {}: {e}", p.display())))
}

/// Advisory lock released when the returned file is dropped.
fn lock_project(env: &EnvRoot) -> Result<File, EngineError> {
    let dir = env.0.join(".cairn");
    fs::create_dir_all(&dir).map_err(|e| EngineError::Io(format!("create {}: {e}", dir.display())))?;
    let path = dir.join("lock");
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| EngineError::Io(format!("open {}: {e}", path.display())))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(fs::TryLockError::WouldBlock) => Err(EngineError::Busy(path)),
        Err(fs::TryLockError::Error(e)) => Err(EngineError::Io(format!("lock {}: {e}", path.display()))),
    }
}
