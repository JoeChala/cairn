//! The venv side of the Python ecosystem: creating environments and describing how a store
//! artifact (the flat `uv pip install --target` layout) maps onto `site-packages`.
//!
//! Policy per file in an artifact:
//! * ordinary files            -> `Link` into site-packages
//! * `*.dist-info/INSTALLER`   -> generated per venv (`cairn`)
//! * `*.dist-info/RECORD`      -> `Copy` (each venv gets its own)
//! * `*.dist-info/REQUESTED`, `direct_url.json` -> dropped (they describe one install, not the package)
//! * root-level `*.pth`        -> `Copy` (processed at startup; keep them out of the shared store's inodes)
//! * `bin/`: console scripts are regenerated from `entry_points.txt` with a shebang that points at *this*
//!   venv's interpreter. Every other file there (`ruff`, `rst2html.py`) is kept: a script that starts with a
//!   Python shebang is written out with this venv's interpreter, anything else is linked as it is.
//! * `.lock` -> dropped.
//! * `__pycache__/*.<tag>.pyc` -> `Link`, but only for this venv's interpreter tag (`cpython-313`). A `.pyc`
//!   records its source's mtime and size, and a hardlink shares both, so Python accepts it as is. Other tags
//!   would be dead weight and are dropped.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use cairn_core::{EcoError, EnvLayout, EnvOpts, EnvRoot, FileAction, Materialization, StoredArtifact};

use crate::uv::Uv;

#[derive(Clone, Debug, Default)]
pub struct VenvLayout {
    uv: Uv,
}

impl VenvLayout {
    pub fn new(uv: Uv) -> Self {
        Self { uv }
    }
}

impl EnvLayout for VenvLayout {
    fn create(&self, root: &EnvRoot, opts: &EnvOpts) -> Result<(), EcoError> {
        let abs = std::path::absolute(&root.0).map_err(|e| EcoError(format!("resolve {}: {e}", root.0.display())))?;
        let cwd = abs
            .parent()
            .ok_or_else(|| EcoError(format!("environment path has no parent: {}", abs.display())))?;
        let mut args: Vec<std::ffi::OsString> = vec!["venv".into(), abs.clone().into_os_string()];
        if let Some(py) = &opts.interpreter {
            args.push("--python".into());
            args.push(py.into());
        }
        self.uv.run(args, cwd).map_err(|e| EcoError(e.message()))?;
        Ok(())
    }

    fn materialize(&self, env: &EnvRoot, art: &StoredArtifact) -> Result<Materialization, EcoError> {
        let site = site_packages_rel(env)?;
        let pyc_suffix = pyc_tag(&site).map(|t| format!(".{t}.pyc"));
        let python = std::path::absolute(env.0.join("bin").join("python"))
            .map_err(|e| EcoError(format!("resolve env python: {e}")))?;
        let files = list_files(&art.root)?;
        let mut actions = Vec::new();
        let mut entry_point_texts = Vec::new();
        let mut bin_files = Vec::new();

        for rel in &files {
            let comps: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or("")).collect();
            if comps.iter().any(|c| c.is_empty()) {
                return Err(EcoError(format!(
                    "non-UTF-8 path in package {}: {}",
                    art.key.name.as_str(),
                    rel.display()
                )));
            }
            if rel == Path::new(".lock") {
                continue;
            }
            if comps[0] == "bin" {
                bin_files.push(rel.clone()); // decided below, once the entry-point names are known
                continue;
            }
            if comps.contains(&"__pycache__") {
                let ours = comps.len() >= 2
                    && comps[comps.len() - 2] == "__pycache__"
                    && pyc_suffix
                        .as_ref()
                        .is_some_and(|s| comps[comps.len() - 1].ends_with(s.as_str()));
                if !ours {
                    continue;
                }
            }
            let to = site.join(rel);
            let in_dist_info = comps.len() >= 2 && comps[0].ends_with(".dist-info");
            let name = *comps.last().unwrap();
            if in_dist_info && comps.len() == 2 {
                match name {
                    "INSTALLER" => {
                        actions.push(FileAction::Write {
                            to,
                            contents: b"cairn\n".to_vec(),
                            executable: false,
                        });
                        continue;
                    }
                    "RECORD" => {
                        actions.push(FileAction::Copy { from: rel.clone(), to });
                        continue;
                    }
                    "REQUESTED" | "direct_url.json" => continue,
                    "entry_points.txt" => {
                        entry_point_texts.push(
                            fs::read_to_string(art.root.join(rel))
                                .map_err(|e| EcoError(format!("read {}: {e}", rel.display())))?,
                        );
                    }
                    _ => {}
                }
            }
            if comps.len() == 1 && name.ends_with(".pth") {
                actions.push(FileAction::Copy { from: rel.clone(), to });
            } else {
                actions.push(FileAction::Link { from: rel.clone(), to });
            }
        }

        let mut generated = BTreeSet::new();
        for text in entry_point_texts {
            for ep in parse_entry_points(&text) {
                let to = PathBuf::from("bin").join(&ep.name);
                generated.insert(to.clone());
                actions.push(FileAction::Write {
                    to,
                    contents: entry_script(&python, &ep).into_bytes(),
                    executable: true,
                });
            }
        }
        for rel in bin_files.into_iter().filter(|r| !generated.contains(r)) {
            actions.push(match python_script(&art.root.join(&rel))? {
                Some(rest) => FileAction::Write {
                    to: rel,
                    contents: [shebang(&python).as_bytes(), b"\n", &rest].concat(),
                    executable: true,
                },
                None => FileAction::Link {
                    from: rel.clone(),
                    to: rel,
                },
            });
        }
        Ok(Materialization {
            key: art.key.clone(),
            actions,
        })
    }
}

/// How many packages `env` holds, ignoring the tooling every `python -m venv` ships with.
/// A rough count from the `*.dist-info` / `*.egg-info` folders in `lib/python*/site-packages`.
pub fn foreign_packages(env: &Path) -> usize {
    const TOOLING: [&str; 4] = ["pip", "setuptools", "wheel", "pkg_resources"];
    let Ok(lib) = fs::read_dir(env.join("lib")) else {
        return 0;
    };
    lib.filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("python"))
        .filter_map(|e| fs::read_dir(e.path().join("site-packages")).ok())
        .flat_map(|rd| rd.filter_map(Result::ok))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name
                .strip_suffix(".dist-info")
                .or_else(|| name.strip_suffix(".egg-info"))?;
            let pkg = stem
                .rsplit_once('-')
                .map_or(stem, |(n, _)| n)
                .to_lowercase()
                .replace('-', "_");
            (!TOOLING.contains(&pkg.as_str())).then_some(())
        })
        .count()
}

/// `lib/pythonX.Y/site-packages`, relative to the env root.
pub fn site_packages_rel(env: &EnvRoot) -> Result<PathBuf, EcoError> {
    let lib = env.0.join("lib");
    let mut candidates: Vec<String> = fs::read_dir(&lib)
        .map_err(|e| EcoError(format!("not a virtualenv (cannot read {}): {e}", lib.display())))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("python") && lib.join(n).join("site-packages").is_dir())
        .collect();
    candidates.sort();
    candidates
        .into_iter()
        .next()
        .map(|n| PathBuf::from("lib").join(n).join("site-packages"))
        .ok_or_else(|| EcoError(format!("no lib/python*/site-packages in {}", env.0.display())))
}

/// The `.pyc` cache tag of the interpreter behind `lib/pythonX.Y[t]/site-packages`: `cpython-313`, `cpython-313t`.
fn pyc_tag(site: &Path) -> Option<String> {
    let dir = site.parent()?.file_name()?.to_str()?;
    let version = dir.strip_prefix("python")?;
    let digits: String = version.chars().filter(|c| *c != '.').collect();
    let ok = digits.trim_end_matches('t').chars().all(|c| c.is_ascii_digit()) && !digits.is_empty();
    ok.then(|| format!("cpython-{digits}"))
}

/// All regular files below `root`, as sorted relative paths. Symlinks are refused: a wheel that
/// contains one cannot be mapped faithfully by linking.
fn list_files(root: &Path) -> Result<Vec<PathBuf>, EcoError> {
    fn rec(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), EcoError> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| EcoError(format!("read {}: {e}", dir.display())))?
            .collect::<Result<_, _>>()
            .map_err(|e| EcoError(format!("read {}: {e}", dir.display())))?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let ft = e
                .file_type()
                .map_err(|e| EcoError(format!("stat {}: {e}", p.display())))?;
            if ft.is_symlink() {
                return Err(EcoError(format!(
                    "symlink inside a package is not supported: {}",
                    p.display()
                )));
            }
            if ft.is_dir() {
                rec(base, &p, out)?;
            } else {
                out.push(p.strip_prefix(base).expect("child of base").to_path_buf());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    rec(root, root, &mut out)?;
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
pub struct EntryPoint {
    pub name: String,
    pub module: String,
    pub attr: String,
}

/// Parses `[console_scripts]` and `[gui_scripts]` from an `entry_points.txt`.
pub fn parse_entry_points(text: &str) -> Vec<EntryPoint> {
    let mut out = Vec::new();
    let mut active = false;
    for raw in text.lines() {
        let line = raw.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            active = matches!(section.trim(), "console_scripts" | "gui_scripts");
            continue;
        }
        if !active {
            continue;
        }
        let Some((name, target)) = line.split_once('=') else {
            continue;
        };
        let target = target.split('[').next().unwrap_or("").trim(); // drop `[extras]`
        let Some((module, attr)) = target.split_once(':') else {
            continue;
        };
        let (name, module, attr) = (name.trim(), module.trim(), attr.trim());
        // The script name becomes a file name inside bin/: refuse anything that could escape it.
        if name.is_empty()
            || name.starts_with('.')
            || name.contains(['/', '\\'])
            || module.is_empty()
            || attr.is_empty()
        {
            continue;
        }
        out.push(EntryPoint {
            name: name.into(),
            module: module.into(),
            attr: attr.into(),
        });
    }
    out
}

/// The first line(s) of a script that runs under `python`. A shebang cannot hold whitespace and the kernel
/// truncates long ones, so those get pip's `sh` trampoline.
fn shebang(python: &Path) -> String {
    let py = python.display().to_string();
    if py.len() > 120 || py.contains(char::is_whitespace) {
        let q: String = py
            .chars()
            .flat_map(|c| {
                if matches!(c, '\\' | '"' | '$' | '`') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        format!("#!/bin/sh\n'''exec' \"{q}\" \"$0\" \"$@\"\n' '''")
    } else {
        format!("#!{py}")
    }
}

/// For a file in `bin/` that starts with a Python shebang: everything after that first line. `None` for any
/// other file (a compiled program, a shell script), which is linked as it is. Reads only the start of a binary.
fn python_script(path: &Path) -> Result<Option<Vec<u8>>, EcoError> {
    let err = |e: std::io::Error| EcoError(format!("read {}: {e}", path.display()));
    let mut head = Vec::new();
    fs::File::open(path)
        .map_err(err)?
        .take(512)
        .read_to_end(&mut head)
        .map_err(err)?;
    let line = head.split(|b| *b == b'\n').next().unwrap_or(&[]);
    let is_python = line.starts_with(b"#!")
        && String::from_utf8_lossy(line)
            .split_whitespace()
            .map(|w| w.rsplit('/').next().unwrap_or(w))
            .find(|w| *w != "env" && !w.starts_with('-') && !w.starts_with("#!"))
            .is_some_and(|w| w.starts_with("python"));
    if !is_python {
        return Ok(None);
    }
    let all = fs::read(path).map_err(err)?;
    let cut = all.iter().position(|b| *b == b'\n').map_or(all.len(), |i| i + 1);
    Ok(Some(all[cut..].to_vec()))
}

/// The same stub pip writes, with a shebang for this specific venv.
pub fn entry_script(python: &Path, ep: &EntryPoint) -> String {
    let first = ep.attr.split('.').next().unwrap_or(&ep.attr);
    let shebang = shebang(python);
    format!(
        "{shebang}\n# -*- coding: utf-8 -*-\nimport re\nimport sys\nfrom {module} import {first}\nif __name__ == \"__main__\":\n    sys.argv[0] = re.sub(r\"(-script\\.pyw|\\.exe)?$\", \"\", sys.argv[0])\n    sys.exit({attr}())\n",
        module = ep.module,
        attr = ep.attr,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_core::{EcosystemId, PackageName, StoreKey, Variant};

    fn artifact(root: &Path, files: &[(&str, &str)]) -> StoredArtifact {
        for (rel, body) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        StoredArtifact {
            key: StoreKey {
                eco: EcosystemId::new("python"),
                name: PackageName::from_normalized("pkg".into()),
                version: "1.0".into(),
                variant: Variant("py3-none-any".into()),
            },
            root: root.to_path_buf(),
        }
    }

    fn fake_venv(dir: &Path) -> EnvRoot {
        fs::create_dir_all(dir.join("lib/python3.12/site-packages")).unwrap();
        EnvRoot(dir.to_path_buf())
    }

    fn actions_by_dest(m: &Materialization) -> Vec<(String, &'static str)> {
        let mut v: Vec<_> = m
            .actions
            .iter()
            .map(|a| match a {
                FileAction::Link { to, .. } => (to.display().to_string(), "link"),
                FileAction::Copy { to, .. } => (to.display().to_string(), "copy"),
                FileAction::Write { to, .. } => (to.display().to_string(), "write"),
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn maps_files_onto_site_packages_with_the_documented_policy() {
        let t = tempfile::tempdir().unwrap();
        let art = artifact(
            &t.path().join("art"),
            &[
                ("pkg/__init__.py", ""),
                ("pkg/sub/mod.py", ""),
                ("pkg/__pycache__/mod.cpython-312.pyc", "x"),
                ("pkg-1.0.dist-info/METADATA", "m"),
                ("pkg-1.0.dist-info/RECORD", "r"),
                ("pkg-1.0.dist-info/INSTALLER", "uv"),
                ("pkg-1.0.dist-info/REQUESTED", ""),
                ("pkg-1.0.dist-info/direct_url.json", "{}"),
                ("pkg-1.0.dist-info/licenses/LICENSE", "l"),
                (
                    "pkg-1.0.dist-info/entry_points.txt",
                    "[console_scripts]\ntool = pkg.cli:main\n",
                ),
                ("helper.pth", "import x"),
                ("bin/tool", "#!/tmp/stale/python"),
                (".lock", ""),
            ],
        );
        let env = fake_venv(&t.path().join("venv"));
        let m = VenvLayout::default().materialize(&env, &art).unwrap();
        let sp = "lib/python3.12/site-packages";
        let got = actions_by_dest(&m);
        let expect: Vec<(String, &str)> = vec![
            ("bin/tool".into(), "write"),
            (format!("{sp}/helper.pth"), "copy"),
            (format!("{sp}/pkg-1.0.dist-info/INSTALLER"), "write"),
            (format!("{sp}/pkg-1.0.dist-info/METADATA"), "link"),
            (format!("{sp}/pkg-1.0.dist-info/RECORD"), "copy"),
            (format!("{sp}/pkg-1.0.dist-info/entry_points.txt"), "link"),
            (format!("{sp}/pkg-1.0.dist-info/licenses/LICENSE"), "link"),
            (format!("{sp}/pkg/__init__.py"), "link"),
            (format!("{sp}/pkg/__pycache__/mod.cpython-312.pyc"), "link"), // this venv's tag
            (format!("{sp}/pkg/sub/mod.py"), "link"),
        ];
        assert_eq!(got, expect);
    }

    #[test]
    fn commands_that_are_not_entry_points_are_kept() {
        let t = tempfile::tempdir().unwrap();
        let art = artifact(
            &t.path().join("art"),
            &[
                ("bin/rst2html.py", "#!/tmp/stale/venv/bin/python\n# doc\nprint('hi')\n"),
                ("bin/viaenv", "#!/usr/bin/env python3\nprint('x')\n"),
                ("bin/ruff", "\u{7f}ELF compiled program"),
                ("bin/helper.sh", "#!/bin/sh\necho hi\n"),
                ("bin/tool", "#!/stale/python\n"),
                (
                    "p-1.0.dist-info/entry_points.txt",
                    "[console_scripts]\ntool = pkg.cli:main\n",
                ),
            ],
        );
        let env = fake_venv(&t.path().join("venv"));
        let m = VenvLayout::default().materialize(&env, &art).unwrap();
        let py = std::path::absolute(env.0.join("bin/python")).unwrap();
        let written = |name: &str| -> Option<String> {
            m.actions.iter().find_map(|a| match a {
                FileAction::Write {
                    to,
                    contents,
                    executable: true,
                } if to == Path::new(name) => Some(String::from_utf8(contents.clone()).unwrap()),
                _ => None,
            })
        };
        assert_eq!(
            written("bin/rst2html.py").unwrap(),
            format!("#!{}\n# doc\nprint('hi')\n", py.display()),
            "only the shebang changes"
        );
        assert!(written("bin/viaenv")
            .unwrap()
            .starts_with(&format!("#!{}\n", py.display())));
        let by_dest = actions_by_dest(&m);
        for linked in ["bin/ruff", "bin/helper.sh"] {
            assert!(
                by_dest.contains(&(linked.to_string(), "link")),
                "{linked} is linked as it is: {by_dest:?}"
            );
        }
        assert_eq!(
            by_dest.iter().filter(|(d, _)| d == "bin/tool").count(),
            1,
            "the entry point wins over the stored file of the same name"
        );
        assert!(written("bin/tool").unwrap().contains("from pkg.cli import main"));
    }

    #[test]
    fn generated_script_points_at_this_venvs_python_not_the_stale_one() {
        let t = tempfile::tempdir().unwrap();
        let art = artifact(
            &t.path().join("art"),
            &[
                (
                    "p-1.0.dist-info/entry_points.txt",
                    "[console_scripts]\ntool = pkg.cli:main\n",
                ),
                ("bin/tool", "#!/stale"),
            ],
        );
        let env = fake_venv(&t.path().join("venv"));
        let m = VenvLayout::default().materialize(&env, &art).unwrap();
        let script = m
            .actions
            .iter()
            .find_map(|a| match a {
                FileAction::Write {
                    to,
                    contents,
                    executable: true,
                } if to == Path::new("bin/tool") => Some(String::from_utf8(contents.clone()).unwrap()),
                _ => None,
            })
            .expect("script generated");
        let py = std::path::absolute(env.0.join("bin/python")).unwrap();
        assert!(script.starts_with(&format!("#!{}\n", py.display())), "{script}");
        assert!(script.contains("from pkg.cli import main"));
        assert!(script.contains("sys.exit(main())"));
        assert!(!script.contains("stale"));
    }

    #[test]
    fn entry_point_parsing_handles_extras_comments_dotted_attrs_and_hostile_names() {
        let text = "\
[console_scripts]
good = pkg.mod:func
dotted = pkg.mod:Obj.method  # trailing comment
extras = pkg.mod:run [extra1, extra2]
../evil = pkg.mod:x
.hidden = pkg.mod:x
a/b = pkg.mod:x
nocolon = pkg.mod
[gui_scripts]
gui = pkg.gui:start
[other.group]
ignored = pkg:x
";
        let eps = parse_entry_points(text);
        let names: Vec<_> = eps.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["good", "dotted", "extras", "gui"]);
        assert_eq!(eps[1].attr, "Obj.method");
        assert_eq!(eps[2].attr, "run");
        let script = entry_script(Path::new("/v/bin/python"), &eps[1]);
        assert!(script.contains("from pkg.mod import Obj") && script.contains("sys.exit(Obj.method())"));
    }

    #[test]
    fn scripts_for_paths_with_spaces_or_great_length_use_the_sh_trampoline_and_really_run() {
        use std::os::unix::fs::PermissionsExt;
        let ep = EntryPoint {
            name: "tool".into(),
            module: "pkg".into(),
            attr: "main".into(),
        };
        assert!(entry_script(Path::new("/v/bin/python"), &ep).starts_with("#!/v/bin/python\n"));
        let long = format!("/{}/python", "d".repeat(130));
        assert!(entry_script(Path::new(&long), &ep).starts_with("#!/bin/sh\n"));

        // Run it for real from a directory with a space, using a fake interpreter that echoes its first argument.
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("my proj");
        fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("python");
        fs::write(&fake, "#!/bin/sh\necho \"py:$1\"\n").unwrap();
        let script = dir.join("tool");
        fs::write(&script, entry_script(&fake, &ep)).unwrap();
        for p in [&fake, &script] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new(&script).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("py:{}", script.display())
        );
    }

    #[test]
    fn only_bytecode_for_this_venvs_interpreter_is_linked() {
        let t = tempfile::tempdir().unwrap();
        let art = artifact(
            &t.path().join("art"),
            &[
                ("six.py", ""),
                ("__pycache__/six.cpython-312.pyc", ""),
                ("__pycache__/six.cpython-313.pyc", ""),
                ("pkg/__pycache__/m.cpython-312.pyc", ""),
                ("__pycache__/notes.txt", ""),
            ],
        );
        let env = fake_venv(&t.path().join("venv")); // lib/python3.12
        let m = VenvLayout::default().materialize(&env, &art).unwrap();
        let mut linked: Vec<String> = m
            .actions
            .iter()
            .filter_map(|a| match a {
                FileAction::Link { from, .. } => Some(from.display().to_string()),
                _ => None,
            })
            .collect();
        linked.sort();
        assert_eq!(
            linked,
            [
                "__pycache__/six.cpython-312.pyc",
                "pkg/__pycache__/m.cpython-312.pyc",
                "six.py"
            ]
        );
    }

    #[test]
    fn the_cache_tag_follows_the_site_packages_folder() {
        let tag = |p: &str| pyc_tag(Path::new(p));
        assert_eq!(tag("lib/python3.13/site-packages").as_deref(), Some("cpython-313"));
        assert_eq!(tag("lib/python3.13t/site-packages").as_deref(), Some("cpython-313t"));
        assert_eq!(tag("lib/python3.9/site-packages").as_deref(), Some("cpython-39"));
        assert_eq!(tag("lib/pypy3.10/site-packages"), None);
        assert_eq!(tag("lib/python/site-packages"), None);
    }

    #[test]
    fn symlinks_inside_a_package_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let art = artifact(&t.path().join("art"), &[("a.py", "")]);
        std::os::unix::fs::symlink("/etc/passwd", art.root.join("evil")).unwrap();
        let env = fake_venv(&t.path().join("venv"));
        assert!(VenvLayout::default().materialize(&env, &art).is_err());
    }

    #[test]
    fn site_packages_discovery_requires_a_real_venv() {
        let t = tempfile::tempdir().unwrap();
        assert!(site_packages_rel(&EnvRoot(t.path().to_path_buf())).is_err());
        let env = fake_venv(&t.path().join("venv"));
        assert_eq!(
            site_packages_rel(&env).unwrap(),
            PathBuf::from("lib/python3.12/site-packages")
        );
    }
}
