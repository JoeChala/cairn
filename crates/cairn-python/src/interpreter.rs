//! Probing a Python interpreter for the tag that identifies binary artifacts built for it.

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
