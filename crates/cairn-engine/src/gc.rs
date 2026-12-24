//! Garbage collection and store listing.
//!
//! GC is a mark-and-sweep over the store, with the *registered projects* as roots:
//!
//! * **mark**: every store entry referenced by a project that is still alive (or recently seen);
//! * **sweep**: entries that nothing references, that no venv hardlinks, and that are older than
//!   a grace period.
//!
//! The decision logic is the pure [`cairn_core::plan_gc`]. This module only feeds it honest inputs
//! and executes the result under the **exclusive** store lock (a running `init`/`serve` holds the
//! shared lock until its registry update, so GC can never observe a half-recorded install).
//!
//! Inputs err on the side of "in use":
//! * a live project's references are the *union* of the registry and its env receipt, so a stale
//!   registry can make GC keep too much but never delete something a venv still links;
//! * a failure to read an entry's hardlink count counts as "heavily linked".

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use cairn_core::{plan_gc, FsProbe, GcPolicy, ProjectId, ProjectRecord, Receipts, StoreKey};

use crate::{Engine, EngineError};

const DAY: Duration = Duration::from_secs(86_400);

#[derive(Clone, Debug)]
pub struct GcOptions {
    /// A project whose environment is gone is still treated as a root until it has gone unseen
    /// for this long, so an unmounted drive or a moved folder does not lose its cache.
    pub project_ttl: Duration,
    /// Entries younger than this are never removed (an install may be about to link them).
    pub entry_grace: Duration,
    /// Compute and report the plan without changing anything.
    pub dry_run: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            project_ttl: 30 * DAY,
            entry_grace: DAY,
            dry_run: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RemovedEntry {
    pub key: StoreKey,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub struct GcReport {
    pub dry_run: bool,
    /// Registered projects that are gone and past the TTL; forgotten unless `dry_run`.
    pub dead_projects: Vec<ProjectRecord>,
    /// Store entries removed (or that would be, in a dry run).
    pub removed: Vec<RemovedEntry>,
    /// Entries left in the store.
    pub kept: usize,
}

impl GcReport {
    pub fn reclaimed_bytes(&self) -> u64 {
        self.removed.iter().map(|r| r.bytes).sum()
    }
}

/// One row of `cairn ls`.
#[derive(Clone, Debug)]
pub struct EntryInfo {
    pub key: StoreKey,
    pub bytes: u64,
    /// Live projects that reference this entry.
    pub used_by: usize,
    /// Nothing live references it and no venv hardlinks it (ignoring the grace period).
    pub unused: bool,
}

struct Analysis {
    projects: Vec<ProjectRecord>,
    keys: Vec<StoreKey>,
    dead: BTreeSet<ProjectId>,
    removable: Vec<StoreKey>,
    used_by: BTreeMap<StoreKey, usize>,
}

impl Engine {
    /// Removes unreferenced store entries and forgets dead projects.
    pub fn gc(&self, opts: &GcOptions) -> Result<GcReport, EngineError> {
        // Blocks while an init/serve is running: it holds the shared lock until its registry update.
        let excl = self.store.lock_exclusive()?;
        let policy = GcPolicy {
            project_ttl: opts.project_ttl,
            entry_grace: opts.entry_grace,
        };
        let a = self.analyse(&policy)?;
        if !opts.dry_run {
            self.store.clear_staging(&excl)?; // leftovers of installs that were killed mid-download
        }

        let removed: Vec<RemovedEntry> = a
            .removable
            .iter()
            .map(|k| RemovedEntry {
                key: k.clone(),
                bytes: self.entry_bytes(k),
            })
            .collect();
        let dead_projects: Vec<ProjectRecord> = a.projects.iter().filter(|p| a.dead.contains(&p.id)).cloned().collect();

        if !opts.dry_run {
            for p in &dead_projects {
                self.registry.forget(&p.id)?;
            }
            for r in &removed {
                self.store.remove(&r.key, &excl)?;
                self.audit.record(&cairn_core::AuditEvent::GcRemoved(r.key.clone()));
            }
        }
        let kept = a.keys.len() - removed.len();
        Ok(GcReport {
            dry_run: opts.dry_run,
            dead_projects,
            removed,
            kept,
        })
    }

    /// Everything in the store, with how much each entry weighs and who uses it.
    pub fn list(&self, project_ttl: Duration) -> Result<Vec<EntryInfo>, EngineError> {
        let _shared = self.store.lock_shared()?;
        let policy = GcPolicy {
            project_ttl,
            entry_grace: Duration::ZERO,
        };
        let a = self.analyse(&policy)?;
        let unused: BTreeSet<&StoreKey> = a.removable.iter().collect();
        Ok(a.keys
            .iter()
            .map(|k| EntryInfo {
                key: k.clone(),
                bytes: self.entry_bytes(k),
                used_by: a.used_by.get(k).copied().unwrap_or(0),
                unused: unused.contains(k),
            })
            .collect())
    }

    fn analyse(&self, policy: &GcPolicy) -> Result<Analysis, EngineError> {
        let now = SystemTime::now();
        let projects = self.registry.projects()?;
        let keys = self.store.keys()?;

        // References per project: registry UNION receipt. A missing env yields an empty receipt.
        let mut refs: BTreeMap<ProjectId, BTreeSet<StoreKey>> = BTreeMap::new();
        for p in &projects {
            let mut set = self.registry.referenced_keys(&p.id)?;
            if let Ok(receipt) = self.receipts.load(&p.env) {
                set.extend(receipt.installed());
            }
            refs.insert(p.id.clone(), set);
        }

        let probe = DiskProbe {
            store: self.store.as_ref(),
            receipts: self.receipts.as_ref(),
            now,
        };
        let plan = plan_gc(
            &projects,
            &|id| refs.get(id).cloned().unwrap_or_default(),
            &keys,
            // An unreadable link count must not look like "unlinked".
            &|k| Some(self.store.external_links(k).ok().flatten().unwrap_or(u64::MAX)),
            &probe,
            policy,
            now,
        );

        let dead: BTreeSet<ProjectId> = plan.dead_projects.iter().cloned().collect();
        let mut used_by: BTreeMap<StoreKey, usize> = BTreeMap::new();
        for p in projects.iter().filter(|p| !dead.contains(&p.id)) {
            for k in refs.get(&p.id).into_iter().flatten() {
                *used_by.entry(k.clone()).or_insert(0) += 1;
            }
        }
        Ok(Analysis {
            projects,
            keys,
            dead,
            removable: plan.removable,
            used_by,
        })
    }

    fn entry_bytes(&self, key: &StoreKey) -> u64 {
        self.store.get(key).map(|a| tree_size(&a.root)).unwrap_or(0)
    }
}

/// The filesystem facts `plan_gc` needs.
struct DiskProbe<'a> {
    store: &'a dyn cairn_core::Store,
    receipts: &'a dyn Receipts,
    now: SystemTime,
}

impl FsProbe for DiskProbe<'_> {
    fn project_alive(&self, p: &ProjectRecord) -> bool {
        env_is_live(self.receipts, p)
    }

    /// Time since the entry was committed. Unknown means "brand new": never removable.
    fn entry_age(&self, key: &StoreKey) -> Duration {
        self.store
            .get(key)
            .and_then(|a| fs::metadata(a.root).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| self.now.duration_since(t).ok())
            .unwrap_or(Duration::ZERO)
    }
}

/// Does this registered project's environment still exist and still belong to it?
///
/// `plan_gc` calls a project *dead* only when this returns `false` **and** the project has not been
/// seen for longer than the TTL, so a wrong `false` is softened by the TTL, while a wrong `true`
/// keeps garbage forever. The rules, in order:
///
/// 1. No cairn receipt in the env -> **not live**. The env was deleted, or recreated by something
///    other than cairn, so nothing in it links into the store any more. (The manifest is deliberately
///    not consulted: someone who deleted `pyproject.toml` but kept `.venv` still has a working env.)
/// 2. A receipt that names a *different* project -> **not live**. The path was reused by another
///    project, so this record is stale.
/// 3. A receipt that cannot be read (corrupt, or written by a newer cairn) -> **live**. "I can't
///    tell" must never be the reason packages are reclaimed from under a working environment.
/// 4. A receipt with no id, or the same id -> **live**.
pub(crate) fn env_is_live(receipts: &dyn Receipts, p: &ProjectRecord) -> bool {
    if !receipts.path(&p.env).is_file() {
        return false;
    }
    match receipts.load(&p.env) {
        Ok(receipt) => receipt.project_id.as_ref().is_none_or(|id| *id == p.id),
        Err(_) => true,
    }
}

pub(crate) fn tree_size(path: &Path) -> u64 {
    let Ok(md) = fs::symlink_metadata(path) else { return 0 };
    if md.is_file() {
        return md.len();
    }
    if !md.is_dir() {
        return 0;
    }
    fs::read_dir(path)
        .map(|rd| rd.filter_map(Result::ok).map(|e| tree_size(&e.path())).sum())
        .unwrap_or(0)
}
