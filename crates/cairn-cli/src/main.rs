//! The `cairn` command line.
//!
//! ```text
//! cairn init                    set up .venv for the pyproject.toml in this folder
//! cairn serve requests flask    create the project if needed, add the packages, set up .venv
//! ```

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use cairn_core::{Conflict, Decider, Decision, LinkMode, Proposal};
use cairn_engine::{
    change_spec, AutoDecider, DoctorReport, Engine, EntryInfo, Event, FindingKind, GcOptions, GcReport, Options, Paths,
    Report, Reporter,
};
use clap::{Parser, Subcommand, ValueEnum};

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
    /// Check the registry against the environments on disk and report problems.
    Doctor {
        /// Repair what is safe to repair (registry rows); everything else is only reported.
        #[arg(long)]
        fix: bool,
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
struct Printer;

impl Reporter for Printer {
    fn event(&self, e: Event<'_>) {
        match e {
            Event::CreatedManifest(p) => eprintln!("created {}", p.display()),
            Event::Adding(specs) => eprintln!("adding {}", specs.join(", ")),
            Event::CreatedEnv(p) => eprintln!("created {}", p.display()),
            Event::Resolving => eprintln!("resolving"),
            Event::Unlinking { name, version } => eprintln!("  - {name} {version}"),
            Event::Fetching { name, version } => eprintln!("  downloading {name} {version}"),
            Event::Linking { name, version } => eprintln!("  + {name} {version}"),
            Event::ApplyingProposal(reason) => eprintln!("  fixing the manifest: {reason}"),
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
    };
    let engine = Engine::open_default(&Paths::from_env()?)?;
    let engine = if cli.auto {
        engine.with_decider(Box::new(AutoDecider))
    } else {
        engine.with_decider(Box::new(AskDecider))
    };
    let report = match cli.command {
        Command::Init => engine.init(&dir, &opts, &Printer)?,
        Command::Serve { packages } => engine.serve(&dir, &packages, &opts, &Printer)?,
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
        Command::Import { file } => engine.import(&dir, &file, &opts, &Printer)?,
        Command::Doctor { fix } => {
            let r = engine.doctor(fix)?;
            println!("{}", doctor_summary(&r, fix));
            if r.unresolved() > 0 {
                return Err(format!("{} problem(s) need attention", r.unresolved()).into());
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
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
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
