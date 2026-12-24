//! Resolving with conflict proposals.
//!
//! When the resolver reports a conflict, the ecosystem may suggest manifest edits
//! ([`Ecosystem::propose`]). A [`Decider`] picks one (a person at a prompt, or `--auto`); the engine
//! applies it through the normal editor, resolves again, and repeats up to [`MAX_ROUNDS`] times.
//!
//! Two guarantees matter more than the loop itself:
//!
//! * **Nothing changes without a decision.** The default decider aborts, so library users and
//!   scripts get the old behaviour (an error) unless they opt in.
//! * **All or nothing.** If the attempt ends in failure after edits were applied, the manifest and
//!   lock file are put back byte for byte. A declined or failed fix never leaves a half-edited project.
//!
//! Every decision is written to the [`AuditLog`].

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cairn_core::{
    Advisories, AuditEvent, AuditLog, Decider, Decision, Ecosystem, LockSet, ManifestChange, ManifestRef, ProjectOpts,
    ResolveError, ResolveHints,
};

use crate::{Engine, EngineError, Event, Reporter};

/// More rounds than this means the proposals are chasing each other; stop and tell the user.
pub const MAX_ROUNDS: usize = 5;

/// Never applies anything: a conflict is an error. The default.
pub struct AbortDecider;
impl Decider for AbortDecider {
    fn decide(&self, _: &cairn_core::Conflict, _: &[cairn_core::Proposal]) -> Decision {
        Decision::Abort
    }
}

/// Applies the first (best) proposal. For `--auto` and unattended use.
pub struct AutoDecider;
impl Decider for AutoDecider {
    fn decide(&self, _: &cairn_core::Conflict, _: &[cairn_core::Proposal]) -> Decision {
        Decision::Apply(0)
    }
}

/// Discards events. The default.
pub struct NoAudit;
impl AuditLog for NoAudit {
    fn record(&self, _: &AuditEvent) {}
}

/// Appends one tab-separated line per event: `unix-seconds  kind  detail`.
/// Failing to write the log never fails the operation it describes.
pub struct FileAuditLog {
    path: PathBuf,
}
impl FileAuditLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}
impl AuditLog for FileAuditLog {
    fn record(&self, e: &AuditEvent) {
        let (kind, detail) = describe(e);
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let line = format!("{secs}\t{kind}\t{}\n", detail.replace(['\n', '\t'], " "));
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn describe(e: &AuditEvent) -> (&'static str, String) {
    match e {
        AuditEvent::ProposalApplied(p) => ("proposal-applied", format!("{} ({})", change_spec(&p.change), p.reason)),
        AuditEvent::ProposalRejected(p) => (
            "proposal-rejected",
            format!("{} ({})", change_spec(&p.change), p.reason),
        ),
        AuditEvent::GcRemoved(k) => (
            "gc-removed",
            format!("{} {} [{}]", k.name.as_str(), k.version, k.variant.0),
        ),
    }
}

/// The specifier the editor is asked to write for a change.
pub fn change_spec(c: &ManifestChange) -> String {
    match c {
        ManifestChange::Constrain(r) | ManifestChange::Override(r) => format!("{}{}", r.name.as_str(), r.spec),
        ManifestChange::Relax(name) => name.as_str().to_string(),
    }
}

impl Engine {
    /// Replaces the decider (default: [`AbortDecider`]).
    pub fn with_decider(mut self, d: Box<dyn Decider>) -> Self {
        self.decider = d;
        self
    }

    /// Replaces the audit log (default: [`NoAudit`]).
    pub fn with_audit(mut self, a: Box<dyn AuditLog>) -> Self {
        self.audit = a;
        self
    }

    pub fn with_advisories(mut self, a: Box<dyn Advisories>) -> Self {
        self.advisories = a;
        self
    }

    /// Resolve, and on a conflict offer the ecosystem's proposals to the decider.
    pub(crate) fn resolve_with_proposals(
        &self,
        eco: &dyn Ecosystem,
        manifest: &ManifestRef,
        popts: &ProjectOpts,
        hints: &ResolveHints,
        rep: &dyn Reporter,
    ) -> Result<LockSet, EngineError> {
        let mut snapshot: Option<Snapshot> = None;
        let mut rounds = 0;
        loop {
            let reqs = eco.read_requirements(manifest)?;
            let conflict = match eco.resolver().resolve(&reqs, hints) {
                Ok(lock) => return Ok(lock),
                Err(ResolveError::Conflict(c)) if rounds < MAX_ROUNDS && !hints.locked => c,
                Err(e) => return Err(restore_then(snapshot, e.into())),
            };

            let proposals = eco.propose(&conflict, &reqs);
            if proposals.is_empty() {
                return Err(restore_then(snapshot, ResolveError::Conflict(conflict).into()));
            }
            match self.decider.decide(&conflict, &proposals) {
                Decision::Apply(i) if i < proposals.len() => {
                    snapshot.get_or_insert_with(|| Snapshot::take(manifest, eco.lock_name()));
                    let chosen = &proposals[i];
                    rep.event(Event::ApplyingProposal(&chosen.reason));
                    if let Err(e) = eco.editor().add(manifest, &[change_spec(&chosen.change)], popts) {
                        return Err(restore_then(snapshot, e.into()));
                    }
                    for (j, p) in proposals.iter().enumerate() {
                        self.audit.record(&if j == i {
                            AuditEvent::ProposalApplied(p.clone())
                        } else {
                            AuditEvent::ProposalRejected(p.clone())
                        });
                    }
                    rounds += 1;
                }
                _ => {
                    for p in &proposals {
                        self.audit.record(&AuditEvent::ProposalRejected(p.clone()));
                    }
                    return Err(restore_then(snapshot, ResolveError::Conflict(conflict).into()));
                }
            }
        }
    }
}

/// The files a proposal may change, captured before the first edit.
struct Snapshot {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Snapshot {
    fn take(manifest: &ManifestRef, lock_name: Option<&str>) -> Self {
        // The lock file, when the ecosystem has one, sits beside the manifest.
        let lock = lock_name.map(|n| manifest.path.with_file_name(n));
        let files = std::iter::once(manifest.path.clone())
            .chain(lock)
            .map(|p| {
                let bytes = fs::read(&p).ok();
                (p, bytes)
            })
            .collect();
        Self { files }
    }

    fn restore(&self) {
        for (path, bytes) in &self.files {
            let _ = match bytes {
                Some(b) => fs::write(path, b),
                None => remove_if_exists(path),
            };
        }
    }
}

fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn restore_then(snapshot: Option<Snapshot>, err: EngineError) -> EngineError {
    if let Some(s) = snapshot {
        s.restore();
    }
    err
}
