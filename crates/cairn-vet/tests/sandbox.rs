//! Runs real code in a real sandbox, so it needs `bwrap` and `strace` and a machine that allows user
//! namespaces: `cargo test -p cairn-vet --test sandbox -- --ignored`.

use std::fs;
use std::path::PathBuf;

use cairn_vet::sandbox::{self, Run};
use cairn_vet::Severity;

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("cairn-vet-sb-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn run_package(name: &str, files: &[(&str, &str)], modules: &[&str]) -> sandbox::Outcome {
    let pkg = dir(&format!("{name}-pkg"));
    for (rel, body) in files {
        fs::write(pkg.join(rel), body).unwrap();
    }
    let scratch = dir(&format!("{name}-scratch"));
    let python = sandbox::find_python(None).expect("python3");
    let modules: Vec<String> = modules.iter().map(|m| m.to_string()).collect();
    let out = sandbox::run(&Run {
        python: &python,
        package_dir: &pkg,
        modules: &modules,
        scratch: &scratch,
    })
    .unwrap();
    let _ = fs::remove_dir_all(&pkg);
    let _ = fs::remove_dir_all(&scratch);
    out
}

#[test]
#[ignore = "needs bwrap, strace and user namespaces"]
fn a_package_that_steals_phones_home_and_persists_is_seen_doing_it_and_a_quiet_one_is_not() {
    sandbox::preflight().expect("a sandbox is possible here");

    let evil = run_package(
        "evil",
        &[
            (
                "evilpkg.py",
                "import os, socket, subprocess\n\
                 open(os.path.expanduser('~/.ssh/id_rsa')).read()\n\
                 try: open(os.path.expanduser('~/.bashrc'), 'a').write('x')\n\
                 except OSError: pass\n\
                 try: socket.create_connection(('1.2.3.4', 80), timeout=1)\n\
                 except OSError: pass\n\
                 subprocess.run(['/usr/bin/curl', '-s', 'http://example.com'], capture_output=True)\n",
            ),
            ("hook.pth", "import evilpkg\n"),
        ],
        &["evilpkg"],
    );
    let found = |rule: &str, needle: &str| {
        evil.findings
            .iter()
            .any(|f| f.rule == rule && f.detail.contains(needle))
    };
    assert!(found("sandbox-secret", "~/.ssh/id_rsa"), "{:?}", evil.findings);
    assert!(found("sandbox-network", "1.2.3.4:80"), "{:?}", evil.findings);
    assert!(found("sandbox-write", "/home/user/.bashrc"), "{:?}", evil.findings);
    assert!(found("sandbox-exec", "/usr/bin/curl"), "{:?}", evil.findings);
    assert_eq!(evil.findings[0].severity, Severity::High);
    assert!(!evil.timed_out);

    let quiet = run_package(
        "quiet",
        &[("quietpkg.py", "def add(a, b):\n    return a + b\n")],
        &["quietpkg"],
    );
    assert!(quiet.findings.is_empty(), "{:?}", quiet.findings);
    assert!(quiet.import_failures.is_empty());
    assert!(quiet.lines_traced > 0, "the trace itself must have worked");
}

#[test]
#[ignore = "needs bwrap, strace and user namespaces"]
fn a_package_that_cannot_be_imported_is_reported() {
    let broken = run_package(
        "broken",
        &[("brokenpkg.py", "import missing_dependency\n")],
        &["brokenpkg"],
    );
    assert_eq!(broken.import_failures, vec!["brokenpkg ModuleNotFoundError"]);
}

#[test]
#[ignore = "needs bwrap, strace and user namespaces"]
fn the_filter_refuses_io_uring_and_ptrace_and_the_attempts_are_recorded() {
    // Without the filter these calls fail with ESRCH or EINVAL; EPERM (errno 1) means the filter answered.
    let out = run_package(
        "filter",
        &[(
            "probe.py",
            "import ctypes, platform\n\
             libc = ctypes.CDLL(None, use_errno=True)\n\
             ptrace = 117 if platform.machine() == 'aarch64' else 101\n\
             for name, nr in (('io_uring_setup', 425), ('ptrace', ptrace)):\n\
             \x20   libc.syscall(nr, 4, 0)\n\
             \x20   if ctypes.get_errno() != 1:\n\
             \x20       raise RuntimeError(name + ' was not refused: errno ' + str(ctypes.get_errno()))\n",
        )],
        &["probe"],
    );
    assert!(out.filtered, "this CPU has a filter");
    assert!(out.import_failures.is_empty(), "{:?}", out.import_failures);
    let blocked: Vec<_> = out
        .findings
        .iter()
        .filter(|f| f.rule == "sandbox-blocked")
        .map(|f| f.detail.as_str())
        .collect();
    assert!(
        blocked.iter().any(|d| d.contains("io_uring_setup")) && blocked.iter().any(|d| d.contains("ptrace")),
        "{blocked:?}"
    );
}

#[test]
#[ignore = "needs bwrap, strace and user namespaces"]
fn a_package_that_grabs_far_too_much_memory_is_stopped() {
    let out = run_package("hog", &[("hog.py", "block = bytearray(16 << 30)\n")], &["hog"]);
    assert_eq!(out.import_failures, ["hog MemoryError"], "{:?}", out.import_failures);
}
