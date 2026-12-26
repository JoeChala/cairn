//! `cairn mv`: move a project folder and rebuild its environment at the new place.
//!
//! A venv cannot be carried to another path: its scripts name the interpreter by absolute path. Because every
//! package comes from the store, rebuilding it costs links and no downloads, so the move is "rename the folder,
//! drop the old venv, sync". The project's old registry record is forgotten; the sync registers the new place.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use cairn_core::EnvRoot;

use crate::{abs, lock_project, refuse_foreign_env, Engine, EngineError, Options, Report, Reporter};

impl Engine {
    pub fn mv(&self, from: &Path, to: &Path, opts: &Options, rep: &dyn Reporter) -> Result<Report, EngineError> {
        let (from, to) = (abs(from)?, abs(to)?);
        if !from.is_dir() {
            return Err(EngineError::Io(format!("{} is not a folder", from.display())));
        }
        if to.exists() {
            return Err(EngineError::Io(format!("{} already exists", to.display())));
        }
        let eco = self.ecosystem_for(&from, opts.lang.as_deref())?;
        let env = EnvRoot(from.join(eco.env_dir()));
        // Packages someone installed by hand would be lost when the venv is rebuilt: refuse before moving anything.
        refuse_foreign_env(self.receipts.as_ref(), eco, &env)?;
        let old_id = self.receipts.load(&env).ok().and_then(|r| r.project_id);

        let busy = eco.is_environment(&env.0).then(|| lock_project(&env)).transpose()?;
        fs::rename(&from, &to).map_err(|e| {
            if e.kind() == ErrorKind::CrossesDevices {
                EngineError::Io(format!(
                    "{} and {} are on different disks; move the folder yourself, delete its {}, then run `cairn init` there",
                    from.display(),
                    to.display(),
                    eco.env_dir()
                ))
            } else {
                EngineError::Io(format!("move {} to {}: {e}", from.display(), to.display()))
            }
        })?;
        drop(busy);

        let new_env = to.join(eco.env_dir());
        if eco.is_environment(&new_env) {
            fs::remove_dir_all(&new_env).map_err(|e| EngineError::Io(format!("remove {}: {e}", new_env.display())))?;
        }
        if let Some(id) = old_id {
            self.registry.forget(&id)?;
        }
        self.init(&to, opts, rep)
    }
}
