//! The `cairn` command line.
//!
//! ```text
//! cairn init                    set up .venv for the pyproject.toml in this folder
//! cairn serve requests flask    create the project if needed, add the packages, set up .venv
//! ```

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cairn_core::{Conflict, Decider, Decision, LinkMode, Proposal};
use cairn_engine::{
    change_spec, AdoptEntry, AdoptOptions, AdoptOutcome, AutoDecider, DoctorReport, EntryInfo, Event, FindingKind,
    GcOptions, GcReport, Options, Report, Reporter, VerifyReport,
};
use clap::{Parser, Subcommand, ValueEnum};

mod wiring;

#[derive(Parser)]
#[command(name = "cairn", version, about = "A shared-store dependency manager")]
struct Cli {
    /// Run as if started in this directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    directory: Option<PathBuf>,

    /// Language ecosystem. Detected from the project when omitted. Only `python` exists so far.
    #[arg(long, global = true, value_name = "LANG")]
    lang: Option<String>,

    /// Python interpreter to use: a version like 3.12, or a path.
    #[arg(long, global = true, value_name = "PYTHON")]
    python: Option<String>,

    /// How packages are placed in the environment. Falls back automatically when impossible.
    #[arg(long, global = true, value_enum, default_value = "hardlink")]
    link_mode: Mode,

    /// Do not use the network; rely on what is already cached.
    #[arg(long, global = true)]
    offline: bool,

    /// When the requirements conflict and cairn can suggest a fix, apply the first suggestion
    /// without asking. Without this, cairn asks on a terminal and otherwise just reports the conflict.
    #[arg(long, global = true)]
    auto: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set up .venv for the pyproject.toml in this folder.
    Init,
    /// Add packages to this folder's project and set up .venv.
    ///
    /// Without a pyproject.toml, one is created first. Without package names, behaves like `init`.
    Serve {
        /// Requirement specifiers, e.g. `requests` or `"flask>=3"`.
        packages: Vec<String>,
        #[command(flatten)]
        group: GroupArgs,
    },
    /// Remove packages from this folder's pyproject.toml and from .venv.
    Remove {
        /// Package names, e.g. `requests`.
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        group: GroupArgs,
    },
    /// Move to the newest allowed versions: the named packages, or everything.
    Upgrade { packages: Vec<String> },
    /// Print what is installed in .venv, pinned (`name==version`), for a requirements.txt.
    Export {
        /// Write to this file instead of stdout.
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Run a command with this folder's .venv active, without activating it.
    Run {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show how much disk the shared store saves.
    Stats {
        /// Same meaning as for `gc`: how long a vanished project still counts as a user.
        #[arg(long, value_name = "DAYS", default_value_t = 30)]
        ttl_days: u64,
    },
    /// Remove store entries that no live project uses, and forget projects that are gone.
    ///
    /// An entry is only removed if no project references it, no virtualenv hardlinks it, and it is
    /// older than the grace period. Use --dry-run to see what would go.
    Gc {
        /// Show what would be removed without removing anything.
        #[arg(long)]
        dry_run: bool,
        /// A project whose virtualenv is gone is forgotten only after this many days unseen.
        #[arg(long, value_name = "DAYS", default_value_t = 30)]
        ttl_days: u64,
        /// Never remove entries younger than this many hours.
        #[arg(long, value_name = "HOURS", default_value_t = 24)]
        grace_hours: u64,
    },
    /// Create a project from a requirements.txt (plain specifiers and `-r` includes).
    Import {
        /// The requirements file.
        file: PathBuf,
    },
    /// Move existing projects onto cairn: replace each old virtualenv with a cairn one.
    ///
    /// Searches FOLDER for projects. For each, the old .venv is moved to .venv.pre-cairn, a cairn
    /// environment is built from the project's pyproject.toml, and if that fails the old one is put back.
    /// Projects already on cairn are skipped, so it is safe to run again. Try --dry-run first.
    Adopt {
        /// Where to look for projects.
        #[arg(default_value = ".")]
        folder: PathBuf,
        /// Show what would happen without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// How many folders below FOLDER to search.
        #[arg(long, default_value_t = 3, value_name = "N")]
        depth: usize,
        /// Also adopt folders that only have a requirements.txt (creates a pyproject.toml there).
        #[arg(long)]
        import_requirements: bool,
        /// Delete each old environment after its project was adopted successfully.
        #[arg(long)]
        delete_old: bool,
    },
    /// Check the registry against the environments on disk and report problems.
    Doctor {
        /// Repair what is safe to repair (registry rows); everything else is only reported.
        #[arg(long)]
        fix: bool,
    },
    /// Re-hash every store entry against the hashes recorded when it was stored.
    Verify {
        /// Record the current contents of entries that have no hashes yet (stored by an older cairn).
        #[arg(long)]
        baseline: bool,
    },
    /// List what is in the shared store and how much of it is in use.
    Ls {
        /// Only show entries that `cairn gc` could reclaim.
        #[arg(long)]
        unused: bool,
        /// Same meaning as for `gc`: how long a vanished project still counts as a user.
        #[arg(long, value_name = "DAYS", default_value_t = 30)]
        ttl_days: u64,
    },
}

/// Which dependency list `serve` and `remove` act on. Without either flag: the main `dependencies`.
#[derive(clap::Args)]
struct GroupArgs {
    /// Use the `dev` group (test and lint tools) instead of the main dependencies.
    #[arg(long, conflicts_with = "group")]
    dev: bool,
    /// Use this dependency group instead of the main dependencies.
    #[arg(long, value_name = "NAME")]
    group: Option<String>,
}

impl GroupArgs {
    fn name(self) -> Option<String> {
        self.dev.then(|| "dev".to_string()).or(self.group)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Hardlink,
    Symlink,
    Copy,
}

impl From<Mode> for LinkMode {
    fn from(m: Mode) -> Self {
        match m {
            Mode::Hardlink => LinkMode::Hardlink,
            Mode::Symlink => LinkMode::Symlink,
            Mode::Copy => LinkMode::Copy,
        }
    }
}

/// Progress goes to stderr so stdout stays clean for the final summary.
///
/// Each download prints its label once as a normal line. While it runs and stderr is a terminal, a
/// background ticker redraws only a short line below it (`⠹ 14s`) so a slow download is visibly alive.
/// The redrawn line must stay far shorter than any terminal: a line that wraps leaves one row behind
/// per redraw, because erase-line only clears the row the cursor is on. Piped (CI): no thread at all.
/// Dropping the printer stops the ticker, so a failed download cannot leave a spinner over the error.
struct Printer {
    tty: bool,
    ticker: Mutex<Option<Ticker>>,
}

struct Ticker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Ticker {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let mut i = 0;
            while !flag.load(Ordering::Relaxed) {
                eprint!("\r\x1b[2K{}", spinner_line(i, started.elapsed()));
                i += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        Self { stop, handle }
    }

    /// Stops the thread and erases its line.
    fn finish(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.join();
        eprint!("\r\x1b[2K");
    }
}

impl Printer {
    fn new() -> Self {
        Self {
            tty: std::io::stderr().is_terminal(),
            ticker: Mutex::new(None),
        }
    }

    fn stop_ticker(&self) {
        if let Some(t) = self.ticker.lock().ok().and_then(|mut g| g.take()) {
            t.finish();
        }
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        self.stop_ticker();
    }
}

/// `    ⠹ 14s`: short on purpose (see `Printer`).
fn spinner_line(frame: usize, elapsed: Duration) -> String {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    format!("    {} {}", FRAMES[frame % FRAMES.len()], elapsed_text(elapsed))
}

fn elapsed_text(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

impl Reporter for Printer {
    fn event(&self, e: Event<'_>) {
        self.stop_ticker(); // any new event ends the previous download's line
        match e {
            Event::CreatedManifest(p) => eprintln!("created {}", p.display()),
            Event::Adding(specs) => eprintln!("adding {}", specs.join(", ")),
            Event::CreatedEnv(p) => eprintln!("created {}", p.display()),
            Event::Resolving => eprintln!("resolving"),
            Event::Unlinking { name, version } => eprintln!("  - {name} {version}"),
            Event::Fetching { name, version, n, of } => {
                eprintln!("  [{n}/{of}] downloading {name} {version}");
                if self.tty {
                    if let Ok(mut g) = self.ticker.lock() {
                        *g = Some(Ticker::start());
                    }
                }
            }
            Event::Fetched {
                name,
                version,
                n,
                of,
                bytes,
                elapsed,
            } => eprintln!(
                "  [{n}/{of}] downloaded {name} {version} ({}, {})",
                human_bytes(bytes),
                elapsed_text(elapsed)
            ),
            Event::Linking { name, version } => eprintln!("  + {name} {version}"),
            Event::ApplyingProposal(reason) => eprintln!("  fixing the manifest: {reason}"),
            Event::Adopting(dir) => eprintln!("== {}", dir.display()),
            Event::Removing(names) => eprintln!("removing {}", names.join(", ")),
            Event::Upgrading([]) => eprintln!("upgrading all packages"),
            Event::Upgrading(names) => eprintln!("upgrading {}", names.join(", ")),
        }
    }
}

fn summary(r: &Report, requested: LinkMode) -> String {
    let reused = r.linked.saturating_sub(r.fetched);
    let mut s = format!(
        "{} ready: {} package{}",
        r.env.0.display(),
        r.total,
        if r.total == 1 { "" } else { "s" }
    );
    if r.linked + r.unlinked == 0 {
        s.push_str(" (already up to date)");
    } else {
        s.push_str(&format!(" ({} downloaded, {reused} reused from the store", r.fetched));
        if r.unlinked > 0 {
            s.push_str(&format!(", {} removed", r.unlinked));
        }
        s.push(')');
    }
    if !r.modes.is_empty() && !r.modes.contains(&requested) {
        s.push_str(&format!(
            "\nnote: {} was not possible here (is the store on another filesystem?); used {} instead",
            mode_name(requested),
            r.modes.iter().map(|m| mode_name(*m)).collect::<Vec<_>>().join("/")
        ));
    }
    s
}

fn mode_name(m: LinkMode) -> &'static str {
    match m {
        LinkMode::Hardlink => "hardlinks",
        LinkMode::Symlink => "symlinks",
        LinkMode::Copy => "copies",
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let dir = cli.directory.unwrap_or_else(|| PathBuf::from("."));
    let requested: LinkMode = cli.link_mode.into();
    let opts = Options {
        lang: cli.lang,
        python: cli.python,
        link_mode: requested,
        offline: cli.offline,
        group: None,
    };
    if let Command::Run { command } = &cli.command {
        return run_command(&dir, command); // needs no store or registry
    }
    let printer = Printer::new();
    let engine = wiring::open_default(&wiring::Paths::from_env()?)?;
    let engine = if cli.auto {
        engine.with_decider(Box::new(AutoDecider))
    } else {
        engine.with_decider(Box::new(AskDecider))
    };
    let report = match cli.command {
        Command::Init => engine.init(&dir, &opts, &printer)?,
        Command::Serve { packages, group } => {
            let opts = Options {
                group: group.name(),
                ..opts
            };
            engine.serve(&dir, &packages, &opts, &printer)?
        }
        Command::Gc {
            dry_run,
            ttl_days,
            grace_hours,
        } => {
            let gc = GcOptions {
                project_ttl: days(ttl_days),
                entry_grace: Duration::from_secs(grace_hours.saturating_mul(3600)),
                dry_run,
            };
            println!("{}", gc_summary(&engine.gc(&gc)?));
            return Ok(());
        }
        Command::Adopt {
            folder,
            dry_run,
            depth,
            import_requirements,
            delete_old,
        } => {
            let a = AdoptOptions {
                dry_run,
                max_depth: depth,
                import_requirements,
                delete_old,
            };
            let entries = engine.adopt(&folder, &a, &opts, &printer)?;
            printer.stop_ticker();
            println!("{}", adopt_summary(&entries, dry_run));
            let failed = entries
                .iter()
                .filter(|e| matches!(e.outcome, AdoptOutcome::Failed { .. }))
                .count();
            if failed > 0 {
                return Err(format!("{failed} project(s) failed; their old environments were restored").into());
            }
            return Ok(());
        }
        Command::Remove { packages, group } => {
            let opts = Options {
                group: group.name(),
                ..opts
            };
            engine.remove(&dir, &packages, &opts, &printer)?
        }
        Command::Upgrade { packages } => engine.upgrade(&dir, &packages, &opts, &printer)?,
        Command::Export { output } => {
            let text: String = engine.export(&dir)?.iter().map(|l| format!("{l}\n")).collect();
            match output {
                Some(path) => std::fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))?,
                None => print!("{text}"),
            }
            return Ok(());
        }
        Command::Stats { ttl_days } => {
            println!("{}", stats_summary(&engine.list(days(ttl_days))?));
            return Ok(());
        }
        Command::Run { .. } => unreachable!("handled before the engine is opened"),
        Command::Import { file } => engine.import(&dir, &file, &opts, &printer)?,
        Command::Doctor { fix } => {
            let r = engine.doctor(fix)?;
            println!("{}", doctor_summary(&r, fix));
            if r.unresolved() > 0 {
                return Err(format!("{} problem(s) need attention", r.unresolved()).into());
            }
            return Ok(());
        }
        Command::Verify { baseline } => {
            let r = engine.verify(baseline)?;
            println!("{}", verify_summary(&r));
            if !r.damaged.is_empty() {
                return Err(format!("{} damaged entr(ies)", r.damaged.len()).into());
            }
            return Ok(());
        }
        Command::Ls { unused, ttl_days } => {
            print!("{}", ls_table(&engine.list(days(ttl_days))?, unused));
            return Ok(());
        }
    };
    println!("{}", summary(&report, requested));
    Ok(())
}

fn verify_summary(r: &VerifyReport) -> String {
    let mut s = String::new();
    for d in &r.damaged {
        let k = &d.key;
        s += &format!(
            "DAMAGED {}/{} {} ({})\n",
            k.eco.as_str(),
            k.name.as_str(),
            k.version,
            k.variant.0
        );
        for (what, files) in [
            ("changed", &d.changed),
            ("missing", &d.missing),
            ("unexpected", &d.extra),
        ] {
            for f in files.iter().take(5) {
                s += &format!("    {what}: {f}\n");
            }
            if files.len() > 5 {
                s += &format!("    ... and {} more {what}\n", files.len() - 5);
            }
        }
    }
    s += &format!("checked {} entr(ies): {} damaged", r.checked, r.damaged.len());
    if !r.unverified.is_empty() {
        s += &format!(
            ", {} without recorded hashes (run `cairn verify --baseline` to trust them as they are now)",
            r.unverified.len()
        );
    }
    if r.baselined > 0 {
        s += &format!(", {} given a baseline", r.baselined);
    }
    s
}

fn doctor_summary(r: &DoctorReport, fix: bool) -> String {
    if r.is_healthy() {
        return format!("all {} registered project(s) are healthy", r.projects_checked);
    }
    let mut s = String::new();
    for f in &r.findings {
        let (what, hint) = match &f.kind {
            FindingKind::RegistryDrift { registry, receipt } => (
                format!("registry lists {registry} package(s) but the environment has {receipt}"),
                "",
            ),
            FindingKind::EnvGone => ("environment is gone".into(), "`cairn gc` forgets it after the TTL"),
            FindingKind::StaleRecord => (
                "the environment now belongs to a different project".into(),
                "`cairn gc` forgets this record after the TTL",
            ),
            FindingKind::ReceiptUnreadable(e) => {
                (format!("receipt unreadable: {e}"), "delete .venv and run `cairn init`")
            }
            FindingKind::Dangling(n) => (format!("{n} linked file(s) are missing"), "run `cairn init` there"),
            FindingKind::MissingFromStore(k) => (
                format!("{} package(s) missing from the store", k.len()),
                "run `cairn init` there",
            ),
        };
        let status = if f.fixed {
            "fixed".to_string()
        } else if hint.is_empty() && !fix {
            "fixable with --fix".to_string()
        } else {
            hint.to_string()
        };
        s.push_str(&format!("  {}: {what}  [{status}]\n", f.project.project_dir.display()));
    }
    s.push_str(&format!(
        "{} finding(s) across {} project(s); {} unresolved",
        r.findings.len(),
        r.projects_checked,
        r.unresolved()
    ));
    s
}

fn adopt_summary(entries: &[AdoptEntry], dry_run: bool) -> String {
    if entries.is_empty() {
        return "no projects found (looked for pyproject.toml and requirements.txt)".into();
    }
    let mut s = String::from("\n");
    let (mut done, mut skipped, mut failed, mut kept_backups) = (0, 0, 0, 0);
    for e in entries {
        let line = match &e.outcome {
            AdoptOutcome::Adopted {
                total,
                fetched,
                backup,
                python,
            } => {
                done += 1;
                kept_backups += usize::from(backup.is_some());
                format!(
                    "adopted ({total} package{}, {fetched} downloaded{}{})",
                    if *total == 1 { "" } else { "s" },
                    python.as_ref().map(|p| format!(", python {p}")).unwrap_or_default(),
                    if backup.is_some() { ", old venv kept" } else { "" }
                )
            }
            AdoptOutcome::WouldAdopt {
                replaces_venv,
                from_requirements,
                python,
            } => {
                done += 1;
                format!(
                    "would adopt{}{}{}",
                    if *replaces_venv {
                        ", replacing the existing .venv"
                    } else {
                        ""
                    },
                    if *from_requirements {
                        ", importing requirements.txt"
                    } else {
                        ""
                    },
                    python.as_ref().map(|p| format!(" (python {p})")).unwrap_or_default()
                )
            }
            AdoptOutcome::AlreadyAdopted => {
                skipped += 1;
                "already on cairn".into()
            }
            AdoptOutcome::Skipped(why) => {
                skipped += 1;
                format!("skipped: {why}")
            }
            AdoptOutcome::Failed { error, restored } => {
                failed += 1;
                format!(
                    "FAILED ({}): {}",
                    if *restored {
                        "old environment restored"
                    } else {
                        "could NOT restore the old environment"
                    },
                    error
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        };
        s.push_str(&format!("  {}\n    {line}\n", e.dir.display()));
    }
    let verb = if dry_run { "would adopt" } else { "adopted" };
    s.push_str(&format!("\n{verb} {done}, skipped {skipped}, failed {failed}"));
    if kept_backups > 0 {
        s.push_str(
            "\nthe old environments are in .venv.pre-cairn; once a project works, delete it (or re-run with --delete-old next time)",
        );
    }
    s
}

/// `PATH` with the venv's `bin` first, so its `python` and installed tools win.
fn path_with(bin: &Path, old: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let rest = old.iter().flat_map(std::env::split_paths);
    std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(rest)).unwrap_or_default()
}

/// Replaces this process with `command`, run as if `.venv` were activated.
fn run_command(dir: &Path, command: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::process::CommandExt;
    let venv = std::path::absolute(dir)?.join(".venv");
    if !venv.join("pyvenv.cfg").is_file() {
        return Err(format!("no .venv in {}; run `cairn init` first", dir.display()).into());
    }
    let err = std::process::Command::new(&command[0])
        .args(&command[1..])
        .env("VIRTUAL_ENV", &venv)
        .env("PATH", path_with(&venv.join("bin"), std::env::var_os("PATH")))
        .env_remove("PYTHONHOME")
        .exec(); // only returns if it could not start
    Err(format!("cannot run `{}`: {err}", command[0]).into())
}

fn stats_summary(rows: &[EntryInfo]) -> String {
    let stored: u64 = rows.iter().map(|r| r.bytes).sum();
    let unused: u64 = rows.iter().filter(|r| r.used_by == 0).map(|r| r.bytes).sum();
    let in_use = stored - unused;
    let without_sharing: u64 = rows.iter().map(|r| r.bytes * r.used_by as u64).sum();
    let mut s = format!(
        "store:    {}, {}{}\n",
        entries(rows.len()),
        human_bytes(stored),
        if unused > 0 {
            format!(" ({} unused: `cairn gc` can reclaim it)", human_bytes(unused))
        } else {
            String::new()
        }
    );
    if without_sharing == 0 {
        s.push_str("no live project uses the store yet");
        return s;
    }
    let saved = without_sharing - in_use;
    s.push_str(&format!(
        "projects: would take {} without sharing\nsaved:    {} ({:.0}%)",
        human_bytes(without_sharing),
        human_bytes(saved),
        saved as f64 * 100.0 / without_sharing as f64
    ));
    s
}

fn entries(n: usize) -> String {
    format!("{n} entr{}", if n == 1 { "y" } else { "ies" })
}

/// Asks on the terminal. Without one (a script, CI), nothing is edited and the conflict is reported.
struct AskDecider;

impl Decider for AskDecider {
    fn decide(&self, c: &Conflict, ps: &[Proposal]) -> Decision {
        if !std::io::stdin().is_terminal() {
            eprintln!("hint: cairn can suggest a fix for this conflict; re-run with --auto to apply the first one");
            return Decision::Abort;
        }
        eprintln!("\nthe requirements conflict:\n{}\n", c.explanation);
        eprintln!("cairn can edit pyproject.toml to fix this:");
        for (i, p) in ps.iter().enumerate() {
            eprintln!("  {}. {}  ({})", i + 1, change_spec(&p.change), p.reason);
        }
        eprint!("apply which? [1-{}, anything else cancels] ", ps.len());
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return Decision::Abort;
        }
        match line.trim().parse::<usize>() {
            Ok(n) if (1..=ps.len()).contains(&n) => Decision::Apply(n - 1),
            _ => Decision::Abort,
        }
    }
}

fn days(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(86_400))
}

fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 3] = ["KB", "MB", "GB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let (mut v, mut i) = (b as f64 / 1024.0, 0);
    // 1023.95 would print as "1024.0"; show it in the next unit instead.
    while v >= 1023.95 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

fn gc_summary(r: &GcReport) -> String {
    let mut s = String::new();
    for e in &r.removed {
        s.push_str(&format!(
            "  - {} {} [{}]  {}\n",
            e.key.name.as_str(),
            e.key.version,
            e.key.variant.0,
            human_bytes(e.bytes)
        ));
    }
    for p in &r.dead_projects {
        s.push_str(&format!("  - project {} (environment gone)\n", p.project_dir.display()));
    }
    let verb = if r.dry_run { "would remove" } else { "removed" };
    if r.removed.is_empty() && r.dead_projects.is_empty() {
        s.push_str(&format!("nothing to remove ({} kept)", entries(r.kept)));
    } else {
        s.push_str(&format!(
            "{verb} {} ({}), {} dead project{}; {} kept{}",
            entries(r.removed.len()),
            human_bytes(r.reclaimed_bytes()),
            r.dead_projects.len(),
            if r.dead_projects.len() == 1 { "" } else { "s" },
            entries(r.kept),
            if r.dry_run { "  (dry run: nothing changed)" } else { "" },
        ));
    }
    s
}

fn ls_table(rows: &[EntryInfo], only_unused: bool) -> String {
    let rows: Vec<&EntryInfo> = rows.iter().filter(|r| !only_unused || r.unused).collect();
    if rows.is_empty() {
        return if only_unused {
            "no unused entries\n".into()
        } else {
            "the store is empty\n".into()
        };
    }
    let name_w = rows.iter().map(|r| r.key.name.as_str().len()).max().unwrap_or(0).max(7);
    let ver_w = rows.iter().map(|r| r.key.version.len()).max().unwrap_or(0).max(7);
    let var_w = rows.iter().map(|r| r.key.variant.0.len()).max().unwrap_or(0).max(7);
    let mut out = format!(
        "{:<name_w$}  {:<ver_w$}  {:<var_w$}  {:>9}  USED BY\n",
        "PACKAGE", "VERSION", "VARIANT", "SIZE"
    );
    for r in &rows {
        let used = if r.used_by == 0 {
            "unused".to_string()
        } else {
            format!("{} project{}", r.used_by, if r.used_by == 1 { "" } else { "s" })
        };
        out.push_str(&format!(
            "{:<name_w$}  {:<ver_w$}  {:<var_w$}  {:>9}  {used}\n",
            r.key.name.as_str(),
            r.key.version,
            r.key.variant.0,
            human_bytes(r.bytes)
        ));
    }
    let total: u64 = rows.iter().map(|r| r.bytes).sum();
    out.push_str(&format!(
        "{} entr{}, {}\n",
        rows.len(),
        if rows.len() == 1 { "y" } else { "ies" },
        human_bytes(total)
    ));
    out
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_core::{EcosystemId, PackageName, StoreKey, Variant};
    use cairn_engine::RemovedEntry;

    fn key(name: &str) -> StoreKey {
        StoreKey {
            eco: EcosystemId::new("python"),
            name: PackageName::from_normalized(name.into()),
            version: "1.0".into(),
            variant: Variant("py3-none-any".into()),
        }
    }

    #[test]
    fn sizes_use_the_unit_they_round_to() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1_048_575), "1.0 MB", "not 1024.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn stats_count_what_sharing_saves() {
        let row = |name, bytes, used_by| EntryInfo {
            key: key(name),
            bytes,
            used_by,
            unused: used_by == 0,
        };
        let s = stats_summary(&[row("six", 1000, 4), row("idna", 3000, 1), row("old", 500, 0)]);
        // stored 4500 (500 unused); without sharing 4*1000 + 3000 = 7000; saved 7000 - 4000 = 3000 (43%)
        assert!(s.contains("3 entries, 4.4 KB (500 B unused"), "{s}");
        assert!(
            s.contains("would take 6.8 KB") && s.contains("saved:    2.9 KB (43%)"),
            "{s}"
        );
        assert!(stats_summary(&[row("old", 10, 0)]).contains("no live project uses the store yet"));
        assert!(stats_summary(&[]).contains("0 entries, 0 B"));
    }

    #[test]
    fn the_venv_comes_first_on_path() {
        let p = path_with(Path::new("/v/bin"), Some("/usr/bin:/bin".into()));
        let parts: Vec<_> = std::env::split_paths(&p).collect();
        assert_eq!(
            parts,
            [
                PathBuf::from("/v/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin")
            ]
        );
        assert_eq!(path_with(Path::new("/v/bin"), None), "/v/bin");
    }

    #[test]
    fn the_redrawn_spinner_line_fits_even_a_very_narrow_terminal() {
        for secs in [0, 59, 61, 3599, 36_000] {
            let line = spinner_line(7, Duration::from_secs(secs));
            assert!(line.chars().count() <= 14, "{line:?} would wrap a narrow terminal");
        }
    }

    #[test]
    fn elapsed_time_switches_to_minutes() {
        assert_eq!(elapsed_text(Duration::from_secs(59)), "59s");
        assert_eq!(elapsed_text(Duration::from_secs(61)), "1m01s");
    }

    #[test]
    fn ls_shows_usage_and_filters_to_unused() {
        let rows = [
            EntryInfo {
                key: key("six"),
                bytes: 2048,
                used_by: 2,
                unused: false,
            },
            EntryInfo {
                key: key("idna"),
                bytes: 1024,
                used_by: 0,
                unused: true,
            },
        ];
        let all = ls_table(&rows, false);
        assert!(
            all.contains("2 projects") && all.contains("unused") && all.contains("2 entries, 3.0 KB"),
            "{all}"
        );
        let only = ls_table(&rows, true);
        assert!(
            only.contains("idna") && !only.contains("six") && only.contains("1 entry, 1.0 KB"),
            "{only}"
        );
        assert_eq!(ls_table(&rows[..1], true), "no unused entries\n");
        assert_eq!(ls_table(&[], false), "the store is empty\n");
    }

    #[test]
    fn gc_summary_says_what_would_or_did_happen() {
        let removed = vec![RemovedEntry {
            key: key("idna"),
            bytes: 1024,
        }];
        let dry = gc_summary(&GcReport {
            dry_run: true,
            dead_projects: vec![],
            removed: removed.clone(),
            kept: 3,
        });
        assert!(
            dry.contains("would remove 1 entry (1.0 KB)") && dry.contains("3 entries kept") && dry.contains("dry run"),
            "{dry}"
        );
        let real = gc_summary(&GcReport {
            dry_run: false,
            dead_projects: vec![],
            removed,
            kept: 1,
        });
        assert!(real.contains("removed 1 entry") && !real.contains("dry run"), "{real}");
        let none = gc_summary(&GcReport {
            dry_run: false,
            dead_projects: vec![],
            removed: vec![],
            kept: 1,
        });
        assert_eq!(none, "nothing to remove (1 entry kept)");
    }

    #[test]
    fn adopt_summary_counts_each_outcome_and_names_the_failures_state() {
        let entry = |outcome| AdoptEntry {
            dir: PathBuf::from("/p"),
            outcome,
        };
        let s = adopt_summary(
            &[
                entry(AdoptOutcome::Adopted {
                    total: 2,
                    fetched: 1,
                    backup: Some(PathBuf::from("/p/.venv.pre-cairn")),
                    python: None,
                }),
                entry(AdoptOutcome::AlreadyAdopted),
                entry(AdoptOutcome::Failed {
                    error: "boom\nmore".into(),
                    restored: true,
                }),
            ],
            false,
        );
        assert!(s.contains("adopted 1, skipped 1, failed 1"), "{s}");
        assert!(s.contains("FAILED (old environment restored): boom more"), "{s}");
        assert!(
            s.contains(".venv.pre-cairn"),
            "tells the user about the kept backups:\n{s}"
        );
        assert_eq!(
            adopt_summary(&[], false),
            "no projects found (looked for pyproject.toml and requirements.txt)"
        );
    }
}
