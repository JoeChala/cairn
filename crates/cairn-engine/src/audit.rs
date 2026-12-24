//! `cairn audit`: ask a vulnerability database about every package version the registered projects hold, once
//! per version rather than once per project, then say which projects are affected.
//!
//! Only name and version leave the machine (see `Advisories`). Packages are taken from projects, not from the
//! whole store, so an entry nothing uses cannot raise an alarm.

use std::collections::BTreeMap;

use cairn_core::{Advisories, AdvisoryError, EcosystemId, PackageName, ProjectRecord, StoreKey};

use crate::{Engine, EngineError};

/// A package version with known advisories, and the projects that hold it.
#[derive(Clone, Debug)]
pub struct AuditEntry {
    pub key: StoreKey,
    pub advisories: Vec<String>,
    /// Each project, and whether its environment still exists.
    pub projects: Vec<(ProjectRecord, bool)>,
}

#[derive(Clone, Debug, Default)]
pub struct AuditReport {
    /// Distinct (name, version) pairs sent to the database.
    pub checked: usize,
    pub projects: usize,
    /// Sorted by name, then version.
    pub vulnerable: Vec<AuditEntry>,
}

/// The default source: there is none, so `audit` says so instead of pretending everything is fine.
pub struct NoAdvisories;
impl Advisories for NoAdvisories {
    fn check(&self, _: &[StoreKey]) -> Result<Vec<(StoreKey, Vec<String>)>, AdvisoryError> {
        Err(AdvisoryError("no advisory source is configured".into()))
    }
}

impl Engine {
    pub fn audit(&self) -> Result<AuditReport, EngineError> {
        let _shared = self.store.lock_shared()?;
        let projects = self.registry.projects()?;
        // (eco, name, version) -> a key to send, and who holds it. Variants of one version count once.
        type Id = (EcosystemId, PackageName, String);
        let mut held: BTreeMap<Id, (StoreKey, Vec<(ProjectRecord, bool)>)> = BTreeMap::new();
        for p in &projects {
            let live = crate::gc::env_is_live(self.receipts.as_ref(), p);
            for key in self.held_by(p)? {
                let id = (key.eco.clone(), key.name.clone(), key.version.clone());
                let slot = held.entry(id).or_insert_with(|| (key, Vec::new()));
                if !slot.1.iter().any(|(q, _)| q.id == p.id) {
                    slot.1.push((p.clone(), live));
                }
            }
        }
        let keys: Vec<StoreKey> = held.values().map(|(k, _)| k.clone()).collect();
        let mut report = AuditReport {
            checked: keys.len(),
            projects: projects.len(),
            vulnerable: Vec::new(),
        };
        if keys.is_empty() {
            return Ok(report);
        }
        for (key, mut advisories) in self.advisories.check(&keys)? {
            advisories.sort();
            advisories.dedup();
            let id = (key.eco.clone(), key.name.clone(), key.version.clone());
            let mut users = held.get(&id).map(|(_, u)| u.clone()).unwrap_or_default();
            users.sort_by(|a, b| a.0.project_dir.cmp(&b.0.project_dir));
            report.vulnerable.push(AuditEntry {
                key,
                advisories,
                projects: users,
            });
        }
        report
            .vulnerable
            .sort_by(|a, b| (a.key.name.as_str(), &a.key.version).cmp(&(b.key.name.as_str(), &b.key.version)));
        Ok(report)
    }
}
