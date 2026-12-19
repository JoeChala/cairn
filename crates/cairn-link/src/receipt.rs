//! Per-environment receipt: `<env>/.cairn/receipt.json`.
//!
//! The receipt is the ground truth for "what did cairn put in this env". Hardlinks cannot be
//! traced back to the store with `readlink`, so without it we would have to match inodes.
//! It also records exactly which paths/dirs each artifact created, so removal is precise.
//! It is written atomically (temp file + rename).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cairn_core::{EcosystemId, EnvRoot, LinkError, LinkMode, LinkOutcome, PackageName, ProjectId, StoreKey, Variant};
use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;
const DIR: &str = ".cairn";
const FILE: &str = "receipt.json";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    pub project_id: Option<ProjectId>,
    entries: BTreeMap<StoreKey, LinkOutcome>,
}

impl Receipt {
    pub fn new(project_id: Option<ProjectId>) -> Self {
        Self {
            project_id,
            entries: BTreeMap::new(),
        }
    }

    pub fn path(env: &EnvRoot) -> PathBuf {
        env.0.join(DIR).join(FILE)
    }

    /// A missing receipt is an empty one (fresh env); an unreadable or newer-format one is an error.
    pub fn load(env: &EnvRoot) -> Result<Self, LinkError> {
        let path = Self::path(env);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(err("read receipt", &path, e)),
        };
        let raw: Raw = serde_json::from_slice(&bytes)
            .map_err(|e| LinkError(format!("corrupt receipt ({}): {e}", path.display())))?;
        if raw.version != FORMAT_VERSION {
            return Err(LinkError(format!(
                "unsupported receipt version {} (this cairn understands {FORMAT_VERSION})",
                raw.version
            )));
        }
        let mut entries = BTreeMap::new();
        for e in raw.entries {
            let mode = parse_mode(&e.mode)?;
            entries.insert(
                StoreKey {
                    eco: EcosystemId::new(e.key.eco),
                    name: PackageName::from_normalized(e.key.name),
                    version: e.key.version,
                    variant: Variant(e.key.variant),
                },
                LinkOutcome {
                    mode,
                    files: e.files.into_iter().map(PathBuf::from).collect(),
                    dirs: e.dirs.into_iter().map(PathBuf::from).collect(),
                },
            );
        }
        Ok(Self {
            project_id: raw.project_id.map(ProjectId),
            entries,
        })
    }

    pub fn save(&self, env: &EnvRoot) -> Result<(), LinkError> {
        let dir = env.0.join(DIR);
        fs::create_dir_all(&dir).map_err(|e| err("create receipt dir", &dir, e))?;
        let raw = Raw {
            version: FORMAT_VERSION,
            project_id: self.project_id.as_ref().map(|p| p.0.clone()),
            entries: self
                .entries
                .iter()
                .map(|(k, o)| {
                    Ok(EntryRaw {
                        key: KeyRaw {
                            eco: k.eco.as_str().to_string(),
                            name: k.name.as_str().to_string(),
                            version: k.version.clone(),
                            variant: k.variant.0.clone(),
                        },
                        mode: mode_str(o.mode).to_string(),
                        files: o.files.iter().map(|p| utf8(p)).collect::<Result<_, _>>()?,
                        dirs: o.dirs.iter().map(|p| utf8(p)).collect::<Result<_, _>>()?,
                    })
                })
                .collect::<Result<_, LinkError>>()?,
        };
        let json = serde_json::to_vec_pretty(&raw).map_err(|e| LinkError(format!("serialize receipt: {e}")))?;
        let path = dir.join(FILE);
        let tmp = dir.join(format!("{FILE}.tmp-{}", std::process::id()));
        fs::write(&tmp, json)
            .and_then(|_| fs::rename(&tmp, &path))
            .map_err(|e| {
                let _ = fs::remove_file(&tmp);
                err("write receipt", &path, e)
            })
    }

    pub fn record(&mut self, key: StoreKey, outcome: LinkOutcome) {
        self.entries.insert(key, outcome);
    }

    /// Removes and returns an entry, so the caller can hand it to `Linker::remove`.
    pub fn take(&mut self, key: &StoreKey) -> Option<LinkOutcome> {
        self.entries.remove(key)
    }

    pub fn installed(&self) -> BTreeSet<StoreKey> {
        self.entries.keys().cloned().collect()
    }

    /// Recorded files that are missing, or symlinks whose target is gone.
    pub fn dangling(&self, env: &EnvRoot) -> Vec<PathBuf> {
        let mut bad: Vec<PathBuf> = self.entries.values().flat_map(|o| dangling_in(env, o)).collect();
        bad.sort();
        bad
    }

    /// Entries with a recorded file that is gone. Dropping them from the receipt lets the next plan link
    /// them again. A lost *store* entry is not listed: the plan fetches it by itself, and the links the
    /// venv holds are still good (a hardlink keeps the data alive), so they must not be torn up first.
    pub fn broken(&self, env: &EnvRoot) -> Vec<StoreKey> {
        self.entries
            .iter()
            .filter(|(_, o)| !dangling_in(env, o).is_empty())
            .map(|(k, _)| k.clone())
            .collect()
    }
}

fn dangling_in(env: &EnvRoot, o: &LinkOutcome) -> Vec<PathBuf> {
    o.files
        .iter()
        .filter(|rel| {
            let p = env.0.join(rel);
            match fs::symlink_metadata(&p) {
                Err(_) => true,
                Ok(md) if md.file_type().is_symlink() => fs::metadata(&p).is_err(),
                Ok(_) => false,
            }
        })
        .cloned()
        .collect()
}

// ───────────── on-disk representation (kept separate from the domain types) ─────────────

#[derive(Serialize, Deserialize)]
struct Raw {
    version: u32,
    project_id: Option<String>,
    entries: Vec<EntryRaw>,
}
#[derive(Serialize, Deserialize)]
struct EntryRaw {
    key: KeyRaw,
    mode: String,
    files: Vec<String>,
    dirs: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct KeyRaw {
    eco: String,
    name: String,
    version: String,
    variant: String,
}

fn mode_str(m: LinkMode) -> &'static str {
    match m {
        LinkMode::Hardlink => "hardlink",
        LinkMode::Symlink => "symlink",
        LinkMode::Copy => "copy",
    }
}
fn parse_mode(s: &str) -> Result<LinkMode, LinkError> {
    match s {
        "hardlink" => Ok(LinkMode::Hardlink),
        "symlink" => Ok(LinkMode::Symlink),
        "copy" => Ok(LinkMode::Copy),
        other => Err(LinkError(format!("unknown link mode in receipt: {other:?}"))),
    }
}
fn utf8(p: &Path) -> Result<String, LinkError> {
    p.to_str()
        .map(str::to_owned)
        .ok_or_else(|| LinkError(format!("non-UTF-8 path cannot be recorded: {}", p.display())))
}
fn err(what: &str, path: &Path, e: io::Error) -> LinkError {
    LinkError(format!("{what} ({}): {e}", path.display()))
}
