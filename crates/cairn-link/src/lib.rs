//! Filesystem implementation of [`cairn_core::Linker`], plus the per-env [`receipt`].
//!
//! Guarantees:
//! * **Contained.** Every path in a `Materialization` must be a plain relative path; `..`,
//!   absolute paths, and destinations that traverse a symlinked directory are rejected, so a
//!   malicious package cannot write outside the environment.
//! * **All-or-nothing.** If any action fails, everything this call created is rolled back.
//! * **Idempotent.** Re-applying an identical materialization succeeds and changes nothing.
//! * **Never clobbers.** A different file at the destination is a collision error.
//! * **Consistent mode.** One artifact uses one link mode. Fallback runs downward only
//!   (hardlink -> symlink -> copy) and is triggered only by "cannot link here" errors such
//!   as crossing filesystems, never by collisions or permission bugs.

pub mod receipt;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cairn_core::{EnvRoot, FileAction, LinkError, LinkMode, LinkOutcome, Linker, Materialization, StoredArtifact};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn rank(m: LinkMode) -> u8 {
    match m {
        LinkMode::Hardlink => 0,
        LinkMode::Symlink => 1,
        LinkMode::Copy => 2,
    }
}

#[derive(Debug, Clone)]
pub struct FsLinker {
    fallbacks: Vec<LinkMode>,
}

impl Default for FsLinker {
    /// hardlink -> symlink -> copy
    fn default() -> Self {
        Self {
            fallbacks: vec![LinkMode::Symlink, LinkMode::Copy],
        }
    }
}

impl FsLinker {
    /// Allow falling back to these modes (only modes "weaker" than the requested one are used).
    pub fn new(fallbacks: Vec<LinkMode>) -> Self {
        Self { fallbacks }
    }

    /// No fallback: a failure to use the requested mode is an error.
    pub fn strict() -> Self {
        Self { fallbacks: Vec::new() }
    }

    fn candidates(&self, requested: LinkMode) -> Vec<LinkMode> {
        let mut v = vec![requested];
        let mut rest: Vec<LinkMode> = self
            .fallbacks
            .iter()
            .copied()
            .filter(|m| rank(*m) > rank(requested))
            .collect();
        rest.sort_by_key(|m| rank(*m));
        rest.dedup();
        v.extend(rest);
        v
    }
}

impl Linker for FsLinker {
    fn apply(
        &self,
        art: &StoredArtifact,
        env: &EnvRoot,
        m: &Materialization,
        requested: LinkMode,
    ) -> Result<LinkOutcome, LinkError> {
        let env_root = absolute(&env.0)?;
        let art_root = absolute(&art.root)?;
        if !env_root.is_dir() {
            return Err(LinkError(format!(
                "environment root is not a directory: {}",
                env_root.display()
            )));
        }
        // Validate everything up front, before touching the filesystem.
        for a in &m.actions {
            match a {
                FileAction::Link { from, to } | FileAction::Copy { from, to } => {
                    check_rel(from)?;
                    check_rel(to)?;
                }
                FileAction::Write { to, .. } => check_rel(to)?,
            }
        }

        let candidates = self.candidates(requested);
        let mut ap = Applier {
            env: &env_root,
            art: &art_root,
            candidates: &candidates,
            mode: None,
            files: Vec::new(),
            new_files: Vec::new(),
            new_dirs: Vec::new(),
            checked_dirs: HashSet::new(),
        };
        for a in &m.actions {
            if let Err(e) = ap.run(a) {
                let undo = LinkOutcome {
                    mode: requested,
                    files: ap.new_files.clone(),
                    dirs: ap.new_dirs.clone(),
                };
                let _ = self.remove(env, &undo); // best-effort rollback
                return Err(e);
            }
        }
        Ok(LinkOutcome {
            mode: ap.mode.unwrap_or(requested),
            files: ap.files,
            dirs: ap.new_dirs,
        })
    }

    fn remove(&self, env: &EnvRoot, o: &LinkOutcome) -> Result<(), LinkError> {
        let root = absolute(&env.0)?;
        for rel in &o.files {
            check_rel(rel)?;
            no_symlink_ancestors(&root, rel)?;
            let p = root.join(rel);
            match fs::symlink_metadata(&p) {
                Ok(md) if md.is_dir() => {
                    return Err(LinkError(format!("refusing to remove directory: {}", p.display())))
                }
                Ok(_) => fs::remove_file(&p).map_err(|e| lerr("remove", &p, e))?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(lerr("stat", &p, e)),
            }
        }
        // Prune only directories this artifact created, deepest first, and only if empty.
        let mut dirs = o.dirs.clone();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for rel in dirs {
            check_rel(&rel)?;
            no_symlink_ancestors(&root, &rel)?;
            let _ = fs::remove_dir(root.join(&rel)); // non-empty or already gone: leave it
        }
        Ok(())
    }
}

// ───────────── applying one action ─────────────

struct Applier<'a> {
    env: &'a Path,
    art: &'a Path,
    candidates: &'a [LinkMode],
    mode: Option<LinkMode>,
    /// every destination belonging to the artifact (relative to env root)
    files: Vec<PathBuf>,
    /// subset we created in this call (what rollback may delete)
    new_files: Vec<PathBuf>,
    new_dirs: Vec<PathBuf>,
    /// Directories (relative to the env root) already checked or created in this call: a package puts
    /// thousands of files into a few dozen folders, and re-checking every ancestor per file cost 8 stats a file.
    checked_dirs: HashSet<PathBuf>,
}

impl Applier<'_> {
    fn run(&mut self, a: &FileAction) -> Result<(), LinkError> {
        match a {
            FileAction::Link { from, to } => self.link(from, to),
            FileAction::Copy { from, to } => self.copy(from, to),
            FileAction::Write {
                to,
                contents,
                executable,
            } => self.write(to, contents, *executable),
        }
    }

    fn source(&self, from: &Path) -> Result<(PathBuf, fs::Metadata), LinkError> {
        let src = self.art.join(from);
        let md = fs::symlink_metadata(&src).map_err(|e| lerr("stat source", &src, e))?;
        if !md.file_type().is_file() {
            return Err(LinkError(format!(
                "source is not a regular file (use a Copy action for special files): {}",
                src.display()
            )));
        }
        Ok((src, md))
    }

    /// Creates missing parent directories, refusing symlinked or non-directory components.
    fn dest(&mut self, to: &Path) -> Result<PathBuf, LinkError> {
        if to.parent().is_some_and(|p| self.checked_dirs.contains(p)) {
            return Ok(self.env.join(to));
        }
        let comps: Vec<Component> = to.components().collect();
        let mut cur = self.env.to_path_buf();
        let mut cur_rel = PathBuf::new();
        for c in &comps[..comps.len() - 1] {
            cur.push(c);
            cur_rel.push(c);
            if self.checked_dirs.contains(&cur_rel) {
                continue;
            }
            match fs::symlink_metadata(&cur) {
                Ok(md) if md.file_type().is_symlink() => {
                    return Err(LinkError(format!(
                        "refusing to write through symlink: {}",
                        cur.display()
                    )))
                }
                Ok(md) if md.is_dir() => {}
                Ok(_) => return Err(LinkError(format!("not a directory: {}", cur.display()))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cur).map_err(|e| lerr("create dir", &cur, e))?;
                    self.new_dirs.push(cur_rel.clone());
                }
                Err(e) => return Err(lerr("stat", &cur, e)),
            }
            self.checked_dirs.insert(cur_rel.clone());
        }
        Ok(self.env.join(to))
    }

    fn record(&mut self, to: &Path, created: bool) {
        self.files.push(to.to_path_buf());
        if created {
            self.new_files.push(to.to_path_buf());
        }
    }

    fn link(&mut self, from: &Path, to: &Path) -> Result<(), LinkError> {
        let (src, src_md) = self.source(from)?;
        let dst = self.dest(to)?;

        // Fast path once the mode is known: just try. `link`/`symlink` refuse to overwrite, so an existing
        // file shows up as AlreadyExists and takes the careful path below. (Copy renames over its target,
        // so it always checks first.)
        if let Some(m) = self.mode.filter(|m| *m != LinkMode::Copy) {
            match create(m, &src, &dst, &src_md) {
                Ok(()) => {
                    self.record(to, true);
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(lerr("link", &dst, e)),
            }
        }

        if let Ok(existing) = fs::symlink_metadata(&dst) {
            let modes = self.mode.map_or_else(|| self.candidates.to_vec(), |m| vec![m]);
            for m in modes {
                if identical(m, &src, &dst, &src_md, &existing) {
                    self.mode.get_or_insert(m);
                    self.record(to, false);
                    return Ok(());
                }
            }
            return Err(collision(&dst));
        }

        if let Some(m) = self.mode {
            create(m, &src, &dst, &src_md).map_err(|e| lerr("link", &dst, e))?;
        } else {
            let mut last_err = None;
            for &m in self.candidates {
                match create(m, &src, &dst, &src_md) {
                    Ok(()) => {
                        self.mode = Some(m);
                        last_err = None;
                        break;
                    }
                    Err(e) if recoverable(&e) => last_err = Some(e),
                    Err(e) => return Err(lerr("link", &dst, e)),
                }
            }
            if let Some(e) = last_err {
                return Err(lerr("link (no usable mode)", &dst, e));
            }
        }
        self.record(to, true);
        Ok(())
    }

    fn copy(&mut self, from: &Path, to: &Path) -> Result<(), LinkError> {
        let (src, src_md) = self.source(from)?;
        let dst = self.dest(to)?;
        if let Ok(existing) = fs::symlink_metadata(&dst) {
            if identical(LinkMode::Copy, &src, &dst, &src_md, &existing) {
                self.record(to, false);
                return Ok(());
            }
            return Err(collision(&dst));
        }
        copy_atomic(&src, &dst, &src_md).map_err(|e| lerr("copy", &dst, e))?;
        self.record(to, true);
        Ok(())
    }

    fn write(&mut self, to: &Path, contents: &[u8], executable: bool) -> Result<(), LinkError> {
        let dst = self.dest(to)?;
        if let Ok(existing) = fs::symlink_metadata(&dst) {
            if existing.is_file() && fs::read(&dst).map(|b| b == contents).unwrap_or(false) {
                self.record(to, false);
                return Ok(());
            }
            return Err(collision(&dst));
        }
        let tmp = tmp_name(&dst);
        let res = fs::write(&tmp, contents)
            .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 })))
            .and_then(|_| fs::rename(&tmp, &dst));
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(lerr("write", &dst, e));
        }
        self.record(to, true);
        Ok(())
    }
}

// ───────────── primitives ─────────────

fn create(mode: LinkMode, src: &Path, dst: &Path, src_md: &fs::Metadata) -> io::Result<()> {
    match mode {
        LinkMode::Hardlink => fs::hard_link(src, dst),
        LinkMode::Symlink => symlink(src, dst), // `src` is absolute, so the link survives anywhere
        LinkMode::Copy => copy_atomic(src, dst, src_md),
    }
}

/// Copies via a temp file + rename; the result is writable even if the source is read-only.
fn copy_atomic(src: &Path, dst: &Path, src_md: &fs::Metadata) -> io::Result<()> {
    let tmp = tmp_name(dst);
    let res = fs::copy(src, &tmp)
        .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(src_md.mode() | 0o200)))
        .and_then(|_| fs::rename(&tmp, dst));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn identical(mode: LinkMode, src: &Path, dst: &Path, src_md: &fs::Metadata, dst_md: &fs::Metadata) -> bool {
    match mode {
        LinkMode::Hardlink => {
            dst_md.file_type().is_file() && dst_md.dev() == src_md.dev() && dst_md.ino() == src_md.ino()
        }
        LinkMode::Symlink => dst_md.file_type().is_symlink() && fs::read_link(dst).map(|t| t == src).unwrap_or(false),
        LinkMode::Copy => {
            dst_md.file_type().is_file()
                && dst_md.len() == src_md.len()
                && matches!((fs::read(src), fs::read(dst)), (Ok(a), Ok(b)) if a == b)
        }
    }
}

/// "Cannot link here" (as opposed to a bug or a collision): safe to try a weaker mode.
fn recoverable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported | io::ErrorKind::TooManyLinks
    )
}

fn tmp_name(dst: &Path) -> PathBuf {
    dst.with_file_name(format!(
        ".cairn-tmp-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn absolute(p: &Path) -> Result<PathBuf, LinkError> {
    std::path::absolute(p).map_err(|e| lerr("resolve path", p, e))
}

fn lerr(what: &str, path: &Path, e: io::Error) -> LinkError {
    LinkError(format!("{what} ({}): {e}", path.display()))
}

fn collision(dst: &Path) -> LinkError {
    LinkError(format!(
        "collision: {} already exists with different content (two packages ship the same file?)",
        dst.display()
    ))
}

/// Only plain relative paths: no root, no `..`, no `.`, not empty.
fn check_rel(rel: &Path) -> Result<(), LinkError> {
    let ok = !rel.as_os_str().is_empty() && rel.components().all(|c| matches!(c, Component::Normal(_)));
    if ok {
        Ok(())
    } else {
        Err(LinkError(format!("unsafe path in materialization: {}", rel.display())))
    }
}

/// Used on removal paths (which may come from an on-disk receipt): no ancestor of `rel`
/// below `root` may be a symlink, otherwise a tampered receipt could delete outside the env.
fn no_symlink_ancestors(root: &Path, rel: &Path) -> Result<(), LinkError> {
    let comps: Vec<Component> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for c in &comps[..comps.len().saturating_sub(1)] {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(LinkError(format!("refusing to traverse symlink: {}", cur.display())))
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), // nothing to remove
            Err(e) => return Err(lerr("stat", &cur, e)),
        }
    }
    Ok(())
}
