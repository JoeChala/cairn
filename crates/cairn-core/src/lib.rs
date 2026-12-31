//! cairn-core: language-agnostic domain, ports and pure planners. No I/O here.
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

// ───────────── domain types ─────────────
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EcosystemId(String);
impl EcosystemId {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Already normalised by the owning ecosystem (PEP 503 for Python).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackageName(String);
impl PackageName {
    pub fn from_normalized(s: String) -> Self {
        Self(s)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// ABI/platform discriminator, opaque to the core: "py3-none-any", "cp312-cp312-manylinux_2_28_x86_64".
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Variant(pub String);

/// Identity of one immutable store entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StoreKey {
    pub eco: EcosystemId,
    pub name: PackageName,
    pub version: String, // ecosystem-defined; core never parses it
    pub variant: Variant,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectId(pub String); // UUID, also written to <env>/.cairn/id
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvRoot(pub PathBuf);

#[derive(Clone, Debug)]
pub struct Requirement {
    pub name: PackageName,
    pub spec: String, /* opaque, e.g. ">=2,<3" */
}
#[derive(Clone, Debug)]
pub struct ManifestRef {
    pub eco: EcosystemId,
    pub path: PathBuf,
}
#[derive(Clone, Debug)]
pub struct Requirements {
    pub manifest: ManifestRef,
    pub direct: Vec<Requirement>,
}

#[derive(Clone, Debug)]
/// One pinned package. `hashes` are the accepted sha256 digests of every artifact the ecosystem
/// might install for it; the fetcher must refuse anything that matches none of them.
pub struct LockedPackage {
    pub key: StoreKey,
    pub hashes: Vec<String>,
}
/// The fully pinned result of resolution. Keyed by StoreKey so Cargo can hold 2 versions of a crate;
/// Python's "one version per name" rule is enforced by Ecosystem::validate, not by the type.
#[derive(Clone, Debug, Default)]
pub struct LockSet(pub BTreeMap<StoreKey, LockedPackage>);

// ───────────── errors ─────────────
#[derive(Debug)]
pub struct EcoError(pub String);
#[derive(Debug)]
pub struct FetchError(pub String);
#[derive(Debug)]
pub struct StoreError(pub String);
#[derive(Debug)]
pub struct LinkError(pub String);
#[derive(Debug)]
pub struct RegistryError(pub String);
#[derive(Debug)]
pub struct AdvisoryError(pub String);

#[derive(Clone, Debug)]
pub struct Conflict {
    pub involved: Vec<Requirement>,
    pub explanation: String,
}
#[derive(Debug)]
pub enum ResolveError {
    Conflict(Conflict),
    NoCompatibleArtifact { name: PackageName, detail: String },
    BuildFailed { name: PackageName, log: String },
    Network(String),
    Tool(String), // uv missing / crashed / unparsable output
}

// ───────────── PORT 1: Ecosystem (what differs per language) ─────────────
/// The answer to "could this project use that version?".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accepts {
    Yes,
    /// The project's own constraints (or its dependencies') rule it out.
    No,
    /// The question could not be answered (no network, a tool failure); callers treat it as `No`.
    Unknown(String),
}

pub trait Ecosystem: Send + Sync {
    fn id(&self) -> EcosystemId;
    /// Auto-detection: pyproject.toml / requirements.txt -> python, Cargo.toml -> rust.
    fn detect(&self, project_dir: &Path) -> Option<ManifestRef>;
    fn normalize_name(&self, raw: &str) -> PackageName;
    fn read_requirements(&self, m: &ManifestRef) -> Result<Requirements, EcoError>;
    /// Ecosystem invariants on a lock set (Python: exactly one version per name).
    fn validate(&self, lock: &LockSet) -> Result<(), EcoError>;

    fn resolver(&self) -> &dyn Resolver;
    fn fetcher(&self) -> &dyn Fetcher;
    fn env(&self) -> &dyn EnvLayout;
    fn editor(&self) -> &dyn ManifestEditor;

    // ----- what the engine needs to know about this ecosystem's files and folders -----

    /// The project's environment folder, relative to the project (Python: `.venv`).
    fn env_dir(&self) -> &str;
    /// Is `path` a working environment of this ecosystem (Python: it has a `pyvenv.cfg`)?
    fn is_environment(&self, path: &Path) -> bool;
    /// File name of the manifest cairn edits (Python: `pyproject.toml`).
    fn manifest_name(&self) -> &str;
    /// File the resolver writes next to the manifest (Python: `uv.lock`); removed again if a first run fails.
    fn lock_name(&self) -> Option<&str> {
        None
    }
    /// How many packages `env` holds that cairn did not put there.
    fn foreign_packages(&self, _env: &Path) -> usize {
        0
    }
    /// Another language's manifest found in `dir`, which makes a new project of this one there look like a mistake.
    fn other_manifest(&self, _dir: &Path) -> Option<&str> {
        None
    }
    /// Other tools' lock files; cairn resolves on its own and would not honour their pins.
    fn foreign_locks(&self) -> &[&str] {
        &[]
    }
    /// A file other than the manifest that `import` can build a project from (Python: `requirements.txt`).
    fn import_source(&self, _dir: &Path) -> Option<PathBuf> {
        None
    }
    /// Reads such a file into requirement specifiers, or says exactly what it cannot handle.
    fn parse_import(&self, _file: &Path) -> Result<Vec<String>, EcoError> {
        Err(EcoError("importing is not supported for this language".into()))
    }
    /// The interpreter an existing environment runs on, when that can be told.
    fn environment_interpreter(&self, _env: &Path) -> Option<String> {
        None
    }
    /// Folder names `adopt` never searches (vendored code, caches, build output).
    fn skip_dirs(&self) -> &[&str] {
        &[]
    }
    /// Could the project in `project_dir` (environment `env`) run on `key` instead of what it holds now? Asks
    /// the resolver; never changes the project. The default says it cannot tell.
    fn accepts(&self, _project_dir: &Path, _env: &Path, _key: &StoreKey, _offline: bool) -> Accepts {
        Accepts::Unknown("this language cannot tell".into())
    }
    /// Things worth telling the user after an install that the install itself cannot fix (for Python: the
    /// project's own package is not installed, `--python` did not change an existing venv).
    fn notes(&self, _project_dir: &Path, _env: &Path, _requested_interpreter: Option<&str>) -> Vec<String> {
        Vec::new()
    }
    /// One line of an exported list of what is installed.
    fn export_line(&self, key: &StoreKey) -> String {
        format!("{} {}", key.name.as_str(), key.version)
    }

    /// Ways to edit the manifest so `c` goes away, best first. Empty when this ecosystem cannot tell.
    fn propose(&self, _c: &Conflict, _req: &Requirements) -> Vec<Proposal> {
        Vec::new()
    }
}

pub struct ResolveHints {
    pub prefer_locked: Option<LockSet>,
    pub offline: bool,
    /// CI mode: the lock must already be up to date. Resolving may not write it, and a conflict is an error.
    pub locked: bool,
    /// The environment the result will be installed into (Python: selects the interpreter and ABI).
    pub env: Option<EnvRoot>,
}
pub trait Resolver: Send + Sync {
    fn resolve(&self, req: &Requirements, hints: &ResolveHints) -> Result<LockSet, ResolveError>;
}

pub trait Fetcher: Send + Sync {
    /// Populate `staging` (an empty dir owned by the Store) with the package's files.
    /// `env` identifies the target environment (Python: which interpreter/ABI to fetch for).
    fn fetch(&self, pkg: &LockedPackage, env: &EnvRoot, staging: &Path) -> Result<(), FetchError>;
}

#[derive(Clone, Debug, Default)]
pub struct ProjectOpts {
    pub interpreter: Option<String>,
    pub offline: bool,
    /// Dependency group that `add` and `remove` act on (Python: `--group dev`); `None` = the main dependencies.
    pub group: Option<String>,
}

/// Creating and editing the manifest (Python: delegated to `uv init` / `uv add`).
pub trait ManifestEditor: Send + Sync {
    /// Creates a minimal manifest in `dir`; fails if one already exists.
    fn create(&self, dir: &Path, opts: &ProjectOpts) -> Result<ManifestRef, EcoError>;
    /// Adds requirements and updates the lock. Does not install anything.
    fn add(&self, m: &ManifestRef, specs: &[String], opts: &ProjectOpts) -> Result<(), ResolveError>;
    /// Removes requirements by name and updates the lock. Does not touch any environment.
    fn remove(&self, m: &ManifestRef, names: &[String], opts: &ProjectOpts) -> Result<(), ResolveError>;
    /// Re-resolves to the newest allowed versions: the named packages, or all when `names` is empty.
    fn upgrade(&self, m: &ManifestRef, names: &[String], opts: &ProjectOpts) -> Result<(), ResolveError>;
}

// What to put where. The ecosystem *describes*, the core *executes* (pure policy vs. mechanics).
#[derive(Clone, Debug)]
pub enum FileAction {
    Link {
        from: PathBuf, /* rel. artifact root */
        to: PathBuf,   /* rel. env root */
    },
    Copy {
        from: PathBuf,
        to: PathBuf,
    }, // dist-info/RECORD etc.
    Write {
        to: PathBuf,
        contents: Vec<u8>,
        executable: bool,
    }, // generated entry-point scripts
}
#[derive(Clone, Debug)]
pub struct Materialization {
    pub key: StoreKey,
    pub actions: Vec<FileAction>,
}

pub struct EnvOpts {
    pub interpreter: Option<String>,
}
pub trait EnvLayout: Send + Sync {
    fn create(&self, root: &EnvRoot, opts: &EnvOpts) -> Result<(), EcoError>; // python: `uv venv`
    fn materialize(&self, env: &EnvRoot, art: &StoredArtifact) -> Result<Materialization, EcoError>;
}

// ───────────── PORT 2: Store (immutable, content-addressed-ish) ─────────────
/// Proof-of-lock tokens. They own an opaque guard (e.g. a locked file) and release it on drop.
/// Only Store implementations are expected to mint them.
pub struct SharedLock {
    _guard: Box<dyn std::any::Any + Send + Sync>,
}
pub struct ExclusiveLock {
    _guard: Box<dyn std::any::Any + Send>,
}
impl SharedLock {
    /// `Sync` because several downloads borrow the same lock at once.
    pub fn new(guard: impl std::any::Any + Send + Sync) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}
impl ExclusiveLock {
    pub fn new(guard: impl std::any::Any + Send) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StoredArtifact {
    pub key: StoreKey,
    pub root: PathBuf,
}

/// RAII: dropped without `commit` => staging dir is deleted. Crash-safe by construction.
pub struct Staging {
    pub key: StoreKey,
    pub path: PathBuf,
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub trait Store: Send + Sync {
    fn lock_shared(&self) -> Result<SharedLock, StoreError>;
    fn lock_exclusive(&self) -> Result<ExclusiveLock, StoreError>;

    fn get(&self, key: &StoreKey) -> Option<StoredArtifact>;
    fn keys(&self) -> Result<Vec<StoreKey>, StoreError>;
    fn stage(&self, key: &StoreKey, _l: &SharedLock) -> Result<Staging, StoreError>;
    /// atomic rename into place + chmod -R a-w
    fn commit(&self, s: Staging, _l: &SharedLock) -> Result<StoredArtifact, StoreError>;
    /// Deleting requires proof of exclusivity.
    fn remove(&self, key: &StoreKey, _l: &ExclusiveLock) -> Result<(), StoreError>;
    /// Deletes every unfinished insert. Needs the exclusive lock because that proves none is running
    /// (inserting holds the shared one), so whatever is left was abandoned by a crashed process.
    fn clear_staging(&self, _l: &ExclusiveLock) -> Result<(), StoreError>;
    /// Sum of extra hardlinks (st_nlink - 1) over the entry's files; `None` if the entry is missing.
    /// Only meaningful for hardlink-mode envs: 0 proves nothing for symlink/copy envs, so GC
    /// treats it as a second signal that can only *veto* deletion, never authorise it alone.
    fn external_links(&self, key: &StoreKey) -> Result<Option<u64>, StoreError>;
    /// Re-hashes an entry against the hashes recorded when it was committed.
    fn verify(&self, key: &StoreKey, _l: &SharedLock) -> Result<Integrity, StoreError>;
    /// Records the entry's *current* contents as the expected ones. For entries committed before hashes
    /// existed (trust on first use), so only run it when you believe the store is intact.
    fn record_baseline(&self, key: &StoreKey, _l: &SharedLock) -> Result<(), StoreError>;
}

/// What `Store::verify` found for one entry. Paths are relative to the entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Integrity {
    Intact,
    /// No hashes were recorded for this entry, so nothing can be said about it.
    Unverified,
    Damaged {
        changed: Vec<String>,
        missing: Vec<String>,
        extra: Vec<String>,
    },
}

// ───────────── PORT 3: Linker (mechanics) ─────────────
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkMode {
    Hardlink,
    Symlink,
    Copy,
}
/// What one `apply` actually did. Everything is relative to the env root so a project can move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkOutcome {
    /// The mode really used, after any fallback (hardlink -> symlink -> copy).
    pub mode: LinkMode,
    /// Every destination that belongs to this artifact (including pre-existing identical ones).
    pub files: Vec<PathBuf>,
    /// Directories this apply created; only these may be pruned on removal, so shared
    /// directories such as `site-packages` are never deleted.
    pub dirs: Vec<PathBuf>,
}

pub trait Linker: Send + Sync {
    /// All-or-nothing: on error, everything this call created is rolled back.
    /// Idempotent: re-applying an identical materialization succeeds.
    fn apply(
        &self,
        art: &StoredArtifact,
        env: &EnvRoot,
        m: &Materialization,
        mode: LinkMode,
    ) -> Result<LinkOutcome, LinkError>;
    fn remove(&self, env: &EnvRoot, outcome: &LinkOutcome) -> Result<(), LinkError>;
}

/// What cairn put in one environment: the ground truth for removal, GC and `doctor`.
/// A plain value; reading and writing it is the `Receipts` port.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    pub project_id: Option<ProjectId>,
    entries: BTreeMap<StoreKey, LinkOutcome>,
}

impl Receipt {
    pub fn new(project_id: Option<ProjectId>) -> Self {
        Self {
            project_id,
            entries: BTreeMap::new(),
        }
    }
    pub fn record(&mut self, key: StoreKey, outcome: LinkOutcome) {
        self.entries.insert(key, outcome);
    }
    /// Removes and returns an entry, so the caller can hand it to `Linker::remove`.
    pub fn take(&mut self, key: &StoreKey) -> Option<LinkOutcome> {
        self.entries.remove(key)
    }
    pub fn installed(&self) -> BTreeSet<StoreKey> {
        self.entries.keys().cloned().collect()
    }
    pub fn entries(&self) -> impl Iterator<Item = (&StoreKey, &LinkOutcome)> {
        self.entries.iter()
    }
}

// ───────────── PORT 3b: Receipts (per-environment record) ─────────────
pub trait Receipts: Send + Sync {
    fn path(&self, env: &EnvRoot) -> PathBuf;
    /// A missing receipt is an empty one (fresh env); an unreadable or newer-format one is an error.
    fn load(&self, env: &EnvRoot) -> Result<Receipt, LinkError>;
    /// Atomic: a crash leaves the old receipt or the new one, never half of one.
    fn save(&self, env: &EnvRoot, receipt: &Receipt) -> Result<(), LinkError>;
    /// Recorded files that are missing, or symlinks whose target is gone.
    fn dangling(&self, env: &EnvRoot, receipt: &Receipt) -> Vec<PathBuf>;
    /// Entries with a recorded file that is gone. Dropping them from the receipt lets the next plan link
    /// them again. A lost *store* entry is not listed: the plan fetches it by itself, and the links the
    /// venv holds are still good (a hardlink keeps the data alive), so they must not be torn up first.
    fn broken(&self, env: &EnvRoot, receipt: &Receipt) -> Vec<StoreKey>;
}

// ───────────── PORT 4: Registry (derived index, rebuildable) ─────────────
#[derive(Clone, Debug)]
pub struct ProjectRecord {
    pub id: ProjectId,
    pub eco: EcosystemId,
    pub project_dir: PathBuf,
    pub env: EnvRoot,
    pub last_seen: SystemTime,
}
pub trait Registry: Send + Sync {
    fn upsert_project(&self, p: &ProjectRecord) -> Result<(), RegistryError>;
    fn set_env_contents(&self, id: &ProjectId, keys: &BTreeSet<StoreKey>) -> Result<(), RegistryError>;
    fn projects(&self) -> Result<Vec<ProjectRecord>, RegistryError>;
    fn referenced_keys(&self, id: &ProjectId) -> Result<BTreeSet<StoreKey>, RegistryError>;
    fn forget(&self, id: &ProjectId) -> Result<(), RegistryError>;
}

// ───────────── Conflict policy (strategy + human-in-the-loop) ─────────────
#[derive(Clone, Debug)]
pub enum ManifestChange {
    Constrain(Requirement),
    Override(Requirement),
    Relax(PackageName),
}
#[derive(Clone, Debug)]
pub struct Proposal {
    pub change: ManifestChange,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Apply(usize),
    Abort,
}
/// Interactive impl prompts; the auto impl picks the first proposal. Same orchestration code.
pub trait Decider: Send + Sync {
    fn decide(&self, c: &Conflict, ps: &[Proposal]) -> Decision;
}
#[derive(Clone, Debug)]
pub enum AuditEvent {
    ProposalApplied(Proposal),
    ProposalRejected(Proposal),
    GcRemoved(StoreKey),
}
pub trait AuditLog: Send + Sync {
    fn record(&self, e: &AuditEvent);
}

// ───────────── PORT 6: Advisories (known vulnerabilities) ─────────────
/// Asks a vulnerability database about package versions. Only the ecosystem, name and version of each package
/// may leave the machine: no project names, no paths.
pub trait Advisories: Send + Sync {
    /// For each package that has known advisories, its advisory ids. Packages with none are left out.
    /// Several keys that differ only by variant count once.
    fn check(&self, packages: &[StoreKey]) -> Result<Vec<(StoreKey, Vec<String>)>, AdvisoryError>;
}

// ───────────── PORT 7: Inspector (static look at a stored package) ─────────────
/// Reads a package's files without running anything and names what looks like malware. Used before linking, so a
/// payload in a `.pth` file never gets the chance to run at the next interpreter start.
pub trait Inspector: Send + Sync {
    /// One line per serious concern ("file: what"); empty when nothing alarming was found. Not a safety verdict.
    fn inspect(&self, root: &Path) -> Vec<String>;
}

// ───────────── Pure planner with typestate ─────────────
#[derive(Clone, Debug)]
pub enum Step {
    Fetch(LockedPackage),
    Link(StoreKey),
    Unlink(StoreKey),
}
pub struct Draft;
pub struct Validated;
pub struct Plan<S> {
    pub steps: Vec<Step>,
    _s: PhantomData<S>,
}

pub fn plan(desired: &LockSet, installed: &BTreeSet<StoreKey>, in_store: &dyn Fn(&StoreKey) -> bool) -> Plan<Draft> {
    let mut steps = Vec::new();
    // Unlink first: a new version of a package ships the same paths as the old one, so the
    // old files must be gone before the new ones are linked.
    for k in installed {
        if !desired.0.contains_key(k) {
            steps.push(Step::Unlink(k.clone()));
        }
    }
    for (k, pkg) in &desired.0 {
        if !in_store(k) {
            steps.push(Step::Fetch(pkg.clone()));
        }
        if !installed.contains(k) {
            steps.push(Step::Link(k.clone()));
        }
    }
    Plan { steps, _s: PhantomData }
}
impl Plan<Draft> {
    pub fn validate(self, eco: &dyn Ecosystem, desired: &LockSet) -> Result<Plan<Validated>, EcoError> {
        eco.validate(desired)?;
        Ok(Plan {
            steps: self.steps,
            _s: PhantomData,
        })
    }
}

// ───────────── Pure GC planner ─────────────
pub struct GcPolicy {
    pub project_ttl: Duration,
    pub entry_grace: Duration,
}
pub trait FsProbe {
    fn project_alive(&self, p: &ProjectRecord) -> bool; // env dir + manifest exist, id file matches
    fn entry_age(&self, k: &StoreKey) -> Duration;
}
#[derive(Debug, Default)]
pub struct GcPlan {
    pub dead_projects: Vec<ProjectId>,
    pub removable: Vec<StoreKey>,
}

pub fn plan_gc(
    projects: &[ProjectRecord],
    refs_of: &dyn Fn(&ProjectId) -> BTreeSet<StoreKey>,
    all_keys: &[StoreKey],
    external_links: &dyn Fn(&StoreKey) -> Option<u64>,
    probe: &dyn FsProbe,
    policy: &GcPolicy,
    now: SystemTime,
) -> GcPlan {
    let mut plan = GcPlan::default();
    let mut live_refs = BTreeSet::new();
    for p in projects {
        let stale = now.duration_since(p.last_seen).unwrap_or_default() > policy.project_ttl;
        if !probe.project_alive(p) && stale {
            plan.dead_projects.push(p.id.clone());
        } else {
            live_refs.extend(refs_of(&p.id));
        } // mark
    }
    for k in all_keys {
        // sweep
        let registry_unused = !live_refs.contains(k);
        let kernel_unused = matches!(external_links(k), None | Some(0)); // defence in depth
        if registry_unused && kernel_unused && probe.entry_age(k) > policy.entry_grace {
            plan.removable.push(k.clone());
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, v: &str) -> StoreKey {
        StoreKey {
            eco: EcosystemId::new("python"),
            name: PackageName::from_normalized(name.into()),
            version: v.into(),
            variant: Variant("py3-none-any".into()),
        }
    }
    fn locked(k: &StoreKey) -> LockedPackage {
        LockedPackage {
            key: k.clone(),
            hashes: vec![],
        }
    }
    fn lockset(ks: &[StoreKey]) -> LockSet {
        LockSet(ks.iter().map(|k| (k.clone(), locked(k))).collect())
    }

    #[test]
    fn plan_unlinks_stale_first_then_fetches_missing_and_links_new() {
        let (a, b, c) = (key("a", "1"), key("b", "1"), key("c", "1"));
        let desired = lockset(&[a.clone(), b.clone()]);
        let installed: BTreeSet<_> = [b.clone(), c.clone()].into();
        let in_store = |k: &StoreKey| *k == b || *k == c;
        let p = plan(&desired, &installed, &in_store);
        let kinds: Vec<String> = p
            .steps
            .iter()
            .map(|s| match s {
                Step::Fetch(p) => format!("fetch {}", p.key.name.as_str()),
                Step::Link(k) => format!("link {}", k.name.as_str()),
                Step::Unlink(k) => format!("unlink {}", k.name.as_str()),
            })
            .collect();
        assert_eq!(kinds, ["unlink c", "fetch a", "link a"]);
    }

    #[test]
    fn plan_is_empty_once_converged() {
        let a = key("a", "1");
        let desired = lockset(std::slice::from_ref(&a));
        let installed: BTreeSet<_> = [a.clone()].into();
        assert!(plan(&desired, &installed, &|_| true).steps.is_empty());
    }

    struct Probe {
        alive: bool,
        age: Duration,
    }
    impl FsProbe for Probe {
        fn project_alive(&self, _: &ProjectRecord) -> bool {
            self.alive
        }
        fn entry_age(&self, _: &StoreKey) -> Duration {
            self.age
        }
    }
    fn project(id: &str, last_seen: SystemTime) -> ProjectRecord {
        ProjectRecord {
            id: ProjectId(id.into()),
            eco: EcosystemId::new("python"),
            project_dir: "/p".into(),
            env: EnvRoot("/p/.venv".into()),
            last_seen,
        }
    }
    const DAY: Duration = Duration::from_secs(86_400);
    fn policy() -> GcPolicy {
        GcPolicy {
            project_ttl: 30 * DAY,
            entry_grace: DAY,
        }
    }

    #[test]
    fn gc_never_removes_entries_of_live_projects() {
        let (shared, only_dead) = (key("shared", "1"), key("dead-only", "1"));
        let now = SystemTime::now();
        let live = project("live", now);
        let dead = project("dead", now - 90 * DAY);
        let refs = |id: &ProjectId| -> BTreeSet<StoreKey> {
            if id.0 == "live" {
                [shared.clone()].into()
            } else {
                [shared.clone(), only_dead.clone()].into()
            }
        };
        // `live` is alive on disk; `dead` is gone and stale.
        struct ByName;
        impl FsProbe for ByName {
            fn project_alive(&self, p: &ProjectRecord) -> bool {
                p.id.0 == "live"
            }
            fn entry_age(&self, _: &StoreKey) -> Duration {
                365 * DAY
            }
        }
        let g = plan_gc(
            &[live, dead],
            &refs,
            &[shared.clone(), only_dead.clone()],
            &|_| Some(0),
            &ByName,
            &policy(),
            now,
        );
        assert_eq!(g.dead_projects, vec![ProjectId("dead".into())]);
        assert_eq!(g.removable, vec![only_dead]);
    }

    #[test]
    fn gc_keeps_recently_missing_projects_and_young_entries_and_kernel_referenced_entries() {
        let k = key("x", "1");
        let now = SystemTime::now();
        let missing_but_recent = project("p", now - DAY); // venv absent, but within TTL
        let refs = |_: &ProjectId| BTreeSet::from([k.clone()]);
        let g = plan_gc(
            &[missing_but_recent],
            &refs,
            std::slice::from_ref(&k),
            &|_| Some(0),
            &Probe {
                alive: false,
                age: 365 * DAY,
            },
            &policy(),
            now,
        );
        assert!(
            g.dead_projects.is_empty() && g.removable.is_empty(),
            "within TTL => still a root"
        );

        // Unreferenced in the registry, but the kernel says a venv still hardlinks it.
        let g = plan_gc(
            &[],
            &|_| BTreeSet::new(),
            std::slice::from_ref(&k),
            &|_| Some(2),
            &Probe {
                alive: true,
                age: 365 * DAY,
            },
            &policy(),
            now,
        );
        assert!(
            g.removable.is_empty(),
            "nlink veto protects entries the registry forgot"
        );

        // Unreferenced and unlinked, but younger than the grace period.
        let g = plan_gc(
            &[],
            &|_| BTreeSet::new(),
            std::slice::from_ref(&k),
            &|_| Some(0),
            &Probe {
                alive: true,
                age: DAY / 2,
            },
            &policy(),
            now,
        );
        assert!(g.removable.is_empty(), "grace period protects fresh entries");
    }
}
