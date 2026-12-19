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

use cairn_core::EnvRoot;
use cairn_link::receipt::Receipt;

use crate::{Engine, EngineError, Event, Options, Reporter, ENV_DIR};

/// Where the previous environment is kept.
pub const BACKUP_DIR: &str = ".venv.pre-cairn";

/// Directories never searched. Hidden directories and anything that is itself a venv are skipped too.
/// Lock files of other tools. cairn resolves afresh from pyproject.toml, so it would change these pins.
const OTHER_LOCKS: [&str; 3] = ["poetry.lock", "pdm.lock", "Pipfile.lock"];

const SKIP_DIRS: [&str; 6] = [
    "node_modules",
    "target",
    "__pycache__",
    "site-packages",
    "dist",
    "build",
];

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
        let mut dirs = Vec::new();
        discover(&root, 0, a.max_depth, &mut dirs);
        dirs.sort();

        Ok(dirs
            .into_iter()
            .map(|dir| {
                rep.event(Event::Adopting(&dir));
                let outcome = self.adopt_one(&dir, a, opts, rep);
                AdoptEntry { dir, outcome }
            })
            .collect())
    }

    fn adopt_one(&self, dir: &Path, a: &AdoptOptions, opts: &Options, rep: &dyn Reporter) -> AdoptOutcome {
        let eco = match self.ecosystem_for(dir, opts.lang.as_deref()) {
            Ok(e) => e,
            Err(e) => return AdoptOutcome::Skipped(e.to_string()),
        };
        let env = dir.join(ENV_DIR);
        let backup = dir.join(BACKUP_DIR);
        let requirements = dir.join("requirements.txt");

        let from_requirements = match eco.detect(dir) {
            Some(m) => {
                if let Err(e) = eco.read_requirements(&m) {
                    return AdoptOutcome::Skipped(format!("cannot use the manifest: {}", e.0));
                }
                false
            }
            None if !requirements.is_file() => return AdoptOutcome::Skipped("no manifest".into()),
            None if !a.import_requirements => {
                return AdoptOutcome::Skipped(
                    "only a requirements.txt; use --import-requirements (creates a pyproject.toml) or run `cairn import` there"
                        .into(),
                )
            }
            None => true,
        };

        if Receipt::path(&EnvRoot(env.clone())).is_file() {
            return AdoptOutcome::AlreadyAdopted;
        }
        if let Some(lock) = OTHER_LOCKS.iter().find(|l| dir.join(l).is_file()) {
            // `init` refuses a venv it did not make, so the way in has to move that aside first.
            let way_in = if env.exists() {
                "move .venv aside (`mv .venv .venv.pre-cairn`) and run `cairn init` there"
            } else {
                "run `cairn init` there"
            };
            return AdoptOutcome::Skipped(format!(
                "has a {lock}; cairn would pick versions afresh and may change them. If that is what you want, {way_in}"
            ));
        }
        let replaces_venv = env.exists();
        if replaces_venv {
            if !env.join("pyvenv.cfg").is_file() {
                return AdoptOutcome::Skipped(format!("{ENV_DIR} exists but is not a virtualenv"));
            }
            if backup.exists() {
                return AdoptOutcome::Skipped(format!("{BACKUP_DIR} already exists; remove or rename it first"));
            }
        }

        // Read before moving anything: this is the interpreter the project has been using.
        let python = opts
            .python
            .clone()
            .or_else(|| replaces_venv.then(|| old_interpreter(&env)).flatten());

        if a.dry_run {
            return AdoptOutcome::WouldAdopt {
                replaces_venv,
                from_requirements,
                python,
            };
        }

        // What this attempt may create, so a failure can remove exactly that.
        let new_files: Vec<PathBuf> = ["pyproject.toml", "uv.lock"]
            .into_iter()
            .map(|f| dir.join(f))
            .filter(|p| !p.exists())
            .collect();

        if replaces_venv {
            if let Err(e) = fs::rename(&env, &backup) {
                return AdoptOutcome::Failed {
                    error: format!("could not move {ENV_DIR} aside: {e}"),
                    restored: true, // nothing was changed
                };
            }
        }

        if replaces_venv {
            // `.venv.pre-cairn` is not matched by the usual `.venv/` ignore rule; keep `git add -A` away from it.
            let _ = fs::write(backup.join(".gitignore"), "*\n");
        }

        let tuned = Options {
            python: python.clone(),
            ..opts.clone()
        };
        let result = if from_requirements {
            self.import(dir, &requirements, &tuned, rep)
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
fn discover(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if dir.join("pyvenv.cfg").is_file() {
        return; // this folder is a virtualenv
    }
    if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
        out.push(dir.to_path_buf());
    }
    if depth >= max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_real_dir = entry.file_type().is_ok_and(|t| t.is_dir()); // symlinks are not followed
        if is_real_dir && !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_str()) {
            discover(&entry.path(), depth + 1, max_depth, out);
        }
    }
}

/// The interpreter an existing virtualenv runs on: the real file behind `bin/python`, else the
/// `major.minor` from `pyvenv.cfg`.
fn old_interpreter(env: &Path) -> Option<String> {
    if let Ok(p) = fs::canonicalize(env.join("bin/python")) {
        return Some(p.to_string_lossy().into_owned());
    }
    let cfg = fs::read_to_string(env.join("pyvenv.cfg")).ok()?;
    let version = cfg.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        matches!(k.trim(), "version_info" | "version").then(|| v.trim().to_string())
    })?;
    let mut parts = version.split('.');
    Some(format!("{}.{}", parts.next()?, parts.next()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cairn-adopt-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_interpreter_is_the_real_file_behind_bin_python() {
        let d = tmp("interp-real");
        fs::create_dir_all(d.join("bin")).unwrap();
        fs::write(d.join("real-python"), "").unwrap();
        std::os::unix::fs::symlink(d.join("real-python"), d.join("bin/python")).unwrap();
        let got = old_interpreter(&d).unwrap();
        assert!(got.ends_with("real-python"), "{got}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_usable_binary_the_version_comes_from_pyvenv_cfg() {
        let d = tmp("interp-cfg");
        fs::write(d.join("pyvenv.cfg"), "home = /usr/bin\nversion_info = 3.11.4.final.0\n").unwrap();
        assert_eq!(old_interpreter(&d).as_deref(), Some("3.11"));
        fs::write(d.join("pyvenv.cfg"), "home = /usr/bin\nversion = 3.12.3\n").unwrap();
        assert_eq!(old_interpreter(&d).as_deref(), Some("3.12"));
        fs::write(d.join("pyvenv.cfg"), "nothing useful\n").unwrap();
        assert_eq!(old_interpreter(&d), None);
        let _ = fs::remove_dir_all(&d);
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
        discover(&r, 0, 3, &mut found);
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
        discover(&r, 0, 4, &mut deeper);
        assert_eq!(
            deeper.len(),
            3,
            "one more level reaches it; venvs, hidden and vendored folders stay out"
        );

        let mut shallow = Vec::new();
        discover(&r, 0, 1, &mut shallow);
        assert_eq!(shallow.len(), 1, "only `a` is within one level");
        let _ = fs::remove_dir_all(&r);
    }
}
