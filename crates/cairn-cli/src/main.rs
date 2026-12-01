//! The `cairn` command line.
//!
//! ```text
//! cairn init                    set up .venv for the pyproject.toml in this folder
//! cairn serve requests flask    create the project if needed, add the packages, set up .venv
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use cairn_core::LinkMode;
use cairn_engine::{Engine, Event, Options, Paths, Report, Reporter};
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
    let report = match cli.command {
        Command::Init => engine.init(&dir, &opts, &Printer)?,
        Command::Serve { packages } => engine.serve(&dir, &packages, &opts, &Printer)?,
    };
    println!("{}", summary(&report, requested));
    Ok(())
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
