//! `cairn import`: turn a requirements file into a project.
//!
//! The ecosystem parses the file into requirement specifiers (see `Ecosystem::parse_import`); they are
//! handed to [`Engine::serve`], so manifest creation, rollback on failure, resolving and linking stay in
//! exactly one place.

use std::path::Path;

use crate::{Engine, EngineError, Options, Report, Reporter};

impl Engine {
    /// `cairn import <file>`: create the project (if needed) from a requirements file and sync it.
    pub fn import(
        &self,
        dir: &Path,
        requirements: &Path,
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let eco = self.ecosystem_for(dir, opts.lang.as_deref())?;
        let specs = eco
            .parse_import(requirements)
            .map_err(|e| EngineError::Requirements(e.0))?;
        if specs.is_empty() {
            return Err(EngineError::Requirements(format!(
                "{} contains no requirements",
                requirements.display()
            )));
        }
        self.serve(dir, &specs, opts, rep)
    }
}
