//! `cairn verify`: re-hash store entries against the hashes recorded when they were committed.
//!
//! Read-only apart from `--baseline`, which records the current contents of entries that have no hashes
//! yet (committed before hashes existed). It holds the shared lock, so installs may run alongside but
//! `gc` may not delete an entry while it is being read.

use cairn_core::{Integrity, StoreKey};

use crate::{Engine, EngineError};

#[derive(Clone, Debug, Default)]
pub struct VerifyReport {
    pub checked: usize,
    pub unverified: Vec<StoreKey>,
    pub damaged: Vec<DamagedEntry>,
    /// Entries given a baseline by this run (always empty without `--baseline`).
    pub baselined: usize,
}

#[derive(Clone, Debug)]
pub struct DamagedEntry {
    pub key: StoreKey,
    pub changed: Vec<String>,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
}

impl Engine {
    pub fn verify(&self, baseline: bool) -> Result<VerifyReport, EngineError> {
        let lock = self.store.lock_shared()?;
        let mut report = VerifyReport::default();
        for key in self.store.keys()? {
            report.checked += 1;
            match self.store.verify(&key, &lock)? {
                Integrity::Intact => {}
                Integrity::Unverified if baseline => {
                    self.store.record_baseline(&key, &lock)?;
                    report.baselined += 1;
                }
                Integrity::Unverified => report.unverified.push(key),
                Integrity::Damaged {
                    changed,
                    missing,
                    extra,
                } => report.damaged.push(DamagedEntry {
                    key,
                    changed,
                    missing,
                    extra,
                }),
            }
        }
        Ok(report)
    }
}
