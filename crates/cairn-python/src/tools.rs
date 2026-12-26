//! The uv-backed implementations of `Resolver`, `Fetcher` and `ManifestEditor`.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use cairn_core::{
    Accepts, EcoError, EnvRoot, FetchError, Fetcher, LockSet, LockedPackage, ManifestEditor, ManifestRef, ProjectOpts,
    Requirements, ResolveError, ResolveHints, Resolver,
};

use crate::ecosystem_id;
use crate::interpreter::{env_python, Interpreter};
use crate::pylock::parse_pylock;
use crate::uv::Uv;

fn os(s: &str) -> OsString {
    OsString::from(s)
}

fn project_dir(m: &ManifestRef) -> Result<PathBuf, String> {
    let abs = std::path::absolute(&m.path).map_err(|e| format!("resolve {}: {e}", m.path.display()))?;
    abs.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("manifest has no parent directory: {}", abs.display()))
}

// ───────────── Resolver ─────────────

/// `uv lock` (reproducible resolution, writes uv.lock) -> `uv export` (the pinned list) ->
/// `uv pip compile --format pylock.toml` (the artifacts compatible with *this* interpreter).
#[derive(Clone, Debug, Default)]
pub struct UvResolver {
    pub(crate) uv: Uv,
}

impl UvResolver {
    /// A dry run of `uv lock` with the package pinned to `key`'s version: nothing is written. Exit 0 is yes,
    /// "No solution found" is no, anything else (network, a broken project) is not an answer.
    /// The lock is universal, so a version that does not fit every Python the project declares is a no.
    pub(crate) fn accepts(&self, dir: &Path, env: &Path, key: &cairn_core::StoreKey, offline: bool) -> Accepts {
        let interp = match Interpreter::probe(&env_python(&EnvRoot(env.to_path_buf()))) {
            Ok(i) => i,
            Err(e) => return Accepts::Unknown(e),
        };
        let mut args = vec![
            os("lock"),
            os("--dry-run"),
            os("--python"),
            interp.path.into_os_string(),
            os("--upgrade-package"),
            OsString::from(format!("{}=={}", key.name.as_str(), key.version)),
        ];
        if offline {
            args.push(os("--offline"));
        }
        args.extend(self.uv.cooldown_args());
        match self.uv.run(args, dir) {
            Ok(_) => Accepts::Yes,
            Err(crate::uv::UvFailure::Failed { stderr, .. }) if stderr.to_lowercase().contains("no solution found") => {
                Accepts::No
            }
            Err(e) => Accepts::Unknown(e.message().lines().last().unwrap_or_default().trim().to_string()),
        }
    }
}

impl Resolver for UvResolver {
    fn resolve(&self, req: &Requirements, hints: &ResolveHints) -> Result<LockSet, ResolveError> {
        let env = hints
            .env
            .as_ref()
            .ok_or_else(|| ResolveError::Tool("the Python resolver needs a target environment".into()))?;
        let interp = Interpreter::probe(&env_python(env)).map_err(ResolveError::Tool)?;
        let dir = project_dir(&req.manifest).map_err(ResolveError::Tool)?;
        let offline = hints.offline;

        // 1. Resolve and write uv.lock (a no-op when the lock is already fresh), or with `locked`, check it.
        // Locked (CI) mode only checks: a missing or stale uv.lock is an error, never rewritten.
        let mut lock_args = vec![os("lock"), os("--python"), interp.path.clone().into_os_string()];
        if hints.locked {
            lock_args.push(os("--check"));
        }
        if offline {
            lock_args.push(os("--offline"));
        }
        lock_args.extend(self.uv.cooldown_args());
        self.uv.run(lock_args, &dir).map_err(|e| e.into_resolve_error())?;

        let tmp = tempfile::tempdir().map_err(|e| ResolveError::Tool(format!("create temp dir: {e}")))?;
        let pinned = tmp.path().join("pinned.txt");

        // 2. Export the exact pins. `--frozen` means "trust uv.lock as it is".
        let export_args = vec![
            os("export"),
            os("--frozen"),
            os("--no-emit-project"),
            os("--no-hashes"),
            os("--no-annotate"),
            os("--no-header"),
            os("--format"),
            os("requirements-txt"),
            os("-o"),
            pinned.clone().into_os_string(),
        ];
        self.uv.run(export_args, &dir).map_err(|e| e.into_resolve_error())?;

        // 3. Which artifacts fit this interpreter and platform (also evaluates markers).
        let mut compile_args = vec![
            os("pip"),
            os("compile"),
            pinned.into_os_string(),
            os("--no-deps"),
            os("--python"),
            interp.path.clone().into_os_string(),
            os("--format"),
            os("pylock.toml"),
            os("-o"),
            os("pylock.toml"),
        ];
        if offline {
            compile_args.push(os("--offline"));
        }
        self.uv
            .run(compile_args, tmp.path())
            .map_err(|e| e.into_resolve_error())?;

        let text = fs::read_to_string(tmp.path().join("pylock.toml"))
            .map_err(|e| ResolveError::Tool(format!("read pylock.toml: {e}")))?;
        parse_pylock(&text, &interp.tag)
    }
}

// ───────────── Fetcher ─────────────

/// `uv pip install --no-deps --require-hashes --link-mode copy --target <staging>`.
///
/// * `--require-hashes` makes uv refuse anything that is not one of the locked digests.
/// * `--compile-bytecode` stores `.pyc` files next to the sources (uv skips files that do not compile).
/// * `--no-cache` stops uv keeping a second, extracted copy of every wheel in its cache (a store miss always
///   downloads, even when uv had the wheel cached).
/// * `--link-mode copy` makes the store own its bytes. With uv's default (hardlink), staged
///   files would share inodes with uv's cache, and making them read-only would change uv's files.
#[derive(Clone, Debug, Default)]
pub struct UvFetcher {
    pub(crate) uv: Uv,
}

impl Fetcher for UvFetcher {
    fn fetch(&self, pkg: &LockedPackage, env: &EnvRoot, staging: &Path) -> Result<(), FetchError> {
        if pkg.hashes.is_empty() {
            return Err(FetchError(format!(
                "{} has no hashes; refusing to fetch unverified code",
                pkg.key.name.as_str()
            )));
        }
        let python = env_python(env);
        let staging = std::path::absolute(staging).map_err(|e| FetchError(format!("resolve staging path: {e}")))?;
        let tmp = tempfile::tempdir().map_err(|e| FetchError(format!("create temp dir: {e}")))?;

        let mut line = format!("{}=={}", pkg.key.name.as_str(), pkg.key.version);
        for h in &pkg.hashes {
            line.push_str(&format!(" --hash=sha256:{h}"));
        }
        let reqs = tmp.path().join("requirements.txt");
        fs::write(&reqs, line + "\n").map_err(|e| FetchError(format!("write requirements: {e}")))?;

        let args = vec![
            os("pip"),
            os("install"),
            os("--no-deps"),
            os("--require-hashes"),
            os("--link-mode"),
            os("copy"),
            // The store is the only copy we want: without this uv also keeps every extracted wheel in its cache.
            os("--no-cache"),
            // Compile once here; every venv then links the same .pyc files instead of compiling its own.
            os("--compile-bytecode"),
            os("--python"),
            python.into_os_string(),
            os("--target"),
            staging.clone().into_os_string(),
            os("-r"),
            reqs.into_os_string(),
        ];
        self.uv.run(args, tmp.path()).map_err(|e| {
            FetchError(format!(
                "{} {}: {}",
                pkg.key.name.as_str(),
                pkg.key.version,
                e.message()
            ))
        })?;

        // Drop uv's lock file. `bin/` stays: it holds commands that are not entry points (`ruff`, `rst2html.py`),
        // and `materialize` gives each venv its own copy with the right shebang.
        let _ = fs::remove_file(staging.join(".lock"));
        let empty = fs::read_dir(&staging).map(|mut d| d.next().is_none()).unwrap_or(true);
        if empty {
            return Err(FetchError(format!(
                "{} {} installed no files",
                pkg.key.name.as_str(),
                pkg.key.version
            )));
        }
        Ok(())
    }
}

// ───────────── ManifestEditor ─────────────

/// `uv init --bare` / `uv add --no-sync`: uv owns pyproject.toml and uv.lock; cairn only owns
/// where the files end up.
#[derive(Clone, Debug, Default)]
pub struct UvEditor {
    pub(crate) uv: Uv,
}

impl ManifestEditor for UvEditor {
    fn create(&self, dir: &Path, opts: &ProjectOpts) -> Result<ManifestRef, EcoError> {
        let dir = std::path::absolute(dir).map_err(|e| EcoError(format!("resolve {}: {e}", dir.display())))?;
        let manifest = dir.join("pyproject.toml");
        if manifest.exists() {
            return Err(EcoError(format!("{} already exists", manifest.display())));
        }
        let mut args = vec![
            os("init"),
            os("--bare"),
            os("--no-workspace"),
            os("--name"),
            os(&project_name(&dir)),
        ];
        if let Some(py) = &opts.interpreter {
            args.push(os("--python"));
            args.push(os(py));
        }
        if opts.offline {
            args.push(os("--offline"));
        }
        self.uv.run(args, &dir).map_err(|e| EcoError(e.message()))?;
        Ok(ManifestRef {
            eco: ecosystem_id(),
            path: manifest,
        })
    }

    fn add(&self, m: &ManifestRef, specs: &[String], opts: &ProjectOpts) -> Result<(), ResolveError> {
        self.edit(m, &["add", "--no-sync"], opts, group_then(opts, specs))
    }

    fn remove(&self, m: &ManifestRef, names: &[String], opts: &ProjectOpts) -> Result<(), ResolveError> {
        self.edit(m, &["remove", "--no-sync"], opts, group_then(opts, names))
    }

    fn upgrade(&self, m: &ManifestRef, names: &[String], opts: &ProjectOpts) -> Result<(), ResolveError> {
        let tail = if names.is_empty() {
            vec![os("--upgrade")]
        } else {
            names.iter().flat_map(|n| [os("--upgrade-package"), os(n)]).collect()
        };
        self.edit(m, &["lock"], opts, tail)
    }
}

impl UvEditor {
    /// Runs `uv <head> [--python P] [--offline] <tail>` in the manifest's folder.
    fn edit(
        &self,
        m: &ManifestRef,
        head: &[&str],
        opts: &ProjectOpts,
        tail: Vec<OsString>,
    ) -> Result<(), ResolveError> {
        let dir = project_dir(m).map_err(ResolveError::Tool)?;
        let mut args: Vec<OsString> = head.iter().map(|h| os(h)).collect();
        if let Some(py) = &opts.interpreter {
            args.push(os("--python"));
            args.push(os(py));
        }
        if opts.offline {
            args.push(os("--offline"));
        }
        args.extend(self.uv.cooldown_args());
        args.extend(tail);
        self.uv.run(args, &dir).map_err(|e| e.into_resolve_error())?;
        Ok(())
    }
}

/// `--group <g>` (when asked for) followed by the package arguments.
fn group_then(opts: &ProjectOpts, items: &[String]) -> Vec<OsString> {
    let group = opts.group.iter().flat_map(|g| [os("--group"), os(g)]);
    group.chain(items.iter().map(|s| os(s))).collect()
}

/// A valid, normalised project name derived from the directory name.
fn project_name(dir: &Path) -> String {
    let raw = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches(|c| matches!(c, '-' | '_' | '.'));
    if trimmed.is_empty() {
        "project".into()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_names_are_derived_safely_from_directory_names() {
        assert_eq!(project_name(Path::new("/w/My Project!")), "my-project");
        assert_eq!(project_name(Path::new("/w/data_tool")), "data_tool");
        assert_eq!(project_name(Path::new("/w/---")), "project");
        assert_eq!(project_name(Path::new("/")), "project");
    }
}
