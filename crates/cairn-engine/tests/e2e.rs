//! End-to-end tests against the real `uv` and PyPI.
//!
//! They need the network (and a `python3` on PATH), so they are ignored by default:
//!
//! ```text
//! cargo test -p cairn-engine --test e2e -- --ignored
//! ```
//!
//! Each test uses its own CAIRN_HOME-equivalent (`Paths`) so nothing touches the real store.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use cairn_core::{Accepts, Ecosystem, ResolveError, StoreKey, Variant};
use cairn_engine::{AutoDecider, Engine, EngineError, FileAuditLog, Options, Silent};
use cairn_link::{receipt::JsonReceipts, FsLinker};
use cairn_python::{PythonEcosystem, Uv, PURE_VARIANT};
use cairn_registry::SqliteRegistry;
use cairn_store::force_remove_all;
use cairn_store::FsStore;

static N: AtomicU64 = AtomicU64::new(0);

struct Rig {
    root: PathBuf,
    engine: Engine,
}

/// The same wiring the `cairn` binary does (`cairn-cli/src/wiring.rs`), against a throwaway home.
fn open(home: &Path) -> Engine {
    fs::create_dir_all(home).unwrap();
    Engine::new(
        vec![Box::new(PythonEcosystem::default())],
        Box::new(FsStore::open(home.join("store")).unwrap()),
        Box::new(FsLinker::default()),
        Box::new(JsonReceipts),
        Box::new(SqliteRegistry::open(home.join("registry.db")).unwrap()),
    )
    .with_audit(Box::new(FileAuditLog::new(home.join("audit.log"))))
}

impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cairn-e2e-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("projects")).unwrap();
        let engine = open(&root.join("home"));
        Self { root, engine }
    }
    /// Same, but a conflict with a proposal is fixed without asking.
    fn auto() -> Self {
        let mut rig = Self::new();
        rig.engine = open(&rig.root.join("home")).with_decider(Box::new(AutoDecider));
        rig
    }
    fn project(&self, name: &str) -> PathBuf {
        let p = self.root.join("projects").join(name);
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn opts(&self) -> Options {
        // The system python3 keeps the tests from downloading a managed interpreter.
        Options {
            python: Some("python3".into()),
            ..Options::default()
        }
    }
    fn serve(&self, dir: &Path, specs: &[&str]) -> Result<cairn_engine::Report, EngineError> {
        let specs: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
        self.engine.serve(dir, &specs, &self.opts(), &Silent)
    }
    fn init(&self, dir: &Path) -> Result<cairn_engine::Report, EngineError> {
        self.engine.init(dir, &self.opts(), &Silent)
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = force_remove_all(&self.root);
    }
}

fn python(dir: &Path, code: &str) -> String {
    let out = Command::new(dir.join(".venv/bin/python"))
        .args(["-c", code])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
#[ignore = "needs uv and network"]
fn serve_builds_a_working_venv_from_nothing() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let r = rig.serve(&dir, &["six"]).unwrap();

    assert!(r.manifest_created && r.env_created);
    assert!(dir.join("pyproject.toml").is_file() && dir.join("uv.lock").is_file());
    assert!(fs::read_to_string(dir.join("pyproject.toml")).unwrap().contains("six"));
    assert!(!python(&dir, "import six; print(six.__version__)").is_empty());

    // The imported file is a hardlink into the store.
    let file = python(&dir, "import six; print(six.__file__)");
    assert_eq!(fs::metadata(&file).unwrap().nlink(), 2, "store + venv");
}

#[test]
#[ignore = "needs uv and network"]
fn console_scripts_are_generated_for_this_venv_and_binary_wheels_get_an_interpreter_variant() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["charset-normalizer"]).unwrap();

    let script = fs::read_to_string(dir.join(".venv/bin/normalizer")).unwrap();
    assert!(
        script.starts_with(&format!("#!{}", dir.join(".venv/bin/python").display())),
        "{script}"
    );
    let out = Command::new(dir.join(".venv/bin/normalizer"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let variants: Vec<String> = rig
        .engine
        .store()
        .keys()
        .unwrap()
        .into_iter()
        .filter(|k| k.name.as_str() == "charset-normalizer")
        .map(|k| k.variant.0)
        .collect();
    assert_eq!(variants.len(), 1);
    assert!(
        variants[0].starts_with("cp"),
        "binary wheel => interpreter-specific variant, got {}",
        variants[0]
    );
}

#[test]
#[ignore = "needs uv and network"]
fn a_second_project_downloads_nothing_even_offline() {
    let rig = Rig::new();
    rig.serve(&rig.project("one"), &["six"]).unwrap();

    let two = rig.project("two");
    let opts = Options {
        offline: true,
        ..rig.opts()
    };
    let r = rig.engine.serve(&two, &["six".into()], &opts, &Silent).unwrap();
    assert_eq!((r.fetched, r.linked), (0, 1));
    assert_eq!(
        rig.engine
            .store()
            .keys()
            .unwrap()
            .iter()
            .filter(|k| k.name.as_str() == "six")
            .count(),
        1,
        "one copy"
    );
    assert_eq!(rig.engine.registry().projects().unwrap().len(), 2);
    assert!(!python(&two, "import six; print(six.__file__)").is_empty());
}

#[test]
#[ignore = "needs uv and network"]
fn init_works_from_a_hand_written_pyproject_and_follows_version_changes() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let write = |spec: &str| {
        fs::write(
            dir.join("pyproject.toml"),
            format!("[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\ndependencies = [\"{spec}\"]\n"),
        )
        .unwrap();
    };

    write("six==1.16.0");
    let first = rig.init(&dir).unwrap();
    assert!(!first.manifest_created && first.env_created);
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.16.0");

    write("six==1.17.0");
    let second = rig.init(&dir).unwrap();
    assert_eq!((second.unlinked, second.fetched, second.linked), (1, 1, 1));
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.17.0");

    // Both versions stay in the store; the registry says this project uses only the new one.
    let versions: Vec<String> = rig
        .engine
        .store()
        .keys()
        .unwrap()
        .into_iter()
        .filter(|k| k.name.as_str() == "six")
        .map(|k| k.version)
        .collect();
    assert_eq!(versions, ["1.16.0", "1.17.0"]);
    let used = rig.engine.registry().referenced_keys(&second.project_id).unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used.iter().next().unwrap().version, "1.17.0");
}

#[test]
#[ignore = "needs uv and network"]
fn a_missing_package_is_reported_as_missing_and_leaves_nothing_behind() {
    let rig = Rig::new();
    let dir = rig.project("app");
    let err = rig.serve(&dir, &["definitely-not-a-real-package-xyz"]).unwrap_err();
    match err {
        EngineError::Resolve(ResolveError::NoCompatibleArtifact { ref name, .. }) => {
            assert_eq!(name.as_str(), "definitely-not-a-real-package-xyz")
        }
        other => panic!("expected NoCompatibleArtifact, got {other}"),
    }
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        0,
        "the project we started was rolled back"
    );
}

#[test]
#[ignore = "needs uv and network"]
fn contradictory_requirements_are_reported_as_a_conflict_and_the_manifest_is_untouched() {
    // `uv add a==1 a==2` merges the two (last wins), so a real conflict has to come from the
    // manifest itself.
    let rig = Rig::new();
    let dir = rig.project("app");
    let manifest = "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\ndependencies = [\"six==1.16.0\", \"six==1.17.0\"]\n";
    fs::write(dir.join("pyproject.toml"), manifest).unwrap();

    let err = rig.init(&dir).unwrap_err();
    assert!(
        matches!(err, EngineError::Resolve(ResolveError::Conflict(_))),
        "got: {err}"
    );
    assert!(
        err.to_string().contains("unsatisfiable"),
        "the explanation from uv is passed through: {err}"
    );
    assert_eq!(fs::read_to_string(dir.join("pyproject.toml")).unwrap(), manifest);
    assert!(rig.engine.store().keys().unwrap().is_empty(), "nothing was installed");
}

#[test]
#[ignore = "needs uv and network"]
fn serving_the_same_package_twice_with_different_pins_replaces_the_pin() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["six==1.16.0"]).unwrap();
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.16.0");
    rig.serve(&dir, &["six==1.17.0"]).unwrap();
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.17.0");
}

#[test]
#[ignore = "needs uv and network"]
fn a_pin_that_clashes_with_a_dependency_is_fixed_when_the_decider_agrees() {
    let rig = Rig::auto();
    let dir = rig.project("app");
    let manifest = "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\ndependencies = [\"idna==2.0\", \"requests==2.31.0\"]\n";
    fs::write(dir.join("pyproject.toml"), manifest).unwrap();

    rig.init(&dir).unwrap();

    let after = fs::read_to_string(dir.join("pyproject.toml")).unwrap();
    assert!(after.contains("idna>=2.5") && !after.contains("idna==2.0"), "{after}");
    assert!(
        after.contains("requests==2.31.0"),
        "everything else is left alone:\n{after}"
    );
    assert!(python(&dir, "import requests; print(requests.__version__)").contains("2.31.0"));
}

#[test]
#[ignore = "needs uv and network"]
fn a_conflict_with_no_proposal_is_still_just_an_error_even_when_auto() {
    let rig = Rig::auto();
    let dir = rig.project("app");
    let manifest = "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\ndependencies = [\"six==1.16.0\", \"six==1.17.0\"]\n";
    fs::write(dir.join("pyproject.toml"), manifest).unwrap();

    let err = rig.init(&dir).unwrap_err();
    assert!(matches!(err, EngineError::Resolve(ResolveError::Conflict(_))), "{err}");
    assert_eq!(fs::read_to_string(dir.join("pyproject.toml")).unwrap(), manifest);
}

#[test]
#[ignore = "needs uv and network"]
fn remove_and_upgrade_work_against_real_uv() {
    let rig = Rig::new();
    let dir = rig.project("app");
    fs::write(
        dir.join("pyproject.toml"),
        "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\ndependencies = [\"six>=1.0\", \"idna\"]\n",
    )
    .unwrap();
    // Lock as of 2022 so there is something newer to upgrade to.
    let locked = Command::new("uv")
        .args(["lock", "--python", "python3"])
        .env("UV_EXCLUDE_NEWER", "2022-01-01T00:00:00Z")
        .current_dir(&dir)
        .status()
        .unwrap();
    assert!(locked.success());
    rig.init(&dir).unwrap();
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.16.0");

    let up = rig.engine.upgrade(&dir, &["six".into()], &rig.opts(), &Silent).unwrap();
    assert_eq!((up.unlinked, up.linked), (1, 1));
    assert_eq!(python(&dir, "import six; print(six.__version__)"), "1.17.0");
    assert!(rig.engine.export(&dir).unwrap().contains(&"six==1.17.0".to_string()));

    let rm = rig.engine.remove(&dir, &["idna".into()], &rig.opts(), &Silent).unwrap();
    assert_eq!(rm.unlinked, 1);
    assert!(!fs::read_to_string(dir.join("pyproject.toml")).unwrap().contains("idna"));
    assert_eq!(
        python(&dir, "import importlib.util as u; print(u.find_spec('idna') is None)"),
        "True"
    );
}

#[test]
#[ignore = "needs uv and network"]
fn compiled_bytecode_is_shared_between_projects_and_python_accepts_it() {
    let rig = Rig::new();
    let (a, b) = (rig.project("a"), rig.project("b"));
    rig.serve(&a, &["six"]).unwrap();
    rig.serve(&b, &["six"]).unwrap();

    let pyc = |dir: &Path| -> PathBuf {
        let sp = fs::read_dir(dir.join(".venv/lib"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("site-packages");
        fs::read_dir(sp.join("__pycache__"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("six."))
            .expect("six has a linked .pyc")
    };
    let (pa, pb) = (pyc(&a), pyc(&b));
    let (ma, mb) = (fs::metadata(&pa).unwrap(), fs::metadata(&pb).unwrap());
    assert_eq!(ma.ino(), mb.ino(), "one .pyc on disk for both projects");
    assert_eq!(ma.nlink(), 3, "the store plus two venvs");

    // Python must accept it as is: importing does not rewrite (replace) the file.
    python(&a, "import six");
    assert_eq!(fs::metadata(&pa).unwrap().ino(), ma.ino(), "the linked .pyc was valid");
}

#[test]
#[ignore = "needs uv and network"]
fn dev_group_packages_can_be_added_and_removed_in_their_own_group() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["six"]).unwrap();
    let dev = Options {
        group: Some("dev".into()),
        ..rig.opts()
    };

    rig.engine.serve(&dir, &["idna".into()], &dev, &Silent).unwrap();
    let manifest = fs::read_to_string(dir.join("pyproject.toml")).unwrap();
    let (main, groups) = manifest
        .split_once("[dependency-groups]")
        .expect("a dev group was created");
    assert!(
        groups.contains("idna") && !main.contains("idna"),
        "idna is a dev dependency only:\n{manifest}"
    );
    assert_eq!(
        python(&dir, "import idna; print('ok')"),
        "ok",
        "the dev group is installed"
    );

    // Without the flag uv cannot find it; with it, it goes.
    assert!(rig.engine.remove(&dir, &["idna".into()], &rig.opts(), &Silent).is_err());
    rig.engine.remove(&dir, &["idna".into()], &dev, &Silent).unwrap();
    assert!(!fs::read_to_string(dir.join("pyproject.toml")).unwrap().contains("idna"));
}

#[test]
#[ignore = "needs uv and network"]
fn locked_init_installs_from_a_fresh_lock_and_refuses_a_stale_one_without_touching_anything() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["six"]).unwrap();
    let locked = Options {
        locked: true,
        ..rig.opts()
    };
    fs::remove_dir_all(dir.join(".venv")).unwrap();
    rig.engine.init(&dir, &locked, &Silent).expect("a fresh lock installs");
    assert_eq!(python(&dir, "import six; print(six.__name__)"), "six");

    // Someone edits the manifest and forgets to lock.
    let manifest = dir.join("pyproject.toml");
    let edited = fs::read_to_string(&manifest)
        .unwrap()
        .replace("\"six", "\"idna\", \"six");
    fs::write(&manifest, &edited).unwrap();
    let lock_before = fs::read(dir.join("uv.lock")).unwrap();
    let err = rig.engine.init(&dir, &locked, &Silent).unwrap_err().to_string();
    assert!(err.contains("needs to be updated"), "{err}");
    assert_eq!(
        fs::read(dir.join("uv.lock")).unwrap(),
        lock_before,
        "the lock is not rewritten"
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), edited);

    // And no lock at all.
    fs::remove_file(dir.join("uv.lock")).unwrap();
    let err = rig.engine.init(&dir, &locked, &Silent).unwrap_err().to_string();
    assert!(err.contains("Unable to find lockfile"), "{err}");
    assert!(!dir.join("uv.lock").exists(), "a missing lock is not created in CI");
}

#[test]
#[ignore = "needs uv and network"]
fn accepts_says_yes_for_a_fitting_version_no_for_a_ruled_out_one_and_unknown_when_uv_is_missing() {
    let rig = Rig::new();
    let dir = rig.project("app");
    rig.serve(&dir, &["six"]).unwrap();
    let env = dir.join(".venv");
    let key = |v: &str| StoreKey {
        eco: cairn_python::ecosystem_id(),
        name: cairn_python::normalize_name("six"),
        version: v.into(),
        variant: Variant(PURE_VARIANT.into()),
    };
    let eco = PythonEcosystem::default();
    let files = |d: &Path| {
        (
            fs::read(d.join("pyproject.toml")).unwrap(),
            fs::read(d.join("uv.lock")).unwrap(),
        )
    };
    let before = files(&dir);

    // `serve` wrote `six>=1.17.0`, so only the release it chose or a newer one fits.
    assert_eq!(
        eco.accepts(&dir, &env, &key("1.16.0"), false),
        Accepts::No,
        "ruled out by `>=1.17.0`"
    );
    assert_eq!(eco.accepts(&dir, &env, &key("1.17.0"), false), Accepts::Yes);
    assert_eq!(files(&dir), before, "asking changes nothing");

    // Loosen the manifest: an older release now fits, and a version that does not exist still does not.
    let manifest = dir.join("pyproject.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, original.replace("six>=1.17.0", "six")).unwrap();
    assert_eq!(eco.accepts(&dir, &env, &key("1.16.0"), false), Accepts::Yes);
    assert_eq!(eco.accepts(&dir, &env, &key("9.9.9"), false), Accepts::No);

    fs::write(&manifest, original.replace("six>=1.17.0", "six<1.17")).unwrap();
    assert_eq!(eco.accepts(&dir, &env, &key("1.17.0"), false), Accepts::No);
    assert_eq!(eco.accepts(&dir, &env, &key("1.16.0"), false), Accepts::Yes);

    let no_uv = PythonEcosystem::with_uv(Uv::new("/nonexistent/uv"));
    assert!(matches!(no_uv.accepts(&dir, &env, &key("1.16.0"), false), Accepts::Unknown(why) if why.contains("uv")));
}

#[test]
#[ignore = "needs uv and network"]
fn commands_that_are_not_entry_points_are_installed_and_run() {
    let rig = Rig::new();
    let dir = rig.project("app");
    // docutils 0.16 ships rst2html.py as a plain script; ruff ships a compiled program in bin/.
    rig.serve(&dir, &["docutils==0.16", "ruff"]).unwrap();
    let bin = dir.join(".venv/bin");
    let run = |name: &str, arg: &str| {
        let out = Command::new(bin.join(name)).arg(arg).output().unwrap();
        assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(run("rst2html.py", "--version").contains("0.16"));
    assert!(run("ruff", "--version").starts_with("ruff "));
    let first_line = fs::read_to_string(bin.join("rst2html.py")).unwrap();
    let first_line = first_line.lines().next().unwrap();
    assert_eq!(
        first_line,
        format!("#!{}", bin.join("python").display()),
        "this venv's python, not the fetch-time one"
    );
}

#[test]
#[ignore = "needs uv and network"]
fn a_cooldown_resolves_to_an_older_release_and_is_kept_by_a_later_locked_install() {
    let mut rig = Rig::new();
    // Ten years: only files uploaded before late 2016 qualify, so the newest `six` (2024) is out.
    rig.engine = Engine::new(
        vec![Box::new(PythonEcosystem::with_uv(
            Uv::from_env().with_cooldown_days(3650),
        ))],
        Box::new(FsStore::open(rig.root.join("home/store")).unwrap()),
        Box::new(FsLinker::default()),
        Box::new(JsonReceipts),
        Box::new(SqliteRegistry::open(rig.root.join("home/registry.db")).unwrap()),
    );
    let dir = rig.project("old");
    rig.serve(&dir, &["six"]).unwrap();
    let lock = fs::read_to_string(dir.join("uv.lock")).unwrap();
    assert!(lock.contains("exclude-newer-span = \"P3650D\""), "{lock}");
    assert!(
        !lock.contains("version = \"1.17.0\""),
        "the newest six must be held back:\n{lock}"
    );
    // CI repeats the same setting; a lock made under a cooldown is not "stale" for it.
    let locked = Options {
        locked: true,
        ..rig.opts()
    };
    let r = rig.engine.init(&dir, &locked, &Silent).unwrap();
    assert_eq!(r.linked, 0, "already up to date");
}

#[test]
#[ignore = "needs uv and network"]
fn a_wheel_is_unpacked_for_inspection_and_a_source_only_package_is_refused_not_built() {
    let eco = PythonEcosystem::default();
    let dir = std::env::temp_dir().join(format!("cairn-unpack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (name, version) = eco.unpack_wheel("six==1.17.0", None, &dir).unwrap();
    assert_eq!((name.as_str(), version.as_str()), ("six", "1.17.0"));
    assert!(dir.join("six.py").is_file());

    let src = std::env::temp_dir().join(format!("cairn-unpack-src-{}", std::process::id()));
    let _ = fs::remove_dir_all(&src);
    fs::create_dir_all(&src).unwrap();
    let err = eco
        .unpack_wheel("antlr4-python3-runtime==4.9.3", None, &src)
        .unwrap_err();
    assert!(err.0.contains("will not build"), "{}", err.0);
    let left: Vec<_> = fs::read_dir(&src).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(
        left.iter().all(|n| n == ".lock"),
        "nothing was built or unpacked: {left:?}"
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&src);
}
