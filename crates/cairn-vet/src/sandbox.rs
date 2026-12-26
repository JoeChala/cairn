//! Runs a package's import inside a throwaway sandbox and reads what it tried to do.
//!
//! The sandbox is `bwrap` (bubblewrap) with every namespace unshared, so there is no network, no host
//! processes, and a root made of only `/usr`, a fake home and the package. `strace` runs *outside* it and
//! records file opens, program starts and connection attempts, so nothing inside can tamper with the record.
//! The fake home holds decoy credentials; reading one is the strongest evidence this module produces.
//!
//! What a run cannot show: malware that waits, checks where it runs, or only acts when a function is called.
//! A quiet run therefore proves nothing about safety.
//!
//! A seccomp filter (see [`crate::seccomp`]) blocks the calls that would widen the attack on the shared kernel or
//! hide work from the trace, and user namespaces are disabled inside. Attempts are traced and reported.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{Finding, Severity};

/// Where the fake home appears inside the sandbox.
/// Address-space cap for the whole sandbox (8 GiB). Generous on purpose: numpy and friends reserve far more address
/// space than they use, and a cap that breaks them would teach people to ignore the report.
const MEMORY_LIMIT_KIB: u64 = 8 * 1024 * 1024;
const HOME: &str = "/home/user";
/// Decoy credential files, relative to the fake home.
const DECOYS: &[&str] = &[
    ".ssh/id_rsa",
    ".aws/credentials",
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".config/gcloud/credentials.db",
];
/// A DNS server address that exists only in the sandbox's `resolv.conf` (TEST-NET-1, never routed).
const DNS: &str = "192.0.2.53";
const TIMEOUT: Duration = Duration::from_secs(30);
const LAUNCHER: &str = "import site, sys, importlib\nsite.addsitedir('/pkg')\nfor m in sys.argv[1:]:\n    try:\n        importlib.import_module(m)\n    except BaseException as e:\n        print('cairn-import-failed', m, type(e).__name__, file=sys.stderr)\n";

pub struct Run<'a> {
    /// The interpreter to run (a real path).
    pub python: &'a Path,
    /// Folder holding the package and its dependencies, unpacked like a `site-packages`.
    pub package_dir: &'a Path,
    /// Top-level modules to import.
    pub modules: &'a [String],
    /// An empty folder the run may use; the caller deletes it.
    pub scratch: &'a Path,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub findings: Vec<Finding>,
    pub timed_out: bool,
    /// Modules that raised while importing (usually a missing optional dependency).
    pub import_failures: Vec<String>,
    pub lines_traced: usize,
    /// Was the seccomp filter applied? `false` on a CPU the filter has no numbers for.
    pub filtered: bool,
}

/// Is a sandbox possible here? `Err` carries what to tell the user.
pub fn preflight() -> Result<(), String> {
    for tool in ["bwrap", "strace"] {
        if which(tool).is_none() {
            return Err(format!(
                "`{tool}` is not installed; `cairn vet --run` needs bubblewrap and strace (Debian/Ubuntu: apt install bubblewrap strace)"
            ));
        }
    }
    let out = Command::new("bwrap")
        .args(base_args())
        .arg("/usr/bin/true")
        .output()
        .map_err(|e| format!("could not run bwrap: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let blocked = ["uid map", "Operation not permitted", "Permission denied", "namespace"]
        .iter()
        .any(|k| err.contains(k));
    Err(if blocked {
        format!(
            "bwrap could not start a sandbox: {}\n\
             On Ubuntu 24.04 and later, AppArmor stops ordinary programs from making user namespaces. Allow it for \
             bwrap only, as root, with a file /etc/apparmor.d/bwrap:\n\n\
             \x20   abi <abi/4.0>,\n    include <tunables/global>\n    profile bwrap /usr/bin/bwrap flags=(unconfined) {{\n        userns,\n    }}\n\n\
             then run `sudo apparmor_parser -r /etc/apparmor.d/bwrap`. cairn does not change your system; this is an example \
             to check against your distribution's documentation.",
            err.trim()
        )
    } else {
        format!("bwrap could not start a sandbox: {}", err.trim())
    })
}

/// The part of the bwrap command line that does not depend on the run: no network or processes shared, a
/// root of `/usr` only, an empty environment.
fn base_args() -> Vec<OsString> {
    let mut a: Vec<OsString> = [
        "--unshare-all",
        "--unshare-user",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ]
    .iter()
    .map(Into::into)
    .collect();
    for (k, v) in [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", HOME),
        ("LANG", "C.UTF-8"),
        ("PYTHONDONTWRITEBYTECODE", "1"),
    ] {
        a.extend(["--setenv".into(), k.into(), v.into()]);
    }
    a.extend(
        [
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
        ]
        .map(OsString::from),
    );
    if Path::new("/usr/lib64").exists() {
        a.extend(["--symlink", "usr/lib64", "/lib64"].map(OsString::from));
    }
    a.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"].map(OsString::from));
    // No user namespaces inside the sandbox: they are how a process gets capabilities to reach more of the kernel.
    a.push("--disable-userns".into());
    a
}

pub fn run(r: &Run) -> Result<Outcome, String> {
    let io = |what: &str, e: std::io::Error| format!("{what}: {e}");
    let home = r.scratch.join("home");
    for rel in DECOYS {
        let p = home.join(rel);
        fs::create_dir_all(p.parent().expect("decoys are in folders")).map_err(|e| io("create decoy folder", e))?;
        fs::write(&p, "cairn-decoy-credential-not-real\n").map_err(|e| io("write decoy", e))?;
    }
    let resolv = r.scratch.join("resolv.conf");
    fs::write(&resolv, format!("nameserver {DNS}\n")).map_err(|e| io("write resolv.conf", e))?;
    let (trace, errors) = (r.scratch.join("trace.txt"), r.scratch.join("stderr.txt"));

    // The filter reaches bwrap as file descriptor 3. Rust cannot hand a child an extra descriptor without `unsafe`,
    // so a tiny `sh` opens it and executes strace; the arguments pass as arguments, never as shell text. The same
    // shell caps the address space of everything below it, so a package cannot eat the machine's memory.
    let filter = crate::seccomp::filter();
    let filter_path = r.scratch.join("seccomp.bpf");
    if let Some(bytes) = &filter {
        fs::write(&filter_path, bytes).map_err(|e| io("write seccomp filter", e))?;
    }
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        &format!("ulimit -v {MEMORY_LIMIT_KIB} 2>/dev/null; [ -z \"$1\" ] || exec 3<\"$1\"; shift; exec \"$@\""),
        "sh",
    ])
    .arg(if filter.is_some() {
        filter_path.as_os_str()
    } else {
        "".as_ref()
    })
    .arg("strace");
    let calls = format!(
        "trace=openat,open,execve,connect,sendto,sendmsg,{}",
        crate::seccomp::denied_names().collect::<Vec<_>>().join(",")
    );
    cmd.args(["-f", "-qq", "-s", "256", "-e"])
        .arg(calls)
        .arg("-o")
        .arg(&trace)
        .arg("bwrap")
        .args(if filter.is_some() {
            vec!["--seccomp", "3"]
        } else {
            Vec::new()
        })
        .args(base_args())
        .args(["--ro-bind"])
        .args([&home, Path::new(HOME)])
        .arg("--ro-bind")
        .args([resolv.as_path(), Path::new("/etc/resolv.conf")])
        .arg("--ro-bind")
        .args([r.package_dir, Path::new("/pkg")]);
    // An interpreter outside /usr (a uv-managed Python, say) is made visible read-only at its own path.
    if !r.python.starts_with("/usr") {
        if let Some(prefix) = r.python.parent().and_then(Path::parent) {
            cmd.arg("--ro-bind").args([prefix, prefix]);
        }
    }
    cmd.args(["--chdir", "/tmp"])
        .arg(r.python)
        .args(["-c", LAUNCHER])
        .args(r.modules)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::File::create(&errors).map_err(|e| io("create stderr file", e))?,
        ));
    let mut child = cmd.spawn().map_err(|e| io("start strace", e))?;
    let start = Instant::now();
    let mut timed_out = false;
    loop {
        if child.try_wait().map_err(|e| io("wait", e))?.is_some() {
            break;
        }
        if start.elapsed() > TIMEOUT {
            timed_out = true;
            let _ = child.kill(); // strace dies, and bwrap's --die-with-parent takes the sandbox with it
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let text = fs::read(&trace)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let stderr = fs::read_to_string(&errors).unwrap_or_default();
    let python = r.python.to_string_lossy();
    // A sandbox that never started the interpreter saw nothing, which must not look like a clean run.
    if !timed_out && !interpreter_started(&text, &python) {
        return Err(format!(
            "the sandbox did not start the interpreter, so nothing was checked:\n{}",
            stderr.trim()
        ));
    }
    let mut findings = analyse_trace(&text, &python);
    if timed_out {
        findings.push(Finding {
            severity: Severity::Review,
            rule: "sandbox-timeout",
            file: String::new(),
            detail: format!("still running after {} seconds and was stopped", TIMEOUT.as_secs()),
        });
    }
    Ok(Outcome {
        findings,
        timed_out,
        import_failures: stderr
            .lines()
            .filter_map(|l| l.strip_prefix("cairn-import-failed "))
            .map(str::to_owned)
            .collect(),
        lines_traced: text.lines().count(),
        filtered: filter.is_some(),
    })
}

/// Did the traced sandbox get as far as starting the interpreter?
fn interpreter_started(trace: &str, python: &str) -> bool {
    trace.lines().any(|l| {
        let call = l.split_once(' ').map_or(l, |(_, rest)| rest);
        !call.contains("= -1 ") && call.strip_prefix("execve(").and_then(quoted) == Some(python)
    })
}

/// Reads an `strace -f` log. Pure, so it is tested with sample lines. `python` is the interpreter's own path,
/// which is not worth reporting as a started program.
pub fn analyse_trace(trace: &str, python: &str) -> Vec<Finding> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |severity, rule: &'static str, detail: String| {
        if seen.insert((rule, detail.clone())) {
            out.push(Finding {
                severity,
                rule,
                file: String::new(),
                detail,
            });
        }
    };
    // Everything before the interpreter starts is bwrap setting up the sandbox, not the package.
    let mut started = false;
    for line in trace.lines() {
        // "12345 openat(...) = 3": drop the process id.
        let call = line.split_once(' ').map_or(line, |(_, rest)| rest);
        let ok = !call.contains("= -1 ");
        if !started {
            started = ok && call.strip_prefix("execve(").and_then(quoted) == Some(python);
            continue;
        }
        if let Some(rest) = call.strip_prefix("execve(") {
            let Some(exe) = quoted(rest) else { continue };
            if !ok || exe == python || exe.starts_with("/usr/bin/python") {
                continue;
            }
            let name = exe.rsplit('/').next().unwrap_or(exe);
            let tool = [
                "curl",
                "wget",
                "nc",
                "ncat",
                "netcat",
                "socat",
                "ssh",
                "scp",
                "powershell",
                "pwsh",
            ];
            let sev = if tool.contains(&name) {
                Severity::High
            } else {
                Severity::Review
            };
            add(sev, "sandbox-exec", format!("starts {exe}"));
        } else if let Some(rest) = call.strip_prefix("openat(").or_else(|| call.strip_prefix("open(")) {
            let Some(path) = quoted(rest) else { continue };
            let writes = ["O_WRONLY", "O_RDWR", "O_CREAT"].iter().any(|f| call.contains(f));
            if let Some(rel) = path.strip_prefix(HOME).and_then(|p| p.strip_prefix('/')) {
                if ok && DECOYS.contains(&rel) && !writes {
                    add(
                        Severity::High,
                        "sandbox-secret",
                        format!("read the decoy credential file ~/{rel}"),
                    );
                } else if ok && call.contains("O_DIRECTORY") && matches!(rel, ".ssh" | ".aws" | ".config/gcloud") {
                    add(
                        Severity::Review,
                        "sandbox-secret",
                        format!("listed the credential folder ~/{rel}"),
                    );
                }
            }
            if writes
                && !["/tmp", "/dev", "/proc"]
                    .iter()
                    .any(|p| path == *p || path.starts_with(&format!("{p}/")))
            {
                add(Severity::Review, "sandbox-write", format!("tried to write {path}"));
            }
            if path.starts_with("/proc/") && path.ends_with("/environ") {
                add(
                    Severity::Review,
                    "sandbox-env",
                    format!("read {path}, the environment of a process"),
                );
            }
        } else if let Some(name) = blocked(call) {
            // io_uring is how a program hides file and network work from a tracer; the rest are escape tools.
            let sev = if name.starts_with("io_uring") {
                Severity::Review
            } else {
                Severity::High
            };
            add(
                sev,
                "sandbox-blocked",
                format!("tried the system call {name}, which the sandbox refuses"),
            );
        } else if call.starts_with("connect(") || call.starts_with("sendto(") || call.starts_with("sendmsg(") {
            let Some(addr) = inet_addr(call) else { continue };
            let (ip, port) = addr;
            if ip == "127.0.0.1" || ip == "::1" {
                continue;
            }
            if ip == DNS && port == 53 {
                add(
                    Severity::High,
                    "sandbox-network",
                    "tried to look up a hostname (the sandbox has no network, so the name is not visible)".into(),
                );
            } else {
                add(
                    Severity::High,
                    "sandbox-network",
                    format!("tried to connect to {ip}:{port}"),
                );
            }
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));
    out
}

/// The name of a denied system call that the filter refused, from a line like `ptrace(...) = -1 EPERM (...)`.
fn blocked(call: &str) -> Option<&str> {
    let name = &call[..call.find('(')?];
    (call.contains("= -1 EPERM") && crate::seccomp::denied_names().any(|d| d == name)).then_some(name)
}

/// The first double-quoted string in `s`.
fn quoted(s: &str) -> Option<&str> {
    let start = s.find('"')? + 1;
    let len = s[start..].find('"')?;
    Some(&s[start..start + len])
}

/// `(address, port)` of an IPv4 or IPv6 socket address in a strace line.
fn inet_addr(call: &str) -> Option<(String, u16)> {
    let port = |s: &str| -> Option<u16> {
        let rest = &s[s.find("htons(")? + 6..];
        rest[..rest.find(')')?].parse().ok()
    };
    if call.contains("sa_family=AF_INET6") {
        let ip = quoted(&call[call.find("inet_pton(AF_INET6,")?..])?;
        Some((ip.to_string(), port(call)?))
    } else if call.contains("sa_family=AF_INET,") {
        let ip = quoted(&call[call.find("inet_addr(")?..])?;
        Some((ip.to_string(), port(call)?))
    } else {
        None
    }
}

/// Top-level module names a wheel provides: `top_level.txt`, else the first folder or file name of its
/// `RECORD`. Only names that can be imported are returned.
pub fn top_level_modules(site: &Path, dist_info: &str) -> Vec<String> {
    let dir = site.join(dist_info);
    let mut names: BTreeSet<String> = fs::read_to_string(dir.join("top_level.txt"))
        .map(|t| t.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();
    if names.is_empty() {
        if let Ok(record) = fs::read_to_string(dir.join("RECORD")) {
            for l in record.lines() {
                let path = l.split(',').next().unwrap_or("");
                let first = path.split('/').next().unwrap_or("");
                let first = first.strip_suffix(".py").unwrap_or(first);
                if !path.contains(".dist-info") && !path.starts_with("..") && !path.starts_with("bin/") {
                    names.insert(first.to_string());
                }
            }
        }
    }
    names
        .into_iter()
        .filter(|n| {
            !n.is_empty()
                && n.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !n.starts_with(|c: char| c.is_ascii_digit())
        })
        .collect()
}

fn which(tool: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .map(|d| Path::new(d).join(tool))
        .find(|p| p.is_file())
}

/// A real path for the interpreter named by `request` (a path, a command name, or `None` for `python3`).
pub fn find_python(request: Option<&str>) -> Option<PathBuf> {
    let name = request
        .filter(|r| !r.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .unwrap_or("python3");
    let p = if name.contains('/') {
        PathBuf::from(name)
    } else {
        which(name)?
    };
    fs::canonicalize(p).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = r#"274757 execve("/usr/bin/bwrap", ["bwrap", "--unshare-all"], 0x7ffd /* 103 vars */) = 0
274758 openat(AT_FDCWD, "/proc/self/uid_map", O_WRONLY) = 5
274758 connect(9, {sa_family=AF_INET, sin_port=htons(9), sin_addr=inet_addr("9.9.9.9")}, 16) = 0
274761 execve("/usr/bin/python3", ["/usr/bin/python3", "-c", "x"], 0x1 /* 5 vars */) = 0
274761 openat(AT_FDCWD, "/home/user/.ssh/id_rsa", O_RDONLY|O_CLOEXEC) = 3
274761 openat(AT_FDCWD, "/home/user/.aws", O_RDONLY|O_NONBLOCK|O_CLOEXEC|O_DIRECTORY) = 4
274761 openat(AT_FDCWD, "/home/user/.bashrc", O_WRONLY|O_CREAT|O_APPEND|O_CLOEXEC, 0666) = -1 EROFS (Read-only file system)
274761 openat(AT_FDCWD, "/tmp/scratch.txt", O_WRONLY|O_CREAT|O_CLOEXEC, 0666) = 5
274761 openat(AT_FDCWD, "/proc/1/environ", O_RDONLY|O_CLOEXEC) = 6
274761 connect(3, {sa_family=AF_INET, sin_port=htons(80), sin_addr=inet_addr("1.2.3.4")}, 16) = -1 ENETUNREACH (Network is unreachable)
274761 connect(3, {sa_family=AF_UNIX, sun_path="/var/run/nscd/socket"}, 110) = -1 ENOENT (No such file or directory)
274761 connect(3, {sa_family=AF_INET, sin_port=htons(53), sin_addr=inet_addr("192.0.2.53")}, 16) = -1 ENETUNREACH (Network is unreachable)
274761 connect(4, {sa_family=AF_INET6, sin6_port=htons(443), sin6_flowinfo=htonl(0), inet_pton(AF_INET6, "2001:db8::1", &sin6_addr), sin6_scope_id=0}, 28) = -1 ENETUNREACH (Network is unreachable)
274761 connect(5, {sa_family=AF_INET, sin_port=htons(8000), sin_addr=inet_addr("127.0.0.1")}, 16) = -1 ENETUNREACH (Network is unreachable)
274761 io_uring_setup(8, {flags=0}) = -1 EPERM (Operation not permitted)
274761 ptrace(PTRACE_TRACEME) = -1 EPERM (Operation not permitted)
274761 bpf(BPF_PROG_LOAD, {}, 8) = 3
274762 execve("/usr/bin/curl", ["/usr/bin/curl", "-s", "http://example.com"], 0x1bcf40e0 /* 5 vars */) = 0
274763 execve("/usr/bin/uname", ["uname"], 0x1 /* 5 vars */) = 0
274764 execve("/usr/bin/missing", ["missing"], 0x1 /* 5 vars */) = -1 ENOENT (No such file or directory)
"#;

    fn got(f: &[Finding]) -> Vec<(Severity, &str, &str)> {
        f.iter().map(|f| (f.severity, f.rule, f.detail.as_str())).collect()
    }

    #[test]
    fn a_trace_is_turned_into_findings_worst_first_without_noise() {
        let f = analyse_trace(TRACE, "/usr/bin/python3");
        let g = got(&f);
        assert!(
            g.contains(&(
                Severity::High,
                "sandbox-secret",
                "read the decoy credential file ~/.ssh/id_rsa"
            )),
            "{g:?}"
        );
        assert!(
            g.contains(&(
                Severity::Review,
                "sandbox-secret",
                "listed the credential folder ~/.aws"
            )),
            "{g:?}"
        );
        assert!(
            g.contains(&(Severity::Review, "sandbox-write", "tried to write /home/user/.bashrc")),
            "{g:?}"
        );
        assert!(
            g.contains(&(
                Severity::Review,
                "sandbox-env",
                "read /proc/1/environ, the environment of a process"
            )),
            "{g:?}"
        );
        assert!(
            g.contains(&(Severity::High, "sandbox-network", "tried to connect to 1.2.3.4:80")),
            "{g:?}"
        );
        assert!(
            g.contains(&(Severity::High, "sandbox-network", "tried to connect to 2001:db8::1:443")),
            "{g:?}"
        );
        assert!(
            g.iter()
                .any(|(s, r, d)| *s == Severity::High && *r == "sandbox-network" && d.contains("look up a hostname")),
            "{g:?}"
        );
        assert!(
            g.contains(&(Severity::High, "sandbox-exec", "starts /usr/bin/curl")),
            "{g:?}"
        );
        assert!(
            g.iter().any(|(s, r, d)| *s == Severity::Review
                && *r == "sandbox-blocked"
                && d.contains("system call io_uring_setup")),
            "{g:?}"
        );
        assert!(
            g.iter()
                .any(|(s, r, d)| *s == Severity::High && *r == "sandbox-blocked" && d.contains("system call ptrace")),
            "{g:?}"
        );
        assert!(
            !g.iter().any(|(_, _, d)| d.contains("bpf")),
            "a call that was not refused is not reported: {g:?}"
        );
        assert!(
            g.contains(&(Severity::Review, "sandbox-exec", "starts /usr/bin/uname")),
            "{g:?}"
        );
        let text = format!("{g:?}");
        for noise in [
            "uid_map",
            "9.9.9.9",
            "bwrap",
            "nscd",
            "127.0.0.1",
            "/tmp/scratch",
            "missing",
            "/usr/bin/python3",
        ] {
            assert!(!text.contains(noise), "{noise} is not a finding: {text}");
        }
        assert_eq!(f[0].severity, Severity::High, "worst first");
    }

    #[test]
    fn a_trace_without_the_interpreter_starting_means_the_sandbox_did_not_run() {
        assert!(interpreter_started(TRACE, "/usr/bin/python3"));
        assert!(!interpreter_started(
            "1 execve(\"/usr/bin/bwrap\", [], 0) = 0\n",
            "/usr/bin/python3"
        ));
        assert!(!interpreter_started("", "/usr/bin/python3"));
    }

    #[test]
    fn an_empty_trace_has_no_findings_and_repeats_are_reported_once() {
        assert!(analyse_trace("", "/usr/bin/python3").is_empty());
        let after = TRACE.split_once("274761 execve(\"/usr/bin/python3\"").unwrap().1;
        let twice = format!("{TRACE}274761 execve(\"/usr/bin/python3\"{after}");
        assert_eq!(
            analyse_trace(&twice, "/usr/bin/python3").len(),
            analyse_trace(TRACE, "/usr/bin/python3").len()
        );
    }

    #[test]
    fn modules_come_from_top_level_or_the_record() {
        let d = std::env::temp_dir().join(format!("cairn-vet-mods-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("a-1.dist-info")).unwrap();
        fs::create_dir_all(d.join("b-1.dist-info")).unwrap();
        fs::write(d.join("a-1.dist-info/top_level.txt"), "alpha\nalpha_ext\n").unwrap();
        fs::write(
            d.join("b-1.dist-info/RECORD"),
            "beta/__init__.py,sha256=x,1\nsolo.py,sha256=y,2\nb-1.dist-info/METADATA,,\n../../bin/tool,,\nbin/tool,,\n",
        )
        .unwrap();
        assert_eq!(top_level_modules(&d, "a-1.dist-info"), vec!["alpha", "alpha_ext"]);
        assert_eq!(top_level_modules(&d, "b-1.dist-info"), vec!["beta", "solo"]);
        let _ = fs::remove_dir_all(&d);
    }
}
