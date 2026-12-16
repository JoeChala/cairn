//! `cairn import`: turn a `requirements.txt` into a project.
//!
//! The file is parsed into requirement specifiers and handed to [`Engine::serve`], so manifest
//! creation, rollback on failure, resolving and linking stay in exactly one place.
//!
//! Supported: specifiers with extras and markers, comments, `\` continuations, `--hash=` options
//! (the lock is regenerated, so hashes are redundant) and `-r other.txt` includes.
//! Rejected, **with every offending line listed**: editable installs, URLs and paths, `name @ url`
//! references, `-c` constraint files, and index/find-links options. Silently dropping those would
//! produce an environment that differs from what the file asked for.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{abs, Engine, EngineError, Options, Report, Reporter};

const MAX_INCLUDE_DEPTH: usize = 8;

impl Engine {
    /// `cairn import <file>`: create the project (if needed) from a requirements file and sync it.
    pub fn import(
        &self,
        dir: &Path,
        requirements: &Path,
        opts: &Options,
        rep: &dyn Reporter,
    ) -> Result<Report, EngineError> {
        let specs = parse_requirements_file(requirements)?;
        if specs.is_empty() {
            return Err(EngineError::Requirements(format!(
                "{} contains no requirements",
                requirements.display()
            )));
        }
        self.serve(dir, &specs, opts, rep)
    }
}

/// Reads `path` (and its `-r` includes) into a de-duplicated, ordered list of specifiers.
pub fn parse_requirements_file(path: &Path) -> Result<Vec<String>, EngineError> {
    let mut specs = Vec::new();
    let mut problems = Vec::new();
    let mut seen_files = BTreeSet::new();
    read_into(&abs(path)?, 0, &mut seen_files, &mut specs, &mut problems)?;
    if !problems.is_empty() {
        return Err(EngineError::Requirements(format!(
            "cairn cannot import everything in {}:\n  {}",
            path.display(),
            problems.join("\n  ")
        )));
    }
    let mut seen = BTreeSet::new();
    specs.retain(|s| seen.insert(s.clone()));
    Ok(specs)
}

fn read_into(
    file: &Path,
    depth: usize,
    seen_files: &mut BTreeSet<PathBuf>,
    specs: &mut Vec<String>,
    problems: &mut Vec<String>,
) -> Result<(), EngineError> {
    if depth > MAX_INCLUDE_DEPTH {
        problems.push(format!("{}: -r includes nested too deeply", file.display()));
        return Ok(());
    }
    let canon = fs::canonicalize(file)
        .map_err(|e| EngineError::Requirements(format!("cannot read {}: {e}", file.display())))?;
    if !seen_files.insert(canon.clone()) {
        return Ok(()); // already included once (also breaks include cycles)
    }
    let text = fs::read_to_string(&canon)
        .map_err(|e| EngineError::Requirements(format!("cannot read {}: {e}", file.display())))?;
    let base = canon.parent().unwrap_or(Path::new("."));

    for (lineno, line) in logical_lines(&text) {
        let here = format!("{}:{lineno}", file.display());
        if let Some(rest) = option_arg(&line, &["-r", "--requirement"]) {
            read_into(&base.join(rest), depth + 1, seen_files, specs, problems)?;
        } else if line.starts_with('-') {
            problems.push(format!("{here}: `{line}` (options like this are not supported)"));
        } else if is_reference(&line) {
            problems.push(format!(
                "{here}: `{line}` (URLs, paths and VCS references are not supported)"
            ));
        } else {
            specs.push(strip_hashes(&line));
        }
    }
    Ok(())
}

/// Joins `\` continuations, drops comments and blank lines. Yields `(first line number, text)`.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let mut start = 0;
    for (i, raw) in text.lines().enumerate() {
        let (body, continued) = match raw.trim_end().strip_suffix('\\') {
            Some(b) => (b, true),
            None => (raw, false),
        };
        if acc.is_empty() {
            start = i + 1;
        }
        acc.push_str(body);
        acc.push(' ');
        if !continued {
            let line = strip_comment(&acc).trim().to_string();
            if !line.is_empty() {
                out.push((start, line));
            }
            acc.clear();
        }
    }
    let line = strip_comment(&acc).trim().to_string();
    if !line.is_empty() {
        out.push((start, line));
    }
    out
}

/// A comment starts at `#` at the beginning of a line or after whitespace (so `a#b` URL fragments survive).
fn strip_comment(s: &str) -> &str {
    let mut prev_ws = true;
    for (i, c) in s.char_indices() {
        if c == '#' && prev_ws {
            return &s[..i];
        }
        prev_ws = c.is_whitespace();
    }
    s
}

/// `-r file`, `-rfile`, `--requirement file`, `--requirement=file`.
fn option_arg<'a>(line: &'a str, names: &[&str]) -> Option<&'a str> {
    for n in names {
        if let Some(rest) = line.strip_prefix(n) {
            let rest = rest.strip_prefix('=').unwrap_or(rest).trim();
            if !rest.is_empty() && (n.starts_with("--") || !rest.starts_with('-')) {
                return Some(rest);
            }
        }
    }
    None
}

fn is_reference(line: &str) -> bool {
    let first = line.split_whitespace().next().unwrap_or("");
    line.contains(" @ ")
        || first.contains("://")
        || first.starts_with("git+")
        || first.starts_with('.')
        || first.starts_with('/')
        || first.ends_with(".whl")
        || first.ends_with(".tar.gz")
        || first.ends_with(".zip")
}

fn strip_hashes(line: &str) -> String {
    line.split_whitespace()
        .filter(|t| !t.starts_with("--hash="))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Vec<String>, String> {
        let dir = std::env::temp_dir().join(format!("cairn-import-{}-{}", std::process::id(), text.len()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("requirements.txt");
        fs::write(&f, text).unwrap();
        let r = parse_requirements_file(&f).map_err(|e| e.to_string());
        let _ = fs::remove_dir_all(&dir);
        r
    }

    #[test]
    fn plain_specifiers_markers_and_comments() {
        let got = parse(
            "# top comment\nrequests==2.31.0  # inline\n\nflask[async]>=3 ; python_version >= '3.9'\nurllib3\nrequests==2.31.0\n",
        )
        .unwrap();
        assert_eq!(
            got,
            vec![
                "requests==2.31.0",
                "flask[async]>=3 ; python_version >= '3.9'",
                "urllib3"
            ]
        );
    }

    #[test]
    fn continuations_and_hashes_collapse_to_one_specifier() {
        let got = parse("six==1.17.0 \\\n    --hash=sha256:aaa \\\n    --hash=sha256:bbb\nidna\n").unwrap();
        assert_eq!(got, vec!["six==1.17.0", "idna"]);
    }

    #[test]
    fn a_hash_inside_a_token_is_not_a_comment() {
        assert_eq!(parse("pkg==1.0 ; extra == 'a#b'\n").unwrap().len(), 1);
    }

    #[test]
    fn includes_are_followed_relative_to_the_including_file_and_cycles_terminate() {
        let dir = std::env::temp_dir().join(format!("cairn-import-inc-{}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("requirements.txt"), "a\n-r sub/more.txt\n").unwrap();
        fs::write(
            dir.join("sub/more.txt"),
            "b\n--requirement ../requirements.txt\n-rc.txt\n",
        )
        .unwrap();
        fs::write(dir.join("sub/c.txt"), "c\n").unwrap();
        let got = parse_requirements_file(&dir.join("requirements.txt")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got, vec!["a", "b", "c"]);
    }

    #[test]
    fn everything_unsupported_is_reported_together_with_its_line_numbers() {
        let err = parse(
            "ok\n-e .\n--index-url https://example.test/simple\ngit+https://example.test/x.git\nname @ https://example.test/x.whl\n./local\n-c constraints.txt\nfine\n",
        )
        .unwrap_err();
        for needle in ["requirements.txt:2", ":3", ":4", ":5", ":6", ":7"] {
            assert!(err.contains(needle), "missing {needle} in:\n{err}");
        }
        assert!(
            !err.contains(":1") && !err.contains(":8"),
            "supported lines are not blamed:\n{err}"
        );
    }

    #[test]
    fn a_missing_file_is_a_clear_error() {
        let err = parse_requirements_file(Path::new("/definitely/not/here.txt")).unwrap_err();
        assert!(err.to_string().contains("cannot read"));
    }
}
