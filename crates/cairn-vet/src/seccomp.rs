//! A seccomp filter for the sandbox, built by hand so cairn needs no extra library.
//!
//! It is a deny list: the listed system calls fail with `EPERM`, everything else runs. The list is what a
//! package has no reason to call at import time and what widens the attack surface of the shared kernel or hides
//! activity from the trace: `io_uring` (file and network work that `strace` cannot see), `ptrace`, `bpf`,
//! `mount`, kernel modules, the kernel key ring, `userfaultfd` and `perf_event_open`. Calls from the 32-bit and
//! x32 ABIs are refused outright, because the list is written in 64-bit numbers.
//!
//! A deny list is weaker than an allow list: a dangerous call nobody thought of still works. It is a second
//! layer behind the namespaces, not a replacement for them.
//!
//! The program is classic BPF in the `struct sock_filter` layout that `bwrap --seccomp FD` reads.

/// `(name, x86_64 number, aarch64 number)`.
const DENIED: &[(&str, u32, u32)] = &[
    ("io_uring_setup", 425, 425),
    ("io_uring_enter", 426, 426),
    ("io_uring_register", 427, 427),
    ("ptrace", 101, 117),
    ("process_vm_readv", 310, 270),
    ("process_vm_writev", 311, 271),
    ("bpf", 321, 280),
    ("userfaultfd", 323, 282),
    ("perf_event_open", 298, 241),
    ("keyctl", 250, 219),
    ("add_key", 248, 217),
    ("request_key", 249, 218),
    ("mount", 165, 40),
    ("umount2", 166, 39),
    ("pivot_root", 155, 41),
    ("setns", 308, 268),
    ("unshare", 272, 97),
    ("open_by_handle_at", 304, 265),
    ("init_module", 175, 105),
    ("finit_module", 313, 273),
    ("delete_module", 176, 106),
    ("kexec_load", 246, 104),
    ("kexec_file_load", 320, 294),
    ("swapon", 167, 224),
    ("swapoff", 168, 225),
    ("reboot", 169, 142),
    ("acct", 163, 89),
    ("quotactl", 179, 60),
];

/// Names of the denied calls, for asking `strace` to log attempts.
pub fn denied_names() -> impl Iterator<Item = &'static str> {
    DENIED.iter().map(|d| d.0)
}

// Classic BPF opcodes.
const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K
const RET_ALLOW: u32 = 0x7fff_0000; // SECCOMP_RET_ALLOW
const RET_EPERM: u32 = 0x0005_0000 | 1; // SECCOMP_RET_ERRNO | EPERM
const X32_BIT: u32 = 0x4000_0000;

struct Arch {
    audit: u32,
    /// Index into the number columns of `DENIED`.
    column: usize,
    x32: bool,
}

fn arch() -> Option<Arch> {
    if cfg!(target_arch = "x86_64") {
        Some(Arch {
            audit: 0xC000_003E,
            column: 1,
            x32: true,
        })
    } else if cfg!(target_arch = "aarch64") {
        Some(Arch {
            audit: 0xC000_00B7,
            column: 2,
            x32: false,
        })
    } else {
        None
    }
}

fn number(d: &(&str, u32, u32), column: usize) -> u32 {
    if column == 1 {
        d.1
    } else {
        d.2
    }
}

/// The filter as the bytes `bwrap --seccomp` expects, or `None` on a CPU this has no numbers for.
pub fn filter() -> Option<Vec<u8>> {
    let a = arch()?;
    let n = DENIED.len();
    // 0 load arch, 1 jump if it is not ours, 2 load number, [3 x32 test,] n comparisons, allow, deny.
    let x32 = usize::from(a.x32);
    let total = 3 + x32 + n + 2;
    let deny = total - 1;
    let allow = total - 2;
    // A jump counts the instructions to skip after the next one.
    let skip =
        |from: usize, to: usize| u8::try_from(to - from - 1).expect("the filter is short enough for 8-bit jumps");
    let mut prog: Vec<(u16, u8, u8, u32)> = vec![
        (LD_W_ABS, 0, 0, 4),
        (JEQ_K, 0, skip(1, deny), a.audit),
        (LD_W_ABS, 0, 0, 0),
    ];
    if a.x32 {
        prog.push((JSET_K, skip(3, deny), 0, X32_BIT));
    }
    for (i, d) in DENIED.iter().enumerate() {
        prog.push((JEQ_K, skip(3 + x32 + i, deny), 0, number(d, a.column)));
    }
    prog.push((RET_K, 0, 0, RET_ALLOW));
    prog.push((RET_K, 0, 0, RET_EPERM));
    debug_assert_eq!(prog.len(), total);
    debug_assert_eq!(prog.len() - 2, allow);
    Some(
        prog.iter()
            .flat_map(|&(code, jt, jf, k)| {
                let mut b = [0u8; 8];
                b[..2].copy_from_slice(&code.to_ne_bytes());
                b[2] = jt;
                b[3] = jf;
                b[4..].copy_from_slice(&k.to_ne_bytes());
                b
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the program the way the kernel would, for one call.
    fn run(prog: &[u8], arch: u32, nr: u32) -> u32 {
        let ins: Vec<(u16, u8, u8, u32)> = prog
            .chunks(8)
            .map(|c| {
                (
                    u16::from_ne_bytes([c[0], c[1]]),
                    c[2],
                    c[3],
                    u32::from_ne_bytes([c[4], c[5], c[6], c[7]]),
                )
            })
            .collect();
        let (mut pc, mut acc) = (0usize, 0u32);
        loop {
            let (code, jt, jf, k) = ins[pc];
            pc += 1;
            match code {
                LD_W_ABS => acc = if k == 4 { arch } else { nr },
                JEQ_K => pc += usize::from(if acc == k { jt } else { jf }),
                JSET_K => pc += usize::from(if acc & k != 0 { jt } else { jf }),
                RET_K => return k,
                other => panic!("unexpected opcode {other:#x}"),
            }
        }
    }

    #[test]
    fn listed_calls_fail_with_eperm_and_everything_else_runs() {
        let Some(a) = arch() else { return };
        let prog = filter().unwrap();
        assert_eq!(prog.len() % 8, 0);
        for d in DENIED {
            assert_eq!(
                run(&prog, a.audit, number(d, a.column)),
                RET_EPERM,
                "{} must be denied",
                d.0
            );
        }
        // read, write, openat, connect, execve, mmap on x86_64: all allowed.
        for nr in [0u32, 1, 257, 42, 59, 9] {
            assert_eq!(run(&prog, a.audit, nr), RET_ALLOW, "call {nr} must be allowed");
        }
    }

    #[test]
    fn another_abi_is_refused() {
        let Some(a) = arch() else { return };
        let prog = filter().unwrap();
        assert_eq!(run(&prog, 0x4000_0003, 0), RET_EPERM, "a 32-bit process is refused");
        if a.x32 {
            assert_eq!(run(&prog, a.audit, X32_BIT | 1), RET_EPERM, "the x32 ABI is refused");
        }
    }

    #[test]
    fn the_numbers_match_the_linux_headers_when_they_are_installed() {
        let Ok(h) = std::fs::read_to_string("/usr/include/x86_64-linux-gnu/asm/unistd_64.h") else {
            return;
        };
        for d in DENIED {
            let want = h
                .lines()
                .find_map(|l| l.strip_prefix(&format!("#define __NR_{} ", d.0)));
            assert_eq!(want.map(str::trim).map(String::from), Some(d.1.to_string()), "{}", d.0);
        }
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = denied_names().collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), DENIED.len());
    }
}
