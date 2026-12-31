//! The Python ecosystem for cairn. Everything language-specific lives here; the engine only
//! sees the [`cairn_core::Ecosystem`] trait.
//!
//! Resolution, locking and fetching are delegated to `uv`; this crate decides *what* the
//! results mean for the store (which variant, which files go where).

mod conflicts;
mod interpreter;
mod layout;
mod pylock;
mod requirements;
mod tools;
mod uv;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use cairn_core::{
    EcoError, Ecosystem, EcosystemId, EnvLayout, Fetcher, LockSet, ManifestEditor, ManifestRef, PackageName,
    Requirement, Requirements, Resolver, StoreKey,
};

pub use interpreter::Interpreter;
pub use layout::{entry_script, foreign_packages, parse_entry_points, site_packages_rel, EntryPoint, VenvLayout};
pub use pylock::{parse_pylock, PURE_VARIANT};
pub use requirements::parse_requirements_file;
pub use tools::{UvEditor, UvFetcher, UvResolver};
pub use uv::{classify, Uv, UvFailure};

pub const ECOSYSTEM: &str = "python";
pub const MANIFEST: &str = "pyproject.toml";

pub fn ecosystem_id() -> EcosystemId {
    EcosystemId::new(ECOSYSTEM)
}

/// PEP 503: lowercase, and runs of `-`, `_`, `.` collapse to a single `-`.
pub fn normalize_name(raw: &str) -> PackageName {
    let mut out = String::with_capacity(raw.len());
    let mut sep = false;
    for c in raw.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            sep = true;
        } else {
            if sep && !out.is_empty() {
                out.push('-');
            }
            sep = false;
            out.extend(c.to_lowercase());
        }
    }
    PackageName::from_normalized(out)
}

pub struct PythonEcosystem {
    resolver: UvResolver,
    fetcher: UvFetcher,
    env: VenvLayout,
    editor: UvEditor,
}

impl Default for PythonEcosystem {
    fn default() -> Self {
        Self::with_uv(Uv::from_env())
    }
}

impl PythonEcosystem {
    pub fn with_uv(uv: Uv) -> Self {
        Self {
            resolver: UvResolver { uv: uv.clone() },
            fetcher: UvFetcher { uv: uv.clone() },
            env: VenvLayout::new(uv.clone()),
            editor: UvEditor { uv },
        }
    }
}

impl PythonEcosystem {
    /// Unpacks the wheel for `spec` (`name` or `name==1.2`) into the empty folder `dest`, for inspection. Nothing
    /// is installed and no package code runs: `--only-binary` means a source-only package is refused rather than
    /// built, because building runs its code. Returns the name and version that were unpacked.
    pub fn unpack_wheel(&self, spec: &str, python: Option<&str>, dest: &Path) -> Result<(String, String), EcoError> {
        self.unpack(spec, python, dest, false)?;
        let dist = fs::read_dir(dest)
            .map_err(|e| EcoError(format!("read {}: {e}", dest.display())))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .find_map(|n| n.strip_suffix(".dist-info").map(str::to_owned))
            .ok_or_else(|| EcoError(format!("{spec} unpacked no .dist-info folder")))?;
        let (name, version) = dist
            .rsplit_once('-')
            .ok_or_else(|| EcoError(format!("unexpected folder name {dist}.dist-info")))?;
        Ok((normalize_name(name).as_str().to_owned(), version.to_owned()))
    }

    /// Like `unpack_wheel`, but also the wheels of everything `spec` depends on, so an import can run.
    pub fn unpack_wheels_with_deps(&self, spec: &str, python: Option<&str>, dest: &Path) -> Result<(), EcoError> {
        self.unpack(spec, python, dest, true)
    }

    fn unpack(&self, spec: &str, python: Option<&str>, dest: &Path, deps: bool) -> Result<(), EcoError> {
        let mut args: Vec<std::ffi::OsString> = ["pip", "install", "--only-binary", ":all:", "--no-cache"]
            .iter()
            .map(Into::into)
            .collect();
        if !deps {
            args.push("--no-deps".into());
        }
        args.extend(["--link-mode".into(), "copy".into(), "--target".into(), dest.into()]);
        if let Some(p) = python {
            args.extend(["--python".into(), p.into()]);
        }
        args.extend(self.fetcher.uv.cooldown_args());
        args.push(spec.into());
        self.fetcher.uv.run(args, dest).map_err(|e| {
            let m = e.message();
            if m.contains("binary") || m.contains("wheel") {
                EcoError(format!(
                    "{spec} has no wheel for this machine, and cairn will not build a package just to look at it:\n{m}"
                ))
            } else {
                EcoError(m)
            }
        })?;
        Ok(())
    }
}

impl Ecosystem for PythonEcosystem {
    fn id(&self) -> EcosystemId {
        ecosystem_id()
    }

    fn detect(&self, project_dir: &Path) -> Option<ManifestRef> {
        let path = project_dir.join(MANIFEST);
        path.is_file().then(|| ManifestRef {
            eco: ecosystem_id(),
            path,
        })
    }

    fn normalize_name(&self, raw: &str) -> PackageName {
        normalize_name(raw)
    }

    fn propose(&self, c: &cairn_core::Conflict, req: &Requirements) -> Vec<cairn_core::Proposal> {
        conflicts::propose(c, req)
    }

    fn env_dir(&self) -> &str {
        ".venv"
    }

    fn is_environment(&self, path: &Path) -> bool {
        path.join("pyvenv.cfg").is_file()
    }

    fn manifest_name(&self) -> &str {
        MANIFEST
    }

    fn lock_name(&self) -> Option<&str> {
        Some("uv.lock")
    }

    fn foreign_packages(&self, env: &Path) -> usize {
        layout::foreign_packages(env)
    }

    fn other_manifest(&self, dir: &Path) -> Option<&str> {
        dir.join("package.json").is_file().then_some("package.json")
    }

    fn foreign_locks(&self) -> &[&str] {
        &["poetry.lock", "pdm.lock", "Pipfile.lock"]
    }

    fn import_source(&self, dir: &Path) -> Option<std::path::PathBuf> {
        let file = dir.join("requirements.txt");
        file.is_file().then_some(file)
    }

    fn parse_import(&self, file: &Path) -> Result<Vec<String>, EcoError> {
        requirements::parse_requirements_file(file)
    }

    fn environment_interpreter(&self, env: &Path) -> Option<String> {
        Interpreter::of_environment(env)
    }

    fn skip_dirs(&self) -> &[&str] {
        &[
            "node_modules",
            "target",
            "__pycache__",
            "site-packages",
            "dist",
            "build",
        ]
    }

    fn export_line(&self, key: &StoreKey) -> String {
        format!("{}=={}", key.name.as_str(), key.version)
    }

    fn accepts(&self, project_dir: &Path, env: &Path, key: &StoreKey, offline: bool) -> cairn_core::Accepts {
        self.resolver.accepts(project_dir, env, key, offline)
    }

    fn notes(&self, project_dir: &Path, env: &Path, requested: Option<&str>) -> Vec<String> {
        let mut out = Vec::new();
        let manifest = fs::read_to_string(project_dir.join(MANIFEST)).unwrap_or_default();
        if toml::from_str::<toml::Value>(&manifest).is_ok_and(|d| d.get("build-system").is_some()) {
            out.push(
                "this project's own package is not installed (cairn installs dependencies only); \
                 to import it, run `uv pip install -e . --no-deps --python .venv/bin/python`"
                    .to_string(),
            );
        }
        // A bare version like "3.12" can be compared; paths and names like "pypy3.10" are left to uv.
        if let Some(req) = requested.filter(|r| r.chars().all(|c| c.is_ascii_digit() || c == '.')) {
            if let Some(have) =
                interpreter::environment_version(env).filter(|h| h != req && !h.starts_with(&format!("{req}.")))
            {
                out.push(format!(
                    "the existing environment runs Python {have}, not {req}; delete .venv and run again to change it"
                ));
            }
        }
        out
    }

    fn read_requirements(&self, m: &ManifestRef) -> Result<Requirements, EcoError> {
        let text = fs::read_to_string(&m.path).map_err(|e| EcoError(format!("read {}: {e}", m.path.display())))?;
        let doc: toml::Value =
            toml::from_str(&text).map_err(|e| EcoError(format!("{} is not valid TOML: {e}", m.path.display())))?;
        let project = doc
            .get("project")
            .ok_or_else(|| EcoError(format!("{} has no [project] table", m.path.display())))?;
        let direct = project
            .get("dependencies")
            .and_then(|d| d.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(parse_requirement).collect())
            .unwrap_or_default();
        Ok(Requirements {
            manifest: m.clone(),
            direct,
        })
    }

    /// A venv holds exactly one version of each distribution.
    fn validate(&self, lock: &LockSet) -> Result<(), EcoError> {
        let mut seen: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for k in lock.0.keys() {
            seen.entry(k.name.as_str()).or_default().push(k.version.as_str());
        }
        let dups: Vec<String> = seen
            .into_iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|(n, v)| format!("{n} ({})", v.join(", ")))
            .collect();
        if dups.is_empty() {
            Ok(())
        } else {
            Err(EcoError(format!(
                "a virtualenv can hold one version per package, but the lock has several of: {}",
                dups.join("; ")
            )))
        }
    }

    fn resolver(&self) -> &dyn Resolver {
        &self.resolver
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }
    fn env(&self) -> &dyn EnvLayout {
        &self.env
    }
    fn editor(&self) -> &dyn ManifestEditor {
        &self.editor
    }
}

fn parse_requirement(s: &str) -> Requirement {
    let s = s.trim();
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(s.len());
    Requirement {
        name: normalize_name(&s[..end]),
        spec: s[end..].trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_core::{LockedPackage, StoreKey, Variant};

    #[test]
    fn notes_flag_an_uninstalled_own_package_and_an_ignored_python_request() {
        let d = std::env::temp_dir().join(format!("cairn-notes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".venv")).unwrap();
        fs::write(d.join(".venv/pyvenv.cfg"), "version_info = 3.13.1.final.0\n").unwrap();
        let eco = PythonEcosystem::default();
        let notes = |req| eco.notes(&d, &d.join(".venv"), req);

        fs::write(d.join(MANIFEST), "[project]\nname = \"p\"\n").unwrap();
        assert!(notes(None).is_empty());
        assert!(notes(Some("3.13")).is_empty());
        assert!(notes(Some("pypy3.10")).is_empty(), "names are left to uv");
        let n = notes(Some("3.12"));
        assert!(
            n.len() == 1 && n[0].contains("3.13.1") && n[0].contains("3.12"),
            "{n:?}"
        );

        fs::write(
            d.join(MANIFEST),
            "[project]\nname = \"p\"\n[build-system]\nrequires = []\n",
        )
        .unwrap();
        let n = notes(None);
        assert!(n.len() == 1 && n[0].contains("own package"), "{n:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn names_are_normalised_per_pep_503() {
        for (raw, want) in [
            ("Requests", "requests"),
            ("charset_normalizer", "charset-normalizer"),
            ("Foo.Bar__baz", "foo-bar-baz"),
            ("zope.interface", "zope-interface"),
            ("  Django  ", "django"),
            ("a--b", "a-b"),
        ] {
            assert_eq!(normalize_name(raw).as_str(), want, "{raw}");
        }
    }

    #[test]
    fn detects_only_projects_with_a_pyproject() {
        let t = tempfile::tempdir().unwrap();
        let eco = PythonEcosystem::default();
        assert!(eco.detect(t.path()).is_none());
        fs::write(t.path().join(MANIFEST), "[project]\nname='x'\n").unwrap();
        assert_eq!(eco.detect(t.path()).unwrap().path, t.path().join(MANIFEST));
    }

    #[test]
    fn reads_direct_requirements_with_their_specifiers() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join(MANIFEST);
        fs::write(
            &p,
            "[project]\nname='x'\ndependencies=['Requests>=2,<3', 'rich[jupyter] ; python_version>\"3.8\"', 'six']\n",
        )
        .unwrap();
        let eco = PythonEcosystem::default();
        let req = eco
            .read_requirements(&ManifestRef {
                eco: ecosystem_id(),
                path: p,
            })
            .unwrap();
        let got: Vec<_> = req
            .direct
            .iter()
            .map(|r| (r.name.as_str().to_string(), r.spec.clone()))
            .collect();
        assert_eq!(got[0], ("requests".to_string(), ">=2,<3".to_string()));
        assert_eq!(got[1].0, "rich");
        assert_eq!(got[2], ("six".to_string(), String::new()));
    }

    #[test]
    fn a_pyproject_without_a_project_table_is_a_clear_error() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join(MANIFEST);
        fs::write(&p, "[tool.black]\nline-length = 100\n").unwrap();
        let err = PythonEcosystem::default()
            .read_requirements(&ManifestRef {
                eco: ecosystem_id(),
                path: p,
            })
            .unwrap_err();
        assert!(err.0.contains("[project]"), "{err:?}");
    }

    #[test]
    fn validate_rejects_two_versions_of_one_package() {
        let key = |v: &str| StoreKey {
            eco: ecosystem_id(),
            name: normalize_name("six"),
            version: v.into(),
            variant: Variant("py3-none-any".into()),
        };
        let mut lock = LockSet::default();
        for v in ["1.16.0", "1.17.0"] {
            lock.0.insert(
                key(v),
                LockedPackage {
                    key: key(v),
                    hashes: vec!["h".into()],
                },
            );
        }
        let err = PythonEcosystem::default().validate(&lock).unwrap_err();
        assert!(err.0.contains("six (1.16.0, 1.17.0)"), "{err:?}");
        lock.0.remove(&key("1.16.0"));
        assert!(PythonEcosystem::default().validate(&lock).is_ok());
    }
}
