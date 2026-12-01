//! Parsing PEP 751 `pylock.toml` (as written by `uv pip compile --format pylock.toml`) into a
//! [`LockSet`], and deciding each package's store variant.
//!
//! The compile step is platform-specific, so only wheels compatible with the target interpreter
//! are listed. uv still makes the final choice among them at fetch time; we only need a variant
//! that is *stable and honest*:
//!
//! * every listed wheel is `*-none-any`  -> `py3-none-any` (shared across interpreters)
//! * any binary wheel is listed           -> the interpreter tag, e.g. `cp312-linux_x86_64`
//! * only an sdist                        -> `sdist-<interpreter tag>` (uv builds it on fetch)

use std::collections::BTreeMap;

use cairn_core::{LockSet, LockedPackage, ResolveError, StoreKey, Variant};
use serde::Deserialize;

use crate::{ecosystem_id, normalize_name};

pub const PURE_VARIANT: &str = "py3-none-any";

#[derive(Deserialize)]
struct Pylock {
    #[serde(default)]
    packages: Vec<Pkg>,
}

#[derive(Deserialize)]
struct Pkg {
    name: String,
    version: Option<String>,
    #[serde(default)]
    wheels: Vec<Artifact>,
    sdist: Option<Artifact>,
    vcs: Option<toml::Value>,
    directory: Option<toml::Value>,
    archive: Option<toml::Value>,
}

#[derive(Deserialize)]
struct Artifact {
    name: Option<String>,
    url: Option<String>,
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

impl Artifact {
    fn filename(&self) -> Option<String> {
        self.name.clone().or_else(|| {
            let url = self.url.as_deref()?;
            let path = url.split(['?', '#']).next()?;
            path.rsplit('/').next().map(str::to_owned)
        })
    }
    fn sha256(&self) -> Option<&String> {
        self.hashes.get("sha256")
    }
}

pub fn parse_pylock(text: &str, interpreter_tag: &str) -> Result<LockSet, ResolveError> {
    let lock: Pylock =
        toml::from_str(text).map_err(|e| ResolveError::Tool(format!("cannot parse pylock.toml from uv: {e}")))?;
    let mut set = LockSet::default();
    for p in lock.packages {
        if p.vcs.is_some() || p.directory.is_some() || p.archive.is_some() {
            return Err(ResolveError::Tool(format!(
                "package `{}` comes from a VCS, directory or archive source, which cairn does not support yet",
                p.name
            )));
        }
        let version = p
            .version
            .clone()
            .ok_or_else(|| ResolveError::Tool(format!("package `{}` has no pinned version", p.name)))?;

        let (variant, artifacts): (String, Vec<&Artifact>) = if !p.wheels.is_empty() {
            let pure = p
                .wheels
                .iter()
                .all(|w| w.filename().is_some_and(|f| f.ends_with("-none-any.whl")));
            (
                if pure {
                    PURE_VARIANT.to_string()
                } else {
                    interpreter_tag.to_string()
                },
                p.wheels.iter().collect(),
            )
        } else if let Some(s) = &p.sdist {
            (format!("sdist-{interpreter_tag}"), vec![s])
        } else {
            return Err(ResolveError::Tool(format!(
                "package `{}` lists neither wheels nor an sdist",
                p.name
            )));
        };

        let hashes: Vec<String> = artifacts.iter().filter_map(|a| a.sha256().cloned()).collect();
        if hashes.is_empty() {
            return Err(ResolveError::Tool(format!(
                "package `{}` has no sha256 hash; refusing to install unverified code",
                p.name
            )));
        }
        let key = StoreKey {
            eco: ecosystem_id(),
            name: normalize_name(&p.name),
            version,
            variant: Variant(variant),
        };
        set.0.insert(key.clone(), LockedPackage { key, hashes });
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "cp312-linux_x86_64";

    fn pkg(name: &str, version: &str, wheels: &[&str], sdist: bool) -> String {
        let mut s = format!("[[packages]]\nname = \"{name}\"\nversion = \"{version}\"\n");
        if sdist {
            s += &format!(
                "sdist = {{ url = \"https://x/{name}-{version}.tar.gz\", hashes = {{ sha256 = \"{:064}\" }} }}\n",
                9
            );
        }
        if !wheels.is_empty() {
            let items: Vec<String> = wheels
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    format!(
                        "{{ url = \"https://x/{w}\", hashes = {{ sha256 = \"{:064}\" }} }}",
                        i + 1
                    )
                })
                .collect();
            s += &format!("wheels = [{}]\n", items.join(", "));
        }
        s
    }

    fn one(text: &str) -> LockedPackage {
        parse_pylock(text, TAG).unwrap().0.into_values().next().unwrap()
    }

    #[test]
    fn pure_python_packages_get_the_interpreter_independent_variant() {
        let p = one(&pkg("Requests", "2.34.2", &["requests-2.34.2-py3-none-any.whl"], true));
        assert_eq!(p.key.variant.0, "py3-none-any");
        assert_eq!(p.key.name.as_str(), "requests");
        assert_eq!(p.hashes.len(), 1);
    }

    #[test]
    fn any_binary_wheel_makes_the_variant_interpreter_specific_and_keeps_every_hash() {
        let p = one(&pkg(
            "charset_normalizer",
            "3.5.3",
            &[
                "charset_normalizer-3.5.3-cp312-cp312-manylinux_2_28_x86_64.whl",
                "charset_normalizer-3.5.3-cp37-abi3-manylinux_2_28_x86_64.whl",
                "charset_normalizer-3.5.3-py3-none-any.whl",
            ],
            true,
        ));
        assert_eq!(p.key.variant.0, TAG);
        assert_eq!(p.key.name.as_str(), "charset-normalizer");
        assert_eq!(p.hashes.len(), 3, "uv may pick any of them, so all must be accepted");
    }

    #[test]
    fn sdist_only_packages_are_marked_as_built_from_source() {
        let p = one(&pkg("oldpkg", "0.1", &[], true));
        assert_eq!(p.key.variant.0, format!("sdist-{TAG}"));
    }

    #[test]
    fn unsupported_sources_and_missing_hashes_are_rejected() {
        let vcs = "[[packages]]\nname = \"x\"\nversion = \"1\"\nvcs = { type = \"git\", url = \"https://g/x\" }\n";
        assert!(parse_pylock(vcs, TAG).is_err());
        let dir = "[[packages]]\nname = \"x\"\ndirectory = { path = \".\" }\n";
        assert!(parse_pylock(dir, TAG).is_err());
        let nohash = "[[packages]]\nname = \"x\"\nversion = \"1\"\nwheels = [{ url = \"https://x/x-1-py3-none-any.whl\", hashes = {} }]\n";
        let err = parse_pylock(nohash, TAG).unwrap_err();
        assert!(format!("{err:?}").contains("unverified"));
        assert!(parse_pylock("not [toml", TAG).is_err());
    }

    #[test]
    fn several_packages_and_empty_locks() {
        let text = format!(
            "{}\n{}",
            pkg("a", "1", &["a-1-py3-none-any.whl"], false),
            pkg("b", "2", &["b-2-py3-none-any.whl"], false)
        );
        assert_eq!(parse_pylock(&text, TAG).unwrap().0.len(), 2);
        assert!(parse_pylock("lock-version = \"1.0\"\n", TAG).unwrap().0.is_empty());
    }
}
