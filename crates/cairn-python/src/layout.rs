//! The venv side of the Python ecosystem: creating environments and describing how a store
//! artifact (the flat `uv pip install --target` layout) maps onto `site-packages`.
//!
//! Policy per file in an artifact:
//! * ordinary files            -> `Link` into site-packages
//! * `*.dist-info/INSTALLER`   -> generated per venv (`cairn`)
//! * `*.dist-info/RECORD`      -> `Copy` (each venv gets its own)
//! * `*.dist-info/REQUESTED`, `direct_url.json` -> dropped (they describe one install, not the package)
//! * root-level `*.pth`        -> `Copy` (processed at startup; keep them out of the shared store's inodes)
//! * `bin/`, `.lock`, `__pycache__` -> dropped; console scripts are regenerated from `entry_points.txt`
//!   with a shebang that points at *this* venv's interpreter.

use std::fs;
use std::path::{Path, PathBuf};

use cairn_core::{EcoError, EnvLayout, EnvOpts, EnvRoot, EnvState, FileAction, Materialization, StoredArtifact};
use cairn_link::receipt::Receipt;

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
        let python = std::path::absolute(env.0.join("bin").join("python"))
            .map_err(|e| EcoError(format!("resolve env python: {e}")))?;
        let files = list_files(&art.root)?;
        let mut actions = Vec::new();
        let mut entry_point_texts = Vec::new();

        for rel in &files {
            let comps: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or("")).collect();
            if comps.iter().any(|c| c.is_empty()) {
                return Err(EcoError(format!(
                    "non-UTF-8 path in package {}: {}",
                    art.key.name.as_str(),
                    rel.display()
                )));
            }
            if comps[0] == "bin" || rel == Path::new(".lock") || comps.contains(&"__pycache__") {
                continue;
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

        for text in entry_point_texts {
            for ep in parse_entry_points(&text) {
                actions.push(FileAction::Write {
                    to: PathBuf::from("bin").join(&ep.name),
                    contents: entry_script(&python, &ep).into_bytes(),
                    executable: true,
                });
            }
        }
        Ok(Materialization {
            key: art.key.clone(),
            actions,
        })
    }

    fn scan(&self, root: &EnvRoot) -> Result<EnvState, EcoError> {
        let receipt = Receipt::load(root).map_err(|e| EcoError(e.0))?;
        Ok(receipt.to_env_state(root))
    }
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

/// The same stub pip writes, with a shebang for this specific venv.
pub fn entry_script(python: &Path, ep: &EntryPoint) -> String {
    let first = ep.attr.split('.').next().unwrap_or(&ep.attr);
    format!(
        "#!{python}\n# -*- coding: utf-8 -*-\nimport re\nimport sys\nfrom {module} import {first}\nif __name__ == \"__main__\":\n    sys.argv[0] = re.sub(r\"(-script\\.pyw|\\.exe)?$\", \"\", sys.argv[0])\n    sys.exit({attr}())\n",
        python = python.display(),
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
            (format!("{sp}/pkg/sub/mod.py"), "link"),
        ];
        assert_eq!(got, expect);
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
