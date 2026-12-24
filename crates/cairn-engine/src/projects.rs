//! `cairn projects` and `cairn who`: questions about every project on the machine at once.
//!
//! Both read the registry plus each project's receipt, the same union `gc` uses, so they agree with `gc` about
//! what a project holds. They take the shared lock: installs may run alongside, `gc` may not.

use std::collections::BTreeSet;

use cairn_core::{ProjectRecord, StoreKey};

use crate::gc::env_is_live;
use crate::{Engine, EngineError};

#[derive(Clone, Debug)]
pub struct ProjectInfo {
    pub record: ProjectRecord,
    pub packages: usize,
    /// The environment still exists and still belongs to this project (see `gc`).
    pub live: bool,
}

/// One project that holds a package.
#[derive(Clone, Debug)]
pub struct PackageUse {
    pub project: ProjectRecord,
    pub key: StoreKey,
    pub live: bool,
}

impl Engine {
    /// Every registered project, sorted by directory.
    pub fn projects(&self) -> Result<Vec<ProjectInfo>, EngineError> {
        let _shared = self.store.lock_shared()?;
        let mut out = Vec::new();
        for record in self.registry.projects()? {
            let packages = self.held_by(&record)?.len();
            let live = env_is_live(self.receipts.as_ref(), &record);
            out.push(ProjectInfo { record, packages, live });
        }
        out.sort_by(|a, b| a.record.project_dir.cmp(&b.record.project_dir));
        Ok(out)
    }

    /// Which projects hold `name` (any spelling the ecosystem accepts), optionally only at `version`.
    pub fn who(&self, name: &str, version: Option<&str>) -> Result<Vec<PackageUse>, EngineError> {
        let _shared = self.store.lock_shared()?;
        let mut out = Vec::new();
        for project in self.registry.projects()? {
            let Some(eco) = self.ecosystems.iter().find(|e| e.id() == project.eco) else {
                continue;
            };
            let wanted = eco.normalize_name(name);
            let live = env_is_live(self.receipts.as_ref(), &project);
            for key in self.held_by(&project)? {
                if key.name == wanted && version.is_none_or(|v| v == key.version) {
                    out.push(PackageUse {
                        project: project.clone(),
                        key,
                        live,
                    });
                }
            }
        }
        out.sort_by(|a, b| (&a.key.version, &a.project.project_dir).cmp(&(&b.key.version, &b.project.project_dir)));
        Ok(out)
    }

    /// Registry union receipt, as in `gc`: a missing or unreadable receipt adds nothing.
    pub(crate) fn held_by(&self, p: &ProjectRecord) -> Result<BTreeSet<StoreKey>, EngineError> {
        let mut set = self.registry.referenced_keys(&p.id)?;
        if let Ok(receipt) = self.receipts.load(&p.env) {
            set.extend(receipt.installed());
        }
        Ok(set)
    }
}
