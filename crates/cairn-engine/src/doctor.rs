//! `cairn doctor`: compare what the registry believes with what is actually on disk.
//!
//! The registry is a *derived index*; each environment's receipt is the ground truth about what is
//! linked into it. Doctor reads both, reports every disagreement, and with `fix` repairs only what
//! is safe to repair without resolving or downloading anything:
//!
//! | finding            | meaning                                                  | `--fix`                  |
//! |--------------------|----------------------------------------------------------|--------------------------|
//! | `RegistryDrift`    | registry's package list differs from the venv's receipt  | rewrite the registry row |
//! | `EnvGone`          | the environment no longer exists                         | nothing (`gc` forgets it)|
//! | `ReceiptUnreadable`| receipt is corrupt or from a newer cairn                 | nothing (needs a human)  |
//! | `Dangling`         | a recorded link points at a file that is missing         | re-link (runs `init`)    |
//! | `MissingFromStore` | a venv uses a package that is not in the store           | re-fetch (runs `init`)   |
//! | `StaleRecord`      | the env's receipt belongs to a different project         | nothing (`gc` forgets it)|

use std::collections::BTreeSet;

use cairn_core::{ProjectRecord, StoreKey};
use cairn_link::receipt::Receipt;

use crate::{Engine, EngineError, Options, Silent};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindingKind {
    RegistryDrift { registry: usize, receipt: usize },
    EnvGone,
    StaleRecord,
    ReceiptUnreadable(String),
    Dangling(usize),
    MissingFromStore(Vec<StoreKey>),
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub project: ProjectRecord,
    pub kind: FindingKind,
    /// Repaired by this run (always `false` without `fix`).
    pub fixed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DoctorReport {
    pub projects_checked: usize,
    pub findings: Vec<Finding>,
}

impl DoctorReport {
    pub fn is_healthy(&self) -> bool {
        self.findings.is_empty()
    }
    pub fn unresolved(&self) -> usize {
        self.findings.iter().filter(|f| !f.fixed).count()
    }
}

impl Engine {
    /// Reports problems; with `fix`, also repairs what it can (see the table above).
    pub fn doctor(&self, fix: bool) -> Result<DoctorReport, EngineError> {
        let mut report = self.inspect(fix)?; // the exclusive store lock is released here
        if fix {
            // `init` re-links broken links and re-fetches missing entries, and needs the lock we just freed.
            let mut healed = BTreeSet::new();
            let broken =
                |f: &&mut Finding| matches!(f.kind, FindingKind::Dangling(_) | FindingKind::MissingFromStore(_));
            for f in report.findings.iter_mut().filter(broken) {
                let ok = healed.contains(&f.project.id)
                    || self.init(&f.project.project_dir, &Options::default(), &Silent).is_ok();
                if ok {
                    healed.insert(f.project.id.clone());
                }
                f.fixed = ok;
            }
        }
        Ok(report)
    }

    fn inspect(&self, fix: bool) -> Result<DoctorReport, EngineError> {
        // Exclusive: no install may change a receipt or registry row while we compare them.
        let _excl = self.store.lock_exclusive()?;
        let in_store: BTreeSet<StoreKey> = self.store.keys()?.into_iter().collect();
        let projects = self.registry.projects()?;
        let mut report = DoctorReport {
            projects_checked: projects.len(),
            findings: Vec::new(),
        };

        for p in projects {
            let mut found = |kind: FindingKind, fixed: bool| {
                report.findings.push(Finding {
                    project: p.clone(),
                    kind,
                    fixed,
                })
            };

            if !Receipt::path(&p.env).is_file() {
                found(FindingKind::EnvGone, false);
                continue;
            }
            let receipt = match Receipt::load(&p.env) {
                Ok(r) => r,
                Err(e) => {
                    found(FindingKind::ReceiptUnreadable(e.0), false);
                    continue;
                }
            };
            if receipt.project_id.as_ref().is_some_and(|id| *id != p.id) {
                found(FindingKind::StaleRecord, false);
                continue;
            }

            let on_disk = receipt.installed();
            let registered = self.registry.referenced_keys(&p.id)?;
            if on_disk != registered {
                let mut fixed = false;
                if fix {
                    self.registry.set_env_contents(&p.id, &on_disk)?;
                    fixed = true;
                }
                found(
                    FindingKind::RegistryDrift {
                        registry: registered.len(),
                        receipt: on_disk.len(),
                    },
                    fixed,
                );
            }
            let dangling = receipt.dangling(&p.env).len();
            if dangling > 0 {
                found(FindingKind::Dangling(dangling), false);
            }
            let missing: Vec<StoreKey> = on_disk.difference(&in_store).cloned().collect();
            if !missing.is_empty() {
                found(FindingKind::MissingFromStore(missing), false);
            }
        }
        Ok(report)
    }
}
