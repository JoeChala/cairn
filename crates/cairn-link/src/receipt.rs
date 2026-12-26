//! Per-environment receipt: `<env>/.cairn/receipt.json`.
//!
//! The receipt is the ground truth for "what did cairn put in this env". Hardlinks cannot be
//! traced back to the store with `readlink`, so without it we would have to match inodes.
//! It also records exactly which paths/dirs each artifact created, so removal is precise.
//! It is written atomically (temp file + rename).

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use cairn_core::{
    EcosystemId, EnvRoot, LinkError, LinkMode, LinkOutcome, PackageName, ProjectId, Receipt, Receipts, StoreKey,
    Variant,
};
use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;
const DIR: &str = ".cairn";
const FILE: &str = "receipt.json";

/// The receipt as JSON under `<env>/.cairn/receipt.json`.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonReceipts;

impl Receipts for JsonReceipts {
    fn path(&self, env: &EnvRoot) -> PathBuf {
        env.0.join(DIR).join(FILE)
    }

    fn load(&self, env: &EnvRoot) -> Result<Receipt, LinkError> {
        let path = self.path(env);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Receipt::default()),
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
        let mut receipt = Receipt::new(raw.project_id.map(ProjectId));
        for e in raw.entries {
            let mode = parse_mode(&e.mode)?;
            receipt.record(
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
        Ok(receipt)
    }

    fn save(&self, env: &EnvRoot, receipt: &Receipt) -> Result<(), LinkError> {
        let dir = env.0.join(DIR);
        fs::create_dir_all(&dir).map_err(|e| err("create receipt dir", &dir, e))?;
        let raw = Raw {
            version: FORMAT_VERSION,
            project_id: receipt.project_id.as_ref().map(|p| p.0.clone()),
            entries: receipt
                .entries()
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
        // Flushed before the rename: after a power cut the receipt is the old one or the new one, never empty.
        File::create(&tmp)
            .and_then(|mut f| f.write_all(&json).and_then(|_| f.sync_all()))
            .and_then(|_| fs::rename(&tmp, &path))
            .map_err(|e| {
                let _ = fs::remove_file(&tmp);
                err("write receipt", &path, e)
            })
    }

    fn dangling(&self, env: &EnvRoot, receipt: &Receipt) -> Vec<PathBuf> {
        let mut bad: Vec<PathBuf> = receipt.entries().flat_map(|(_, o)| dangling_in(env, o)).collect();
        bad.sort();
        bad
    }

    fn broken(&self, env: &EnvRoot, receipt: &Receipt) -> Vec<StoreKey> {
        receipt
            .entries()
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
