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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use cairn_core::{
    plan, Advisories, AdvisoryError, AuditLog, Decider, EcoError, Ecosystem, EcosystemId, EnvOpts, EnvRoot, FetchError,
    Inspector, LinkError, LinkMode, Linker, LockedPackage, ManifestRef, ProjectId, ProjectOpts, ProjectRecord,
    Receipts, Registry, RegistryError, ResolveError, ResolveHints, SharedLock, Step, Store, StoreError, StoreKey,
};

mod adopt;
pub use adopt::{AdoptEntry, AdoptOptions, AdoptOutcome};
mod conflict;
pub use conflict::{change_spec, AbortDecider, AutoDecider, FileAuditLog, NoAudit, MAX_ROUNDS};
mod doctor;
pub use doctor::{DoctorReport, Finding, FindingKind};
mod audit;
mod gc;
mod import;
pub use audit::{AuditEntry, AuditReport, NoAdvisories};
mod mv;
mod projects;
mod unify;
pub use projects::{PackageUse, ProjectInfo};
pub use unify::{UnifyGroup, UnifyMove, UnifyReport};
mod verify;
pub use gc::{EntryInfo, GcOptions, GcReport, RemovedEntry};
pub use verify::{DamagedEntry, VerifyReport};

// ───────────── configuration ─────────────

#[derive(Clone, Debug)]
pub struct Options {
    /// Force an ecosystem ("python"); otherwise it is detected from the manifest.
    pub lang: Option<String>,
    /// Interpreter request passed through to the ecosystem (Python: `--python`).
    pub python: Option<String>,
    pub link_mode: LinkMode,
    pub offline: bool,
    /// Refuse to install a package the advisory source lists as malware (needs the network; skipped with `offline`),
    /// or whose files trip the static inspector (local, so it also runs offline).
    pub malware_check: bool,
    /// CI mode (`init --locked`): fail if the lock is missing or stale, never edit the manifest or lock, never ask.
    pub locked: bool,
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
            malware_check: false,
            locked: false,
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
    /// `unify` asks whether `project` could use `name` at `version`.
    Checking {
        project: &'a Path,
        name: &'a str,
        version: &'a str,
        n: usize,
        of: usize,
    },
    Removing(&'a [String]),
    Upgrading(&'a [String]),
}

/// How many packages download at once. shortcut: fixed; measured 2-4x faster than one at a time on a
/// 40-package set, not tuned further, and a slow link or a rate-limited index would want it lower.
const FETCH_JOBS: usize = 4;

/// `Sync` because downloads report from several threads.
pub trait Reporter: Sync {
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
    /// See `Ecosystem::notes`.
    pub notes: Vec<String>,
}

// ───────────── errors ─────────────

#[derive(Debug)]
pub enum EngineError {
    NoManifest(PathBuf),
    NothingToServe,
    UnsupportedLanguage(String),
    /// `serve` would start a Python project in a folder that belongs to another language (the file says which).
    OtherLanguage(String),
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
    Advisory(AdvisoryError),
    /// Packages the advisory source lists as malware: `name version (id)`.
    KnownMalware(Vec<String>),
    /// A package whose files look like malware: `name version: file: what`.
    Suspicious(Vec<String>),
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
            Self::OtherLanguage(file) => write!(
                f,
                "this folder has a {file} and no pyproject.toml; cairn installs only Python packages, so these names \
                 would come from PyPI. If that is what you want, pass --lang python"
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
            Self::Advisory(e) => write!(f, "advisories: {}", e.0),
            Self::KnownMalware(hits) => write!(
                f,
                "refusing to install known malware: {}\nnothing was installed; details at https://osv.dev/vulnerability/<id>. \
                 To install anyway, pass --no-malware-check",
                hits.join(", ")
            ),
            Self::Suspicious(hits) => write!(
                f,
                "refusing to link a package that looks like malware:\n  {}\nit is in the store but not in your environment; \
                 `cairn vet <package>` shows the rest. To install anyway, pass --no-malware-check",
                hits.join("\n  ")
            ),
            Self::Requirements(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for EngineError {}

macro_rules! from_err {
    ($($t:ty => $v:ident),*) => { $(impl From<$t> for EngineError { fn from(e: $t) -> Self { Self::$v(e) } })* };
}
from_err!(EcoError => Eco, ResolveError => Resolve, FetchError => Fetch, StoreError => Store, LinkError => Link, RegistryError => Registry, AdvisoryError => Advisory);

// ───────────── the engine ─────────────

pub struct Engine {
    ecosystems: Vec<Box<dyn Ecosystem>>,
    store: Box<dyn Store>,
    linker: Box<dyn Linker>,
    receipts: Box<dyn Receipts>,
    registry: Box<dyn Registry>,
    decider: Box<dyn Decider>,
    audit: Box<dyn AuditLog>,
    advisories: Box<dyn Advisories>,
    inspector: Option<Box<dyn Inspector>>,
}

impl Engine {
    pub fn new(
        ecosystems: Vec<Box<dyn Ecosystem>>,
        store: Box<dyn Store>,
        linker: Box<dyn Linker>,
        receipts: Box<dyn Receipts>,
        registry: Box<dyn Registry>,
    ) -> Self {
        Self {
            ecosystems,
            store,
            linker,
            receipts,
            registry,
            decider: Box::new(AbortDecider),
            audit: Box::new(NoAudit),
            advisories: Box::new(NoAdvisories),
            inspector: None,
        }
    }

    /// Look at each package's files before linking it (when `Options::malware_check` is on).
    pub fn with_inspector(mut self, i: Box<dyn Inspector>) -> Self {
        self.inspector = Some(i);
        self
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
        let eco = self.ecosystem_for(&dir, opts.lang.as_deref())?;
        refuse_foreign_env(self.receipts.as_ref(), eco, &EnvRoot(dir.join(eco.env_dir())))?; // before a manifest is created for nothing
        let popts = ProjectOpts {
            interpreter: opts.python.clone(),
            offline: opts.offline,
            group: opts.group.clone(),
        };

        let (manifest, created) = match eco.detect(&dir) {
            Some(m) => (m, false),
            None if specs.is_empty() => return Err(EngineError::NothingToServe),
            None => {
                // The same names exist on PyPI as unrelated packages, so guessing here could install anything.
                if let Some(file) = eco.other_manifest(&dir).filter(|_| opts.lang.is_none()) {
                    return Err(EngineError::OtherLanguage(file.to_string()));
                }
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
                    if let Some(lock) = eco.lock_name() {
                        let _ = fs::remove_file(dir.join(lock));
                    }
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
        let dir = abs(dir)?;
        let eco = self.ecosystem_for(&dir, None)?;
        let env = EnvRoot(dir.join(eco.env_dir()));
        let receipt = self.receipts.load(&env)?;
        if receipt.project_id.is_none() {
            return Err(EngineError::Io(format!(
                "no cairn environment in {}; run `cairn init` first",
                env.0.display()
            )));
        }
        Ok(receipt.installed().iter().map(|k| eco.export_line(k)).collect())
    }

    /// The common start of `remove` and `upgrade`: a project that already has a manifest and a usable venv.
    fn existing_project(
        &self,
        dir: &Path,
        opts: &Options,
    ) -> Result<(PathBuf, &dyn Ecosystem, ManifestRef, ProjectOpts), EngineError> {
        let dir = abs(dir)?;
        let eco = self.ecosystem_for(&dir, opts.lang.as_deref())?;
        refuse_foreign_env(self.receipts.as_ref(), eco, &EnvRoot(dir.join(eco.env_dir())))?;
        let manifest = eco.detect(&dir).ok_or_else(|| EngineError::NoManifest(dir.clone()))?;
        let popts = ProjectOpts {
            interpreter: opts.python.clone(),
            offline: opts.offline,
            group: opts.group.clone(),
        };
        Ok((dir, eco, manifest, popts))
    }

    /// The registered ecosystem with this id, if any (a registry row can name one this build does not have).
    pub(crate) fn eco_of(&self, id: &EcosystemId) -> Option<&dyn Ecosystem> {
        self.ecosystems.iter().find(|e| e.id() == *id).map(|e| e.as_ref())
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
        let env = EnvRoot(dir.join(eco.env_dir()));

        // 1. The environment itself. Never clobber a directory that is not an environment.
        let mut env_created = false;
        if !eco.is_environment(&env.0) {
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
        refuse_foreign_env(self.receipts.as_ref(), eco, &env)?;

        // 2. One cairn per project at a time.
        let _project_lock = lock_project(&env)?;

        // 3. Identity: the id lives in the receipt, so it follows the project if the folder moves.
        let mut receipt = self.receipts.load(&env)?;
        let id = receipt
            .project_id
            .clone()
            .unwrap_or_else(|| ProjectId(uuid::Uuid::new_v4().to_string()));
        receipt.project_id = Some(id.clone());
        self.receipts.save(&env, &receipt)?;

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
                locked: opts.locked,
                env: Some(env.clone()),
            },
            rep,
        )?;

        // 5. Take the shared store lock *before* planning and hold it until the registry is updated:
        //    GC takes the exclusive lock, so it can neither remove an entry the plan counts on nor
        //    observe links the registry does not know about yet.
        let shared = self.store.lock_shared()?;

        // Heal first: an entry whose files vanished would otherwise look "installed" and never be planned again.
        for key in self.receipts.broken(&env, &receipt) {
            if let Some(outcome) = receipt.take(&key) {
                let _ = self.linker.remove(&env, &outcome); // what is left of it; missing files are fine
            }
        }

        // 6. Plan. Validation is what makes the plan executable.
        let installed = receipt.installed();
        let plan = plan(&desired, &installed, &|k| self.store.get(k).is_some()).validate(eco, &desired)?;
        let check_note = if opts.malware_check && !opts.offline {
            self.refuse_malware(&plan.steps)?
        } else {
            None
        };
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
            notes: eco.notes(dir, &env.0, opts.python.as_deref()),
        };
        report.notes.extend(check_note);

        // Downloads run side by side; the walk below then consumes them in plan order, so a failed download still
        // leaves every earlier package linked, exactly as when they ran one at a time.
        let to_fetch: Vec<&LockedPackage> = plan
            .steps
            .iter()
            .filter_map(|s| if let Step::Fetch(p) = s { Some(p) } else { None })
            .collect();
        let mut fetched = self.prefetch(eco, &env, &to_fetch, &shared, rep).into_iter();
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
                        self.receipts.save(&env, &receipt)?;
                        report.unlinked += 1;
                    }
                    Step::Fetch(_) => {
                        match fetched.next().flatten() {
                            Some(Ok(())) => report.fetched += 1,
                            Some(Err(e)) => return Err(e),
                            // Never started because an earlier download failed; that error is what to show.
                            None => return Err(EngineError::Io("a download was skipped after another failed".into())),
                        }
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
                        if let Some(inspector) = self.inspector.as_deref().filter(|_| opts.malware_check) {
                            let hits: Vec<String> = inspector
                                .inspect(&art.root)
                                .into_iter()
                                .map(|h| format!("{} {}: {h}", key.name.as_str(), key.version))
                                .collect();
                            if !hits.is_empty() {
                                return Err(EngineError::Suspicious(hits));
                            }
                        }
                        let materialization = eco.env().materialize(&env, &art)?;
                        let outcome = self.linker.apply(&art, &env, &materialization, opts.link_mode)?;
                        if !report.modes.contains(&outcome.mode) {
                            report.modes.push(outcome.mode);
                        }
                        receipt.record(key.clone(), outcome);
                        self.receipts.save(&env, &receipt)?; // progress survives a crash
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

    /// Asks the advisory source about the packages this run would newly link, and refuses if any is listed as
    /// malware (OSV ids start with `MAL-`; ordinary vulnerabilities do not block an install). Packages already
    /// in the environment are not asked about again. If the source cannot be reached the install goes ahead and
    /// the returned note says the check did not happen.
    fn refuse_malware(&self, steps: &[Step]) -> Result<Option<String>, EngineError> {
        let new: Vec<StoreKey> = steps
            .iter()
            .filter_map(|s| if let Step::Link(k) = s { Some(k.clone()) } else { None })
            .collect();
        if new.is_empty() {
            return Ok(None);
        }
        match self.advisories.check(&new) {
            Ok(found) => {
                let hits: Vec<String> = found
                    .iter()
                    .filter_map(|(k, ids)| {
                        let id = ids.iter().find(|i| i.starts_with("MAL-"))?;
                        Some(format!("{} {} ({id})", k.name.as_str(), k.version))
                    })
                    .collect();
                if hits.is_empty() {
                    Ok(None)
                } else {
                    Err(EngineError::KnownMalware(hits))
                }
            }
            Err(e) => Ok(Some(format!(
                "could not check for known malware ({}); installing anyway",
                e.0
            ))),
        }
    }

    /// Runs the downloads on up to `FETCH_JOBS` threads. The result for each package is at its own index.
    /// After a failure only packages *after* it are skipped, so everything before it still completes.
    fn prefetch(
        &self,
        eco: &dyn Ecosystem,
        env: &EnvRoot,
        pkgs: &[&LockedPackage],
        shared: &SharedLock,
        rep: &dyn Reporter,
    ) -> Vec<Option<Result<(), EngineError>>> {
        let results: Mutex<Vec<Option<Result<(), EngineError>>>> = Mutex::new((0..pkgs.len()).map(|_| None).collect());
        let (next, first_failed) = (AtomicUsize::new(0), AtomicUsize::new(usize::MAX));
        std::thread::scope(|s| {
            for _ in 0..FETCH_JOBS.min(pkgs.len()) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    if i >= pkgs.len() || i > first_failed.load(Ordering::SeqCst) {
                        break;
                    }
                    let r = self.fetch_one(eco, env, pkgs[i], shared, rep, i + 1, pkgs.len());
                    if r.is_err() {
                        first_failed.fetch_min(i, Ordering::SeqCst);
                    }
                    if let Ok(mut g) = results.lock() {
                        g[i] = Some(r);
                    }
                });
            }
        });
        results.into_inner().unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_one(
        &self,
        eco: &dyn Ecosystem,
        env: &EnvRoot,
        pkg: &LockedPackage,
        shared: &SharedLock,
        rep: &dyn Reporter,
        n: usize,
        of: usize,
    ) -> Result<(), EngineError> {
        let (name, version) = (pkg.key.name.as_str(), pkg.key.version.as_str());
        rep.event(Event::Fetching { name, version, n, of });
        let started = Instant::now();
        let staging = self.store.stage(&pkg.key, shared)?;
        eco.fetcher().fetch(pkg, env, &staging.path)?;
        self.store.commit(staging, shared)?; // a failed fetch drops `staging`: nothing is left behind
        rep.event(Event::Fetched {
            name,
            version,
            n,
            of,
            bytes: self.store.get(&pkg.key).map_or(0, |a| gc::tree_size(&a.root)),
            elapsed: started.elapsed(),
        });
        Ok(())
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
fn refuse_foreign_env(receipts: &dyn Receipts, eco: &dyn Ecosystem, env: &EnvRoot) -> Result<(), EngineError> {
    if eco.is_environment(&env.0) && !receipts.path(env).is_file() {
        let packages = eco.foreign_packages(&env.0);
        if packages > 0 {
            return Err(EngineError::ForeignEnvironment {
                path: env.0.clone(),
                packages,
            });
        }
    }
    Ok(())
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
