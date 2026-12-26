//! Thin runner around the `uv` binary, plus classification of its failures.
//!
//! uv's error text is not a stable API, so classification is deliberately conservative:
//! anything unrecognised becomes `ResolveError::Tool` carrying the raw output.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use cairn_core::{PackageName, ResolveError};

use crate::normalize_name;

#[derive(Clone, Debug)]
pub struct Uv {
    bin: PathBuf,
    /// Only resolve to files uploaded at least this many days ago (0 = no limit).
    cooldown_days: u32,
}

#[derive(Debug)]
pub enum UvFailure {
    NotFound,
    Io(String),
    Failed { code: Option<i32>, stderr: String },
}

impl Default for Uv {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Uv {
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            cooldown_days: 0,
        }
    }

    pub fn with_cooldown_days(mut self, days: u32) -> Self {
        self.cooldown_days = days;
        self
    }

    /// Arguments for every uv command that writes or checks `uv.lock`. They must be the same everywhere: uv
    /// stores the setting in the lock and treats a different one as a stale lock. A `UV_EXCLUDE_NEWER` the
    /// user set themselves wins.
    pub(crate) fn cooldown_args(&self) -> Vec<std::ffi::OsString> {
        if self.cooldown_days == 0 || std::env::var_os("UV_EXCLUDE_NEWER").is_some() {
            return Vec::new();
        }
        vec!["--exclude-newer".into(), format!("{} days", self.cooldown_days).into()]
    }

    /// `$CAIRN_UV` if set, otherwise `uv` from `PATH`.
    pub fn from_env() -> Self {
        Self::new(std::env::var_os("CAIRN_UV").unwrap_or_else(|| "uv".into()))
    }

    /// Runs uv in `cwd` and returns stdout.
    pub fn run<I, S>(&self, args: I, cwd: &Path) -> Result<String, UvFailure>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = Command::new(&self.bin)
            .args(args)
            .current_dir(cwd)
            .env("UV_NO_PROGRESS", "1")
            .env("NO_COLOR", "1")
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => UvFailure::NotFound,
                _ => UvFailure::Io(e.to_string()),
            })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(UvFailure::Failed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })
        }
    }
}

impl UvFailure {
    pub fn message(&self) -> String {
        match self {
            UvFailure::NotFound => {
                "`uv` was not found; install it from https://docs.astral.sh/uv/ or set CAIRN_UV".into()
            }
            UvFailure::Io(e) => format!("could not run uv: {e}"),
            UvFailure::Failed { code, stderr } => {
                format!(
                    "uv exited with {}:\n{}",
                    code.map_or("a signal".into(), |c| c.to_string()),
                    stderr.trim()
                )
            }
        }
    }

    pub fn into_resolve_error(self) -> ResolveError {
        match self {
            UvFailure::Failed { stderr, .. } => classify(&stderr),
            other => ResolveError::Tool(other.message()),
        }
    }
}

/// Maps uv's stderr to a structured error.
pub fn classify(stderr: &str) -> ResolveError {
    let s = stderr.trim();
    let lower = s.to_lowercase();

    // "not found" must be checked before "No solution found": uv reports a missing package
    // as an unsatisfiable resolution, but the right remedy is different.
    if lower.contains("was not found in the package registry") || lower.contains("there is no version of") {
        return ResolveError::NoCompatibleArtifact {
            name: extract_name(s),
            detail: s.to_string(),
        };
    }
    if lower.contains("no matching distribution found") {
        return ResolveError::NoCompatibleArtifact {
            name: extract_name(s),
            detail: s.to_string(),
        };
    }
    if lower.contains("no solution found") || lower.contains("unsatisfiable") {
        return ResolveError::Conflict(cairn_core::Conflict {
            involved: Vec::new(),
            explanation: s.to_string(),
        });
    }
    if lower.contains("failed to build") {
        return ResolveError::BuildFailed {
            name: extract_name(s),
            log: s.to_string(),
        };
    }
    if [
        "error sending request",
        "dns error",
        "failed to fetch",
        "connection refused",
        "timed out",
        "network",
    ]
    .iter()
    .any(|m| lower.contains(m))
    {
        return ResolveError::Network(s.to_string());
    }
    ResolveError::Tool(s.to_string())
}

/// Best-effort: the token after "Because " / "no version of " / "distribution found for ".
fn extract_name(s: &str) -> PackageName {
    for marker in [
        "there is no version of ",
        "no version of ",
        "distribution found for ",
        "Failed to build `",
        "Because ",
    ] {
        if let Some(i) = s.find(marker) {
            let rest = &s[i + marker.len()..];
            let tok: String = rest
                .trim_start_matches('`')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            if !tok.is_empty() {
                return normalize_name(&tok);
            }
        }
    }
    normalize_name("unknown")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsatisfiable_requirements_are_conflicts() {
        let e = classify("  × No solution found when resolving dependencies:\n  ╰─▶ Because you require six==1.16.0 and six==1.17.0, we can conclude that your requirements are unsatisfiable.");
        assert!(matches!(e, ResolveError::Conflict(_)), "{e:?}");
    }

    #[test]
    fn a_missing_package_is_not_reported_as_a_conflict() {
        let e = classify("  × No solution found when resolving dependencies:\n  ╰─▶ Because nonexistent-pkg-xyz was not found in the package registry and your project depends on nonexistent-pkg-xyz, we can conclude that your project's requirements are unsatisfiable.");
        match e {
            ResolveError::NoCompatibleArtifact { name, .. } => assert_eq!(name.as_str(), "nonexistent-pkg-xyz"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_version_of_names_the_package() {
        let e = classify("Because there is no version of Foo_Bar==9 and you require foo-bar==9, we can conclude that your requirements are unsatisfiable.");
        match e {
            ResolveError::NoCompatibleArtifact { name, .. } => assert_eq!(name.as_str(), "foo-bar"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn build_and_network_failures_are_recognised() {
        assert!(matches!(
            classify("  × Failed to build `pkg==1.0`"),
            ResolveError::BuildFailed { .. }
        ));
        assert!(matches!(
            classify(
                "error: Failed to fetch: `https://pypi.org/simple/x/`\n  Caused by: error sending request for url"
            ),
            ResolveError::Network(_)
        ));
    }

    #[test]
    fn anything_else_keeps_the_raw_output() {
        match classify("error: something new and strange") {
            ResolveError::Tool(t) => assert!(t.contains("strange")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_binary_is_reported_clearly() {
        let uv = Uv::new("/definitely/not/uv");
        let err = uv.run(["--version"], Path::new(".")).unwrap_err();
        assert!(matches!(err, UvFailure::NotFound));
        assert!(err.message().contains("docs.astral.sh"));
    }
}
