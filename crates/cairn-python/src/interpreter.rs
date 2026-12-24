//! Probing a Python interpreter for the tag that identifies binary artifacts built for it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cairn_core::EnvRoot;

#[derive(Clone, Debug)]
pub struct Interpreter {
    pub path: PathBuf,
    /// e.g. `cp312-linux_x86_64`: implementation + version (+ `t` if free-threaded) + platform.
    pub tag: String,
}

const PROBE: &str = r#"
import sys, sysconfig
impl = {"cpython": "cp", "pypy": "pp"}.get(sys.implementation.name, sys.implementation.name)
t = "t" if sysconfig.get_config_var("Py_GIL_DISABLED") else ""
plat = sysconfig.get_platform().replace("-", "_").replace(".", "_")
print(f"{impl}{sys.version_info[0]}{sys.version_info[1]}{t}-{plat}")
"#;

impl Interpreter {
    pub fn probe(path: &Path) -> Result<Self, String> {
        let path = std::path::absolute(path).map_err(|e| format!("resolve {}: {e}", path.display()))?;
        let out = Command::new(&path)
            .args(["-I", "-c", PROBE])
            .output()
            .map_err(|e| format!("cannot run interpreter {}: {e}", path.display()))?;
        if !out.status.success() {
            return Err(format!(
                "interpreter {} failed: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let tag = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if tag.is_empty() || tag.contains(char::is_whitespace) {
            return Err(format!("unexpected interpreter tag {tag:?} from {}", path.display()));
        }
        Ok(Self { path, tag })
    }
}

/// The interpreter inside a venv.
pub fn env_python(env: &EnvRoot) -> PathBuf {
    env.0.join("bin").join("python")
}

impl Interpreter {
    /// The interpreter an existing virtualenv runs on: the real file behind `bin/python`, else the
    /// `major.minor` from `pyvenv.cfg`.
    pub fn of_environment(env: &Path) -> Option<String> {
        of_environment_impl(env)
    }
}

/// The Python version a venv was made with (`3.12.3`), from its `pyvenv.cfg`.
pub(crate) fn environment_version(env: &Path) -> Option<String> {
    let cfg = fs::read_to_string(env.join("pyvenv.cfg")).ok()?;
    cfg.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        matches!(k.trim(), "version_info" | "version").then(|| v.trim().to_string())
    })
}

fn of_environment_impl(env: &Path) -> Option<String> {
    if let Ok(p) = fs::canonicalize(env.join("bin/python")) {
        return Some(p.to_string_lossy().into_owned());
    }
    let version = environment_version(env)?;
    let mut parts = version.split('.');
    Some(format!("{}.{}", parts.next()?, parts.next()?))
}

#[cfg(test)]
mod environment_tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cairn-interp-{}-{name}", std::process::id()));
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
        let got = of_environment_impl(&d).unwrap();
        assert!(got.ends_with("real-python"), "{got}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_usable_binary_the_version_comes_from_pyvenv_cfg() {
        let d = tmp("interp-cfg");
        fs::write(d.join("pyvenv.cfg"), "home = /usr/bin\nversion_info = 3.11.4.final.0\n").unwrap();
        assert_eq!(of_environment_impl(&d).as_deref(), Some("3.11"));
        fs::write(d.join("pyvenv.cfg"), "home = /usr/bin\nversion = 3.12.3\n").unwrap();
        assert_eq!(of_environment_impl(&d).as_deref(), Some("3.12"));
        fs::write(d.join("pyvenv.cfg"), "nothing useful\n").unwrap();
        assert_eq!(of_environment_impl(&d), None);
        let _ = fs::remove_dir_all(&d);
    }
}
