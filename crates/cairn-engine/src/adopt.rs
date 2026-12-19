//! `cairn adopt`: move the projects you already have onto cairn.
//!
//! Finds projects under a folder and, for each one, replaces the old virtualenv with a cairn one:
//!
//! ```text
//! .venv  ──rename──►  .venv.pre-cairn      (the safety net)
//!                     cairn init           (new .venv linking into the shared store)
//!   failure?  remove the new .venv, rename the backup back, remove files this attempt created
//! ```
//!
//! Safety properties:
//! * `--dry-run` changes nothing.
//! * A project is **never left without a working environment**: on any failure the old one is put back.
//! * The old environment is kept unless `delete_old` is set.
//! * The interpreter is read from the old environment, so a project keeps the Python it had instead of
//!   triggering a download of whatever `uv` prefers today.
//! * Re-running is harmless: adopted projects are recognised by their receipt and skipped.
//! * Folders cairn cannot handle (e.g. Poetry projects) are skipped with the reason, never half-processed.

use std::fs;
use std::path::{Path, PathBuf};

use cairn_core::{Ecosystem, EnvRoot};
use cairn_link::receipt::Receipt;

use crate::{Engine, EngineError, Event, Options, Reporter};

/// Where the previous environment is kept: the environment folder's name plus `.pre-cairn`.
fn backup_name(eco: &dyn Ecosystem) -> String {
    format!("{}.pre-cairn", eco.env_dir())
}

#[derive(Clone, Debug)]
pub struct AdoptOptions {
    pub dry_run: bool,
    /// How many folders below the root to search (0 = the root only).
    pub max_depth: usize,
    /// Also adopt folders that have only a `requirements.txt` (this creates a `pyproject.toml` there).
    pub import_requirements: bool,
    /// Delete the previous environment after a successful adoption instead of keeping it.
    pub delete_old: bool,
}

impl Default for AdoptOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            max_depth: 3,
            import_requirements: false,
            delete_old: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// Done. `backup` is the kept previous environment, if there was one and it was kept.
    Adopted {
        total: usize,
        fetched: usize,
        backup: Option<PathBuf>,
        python: Option<String>,
    },
    /// Dry run: this is what would happen.
    WouldAdopt {
        replaces_venv: bool,
        from_requirements: bool,
        python: Option<String>,
    },
    AlreadyAdopted,
    Skipped(String),
    /// The attempt failed; `restored` says whether the previous state is back in place.
    Failed {
        error: String,
        restored: bool,
    },
}

#[derive(Clone, Debug)]
pub struct AdoptEntry {
    pub dir: PathBuf,
    pub outcome: AdoptOutcome,
}

impl Engine {
    /// Adopts every project found under `root`, one at a time. A failure in one project does not stop the rest.
    pub fn adopt(
        &self,
        root: &Path,
        a: &AdoptOptions,
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Vec<AdoptEntry>, EngineError> {
        if !root.is_dir() {
            return Err(EngineError::Io(format!("{} is not a directory", root.display())));
        }
        let root = crate::abs(root)?;
        let eco = self.ecosystem_for(&root, opts.lang.as_deref())?; // one ecosystem per run
        let mut dirs = Vec::new();
        discover(eco, &root, 0, a.max_depth, &mut dirs);
        dirs.sort();

        Ok(dirs
            .into_iter()
            .map(|dir| {
                rep.event(Event::Adopting(&dir));
                let outcome = self.adopt_one(eco, &dir, a, opts, rep);
                AdoptEntry { dir, outcome }
            })
            .collect())
    }

    fn adopt_one(
        &self,
        eco: &dyn Ecosystem,
        dir: &Path,
        a: &AdoptOptions,
        opts: &Options,
        rep: &dyn Reporter,
    ) -> AdoptOutcome {
        let env_name = eco.env_dir();
        let env = dir.join(env_name);
        let backup_name = backup_name(eco);
        let backup = dir.join(&backup_name);

        // Either a manifest we can read, or (opt-in) a file we can build one from.
        let import_from = match eco.detect(dir) {
            Some(m) => {
                if let Err(e) = eco.read_requirements(&m) {
                    return AdoptOutcome::Skipped(format!("cannot use the manifest: {}", e.0));
                }
                None
            }
            None => match eco.import_source(dir) {
                None => return AdoptOutcome::Skipped("no manifest".into()),
                Some(src) if !a.import_requirements => {
                    let name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    return AdoptOutcome::Skipped(format!(
                        "only a {name}; use --import-requirements (creates a {}) or run `cairn import` there",
                        eco.manifest_name()
                    ));
                }
                Some(src) => Some(src),
            },
        };
        let from_requirements = import_from.is_some();

        if Receipt::path(&EnvRoot(env.clone())).is_file() {
            return AdoptOutcome::AlreadyAdopted;
        }
        if let Some(lock) = eco.foreign_locks().iter().find(|l| dir.join(l).is_file()) {
            // `init` refuses an environment it did not make, so the way in has to move that aside first.
            let way_in = if env.exists() {
                format!("move {env_name} aside (`mv {env_name} {backup_name}`) and run `cairn init` there")
            } else {
                "run `cairn init` there".to_string()
            };
            return AdoptOutcome::Skipped(format!(
                "has a {lock}; cairn would pick versions afresh and may change them. If that is what you want, {way_in}"
            ));
        }
        let replaces_venv = env.exists();
        if replaces_venv {
            if !eco.is_environment(&env) {
                return AdoptOutcome::Skipped(format!("{env_name} exists but is not a working environment"));
            }
            if backup.exists() {
                return AdoptOutcome::Skipped(format!("{backup_name} already exists; remove or rename it first"));
            }
        }

        // Read before moving anything: this is the interpreter the project has been using.
        let python = opts
            .python
            .clone()
            .or_else(|| replaces_venv.then(|| eco.environment_interpreter(&env)).flatten());

        if a.dry_run {
            return AdoptOutcome::WouldAdopt {
                replaces_venv,
                from_requirements,
                python,
            };
        }

        // What this attempt may create, so a failure can remove exactly that.
        let new_files: Vec<PathBuf> = std::iter::once(eco.manifest_name())
            .chain(eco.lock_name())
            .map(|f| dir.join(f))
            .filter(|p| !p.exists())
            .collect();

        if replaces_venv {
            if let Err(e) = fs::rename(&env, &backup) {
                return AdoptOutcome::Failed {
                    error: format!("could not move {env_name} aside: {e}"),
                    restored: true, // nothing was changed
                };
            }
        }

        if replaces_venv {
            // The backup's name is not matched by the usual `.venv/` ignore rule; keep `git add -A` away from it.
            let _ = fs::write(backup.join(".gitignore"), "*\n");
        }

        let tuned = Options {
            python: python.clone(),
            ..opts.clone()
        };
        let result = if let Some(source) = &import_from {
            self.import(dir, source, &tuned, rep)
        } else {
            self.init(dir, &tuned, rep)
        };

        match result {
            Ok(report) => {
                let kept = replaces_venv && !a.delete_old;
                if replaces_venv && a.delete_old {
                    let _ = cairn_store::force_remove_all(&backup);
                }
                AdoptOutcome::Adopted {
                    total: report.total,
                    fetched: report.fetched,
                    backup: kept.then_some(backup),
                    python,
                }
            }
            Err(e) => {
                // Anything at .venv now was created by this attempt: the old one is in the backup.
                let _ = fs::remove_dir_all(&env);
                for f in &new_files {
                    let _ = fs::remove_file(f);
                }
                let restored = !replaces_venv || fs::rename(&backup, &env).is_ok();
                AdoptOutcome::Failed {
                    error: e.to_string(),
                    restored,
                }
            }
        }
    }
}

/// Folders that look like projects, searched up to `max_depth` levels down.
fn discover(eco: &dyn Ecosystem, dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if eco.is_environment(dir) {
        return; // this folder is an environment, not a project
    }
    if eco.detect(dir).is_some() || eco.import_source(dir).is_some() {
        out.push(dir.to_path_buf());
    }
    if depth >= max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_real_dir = entry.file_type().is_ok_and(|t| t.is_dir()); // symlinks are not followed
        if is_real_dir && !name.starts_with('.') && !eco.skip_dirs().contains(&name.as_str()) {
            discover(eco, &entry.path(), depth + 1, max_depth, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_python::PythonEcosystem;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cairn-adopt-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn discovery_skips_venvs_hidden_and_vendored_folders_and_respects_depth() {
        let r = tmp("discover");
        for p in [
            "a",
            "b/c",
            "b/c/d/e",
            "node_modules/x",
            ".hidden/y",
            "venv-like",
            "target/z",
        ] {
            fs::create_dir_all(r.join(p)).unwrap();
        }
        for p in ["a", "b/c", "b/c/d/e", "node_modules/x", ".hidden/y", "target/z"] {
            fs::write(r.join(p).join("pyproject.toml"), "").unwrap();
        }
        fs::write(r.join("venv-like/pyvenv.cfg"), "").unwrap();
        fs::write(r.join("venv-like/pyproject.toml"), "").unwrap();

        let mut found = Vec::new();
        discover(&PythonEcosystem::default(), &r, 0, 3, &mut found);
        let rel: Vec<_> = {
            let mut v: Vec<_> = found
                .iter()
                .map(|p| p.strip_prefix(&r).unwrap().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            rel,
            ["a", "b/c"],
            "b/c/d/e is four levels down, beyond the limit of three"
        );

        let mut deeper = Vec::new();
        discover(&PythonEcosystem::default(), &r, 0, 4, &mut deeper);
        assert_eq!(
            deeper.len(),
            3,
            "one more level reaches it; venvs, hidden and vendored folders stay out"
        );

        let mut shallow = Vec::new();
        discover(&PythonEcosystem::default(), &r, 0, 1, &mut shallow);
        assert_eq!(shallow.len(), 1, "only `a` is within one level");
        let _ = fs::remove_dir_all(&r);
    }
}
