# cairn

[![CI](https://github.com/JoeChala/cairn/actions/workflows/ci.yml/badge.svg)](https://github.com/JoeChala/cairn/actions/workflows/ci.yml)

**A shared-store dependency manager.** Download each package once, keep it in one
immutable store, and give every project a `.venv` that links into it.

> **Status: Python support is complete; Cargo is not started.** `init`, `serve`, `import`, `ls`, `gc`
> and `doctor` work for Python projects (resolution and downloads are delegated to
> [`uv`](https://github.com/astral-sh/uv)). Pre-1.0: expect rough edges.

## Why

Every Python project gets its own virtualenv, and every virtualenv gets its own copy of
`numpy`, `requests`, and everything else. Across a dozen projects that is a lot of duplicated
downloads and disk, and nothing tells you which of those copies belong to projects you deleted
months ago.

cairn aims to fix that:

- **One copy per package version.** Packages live in a read-only store; a venv is a set of
  links into it. Different versions sit side by side, so projects never fight over them.
- **Garbage collection that knows what is alive.** A registry of projects lets cairn tell a
  live venv from a dead one, and reclaim store entries that nothing uses any more.
- **One front door.** Install from `pyproject.toml` or `requirements.txt`; cairn checks the
  store first and only asks `uv` to fetch what is missing.
- **No silent surprises.** When dependency resolution conflicts, cairn proposes a fix and
  records every decision; it does not quietly retry until something works.

## How it works

```
 manifest ──► resolve (uv) ──► LockSet ──► plan ──► fetch missing ──► store (read-only, immutable)
                                                          │
                                       link into .venv ◄──┘   hardlink → symlink → copy
                                                │
                                   .venv/.cairn/receipt.json   (what cairn put here)
```

- **Store.** `<root>/<ecosystem>/<name>/<version>/<variant>/`. Entries are written to a
  staging directory and become visible through an atomic rename, then lose their write bits.
  A crash can never leave a half-written entry.
- **Linking.** Hardlinks by default (the OS refcounts files, so a deleted venv frees its
  references automatically), falling back to symlinks and then copies when the store and the
  project are on different filesystems. Paths are validated so a package cannot write outside
  its environment, and a failed install is rolled back.
- **GC.** An entry is removed only if the registry shows no live project using it, no venv
  still hardlinks it, and it is older than a grace period.

The design is explained in [docs/DESIGN.md](docs/DESIGN.md).

## Usage

```bash
cairn serve requests "flask>=3"   # no pyproject.toml? one is created. Adds the packages and builds .venv
cairn init                        # pyproject.toml already here? build .venv from it
cairn import requirements.txt     # start a project from an existing requirements file
cairn ls --unused                 # what could be reclaimed?
cairn gc --dry-run                # what would be removed?
cairn doctor                      # does the registry match reality?
```

- **`cairn init`** sets up `.venv` for the `pyproject.toml` in the current folder (it fails with a
  hint if there is none). Run it again after editing the file and the venv follows: removed
  packages are unlinked and changed versions are swapped.
- **`cairn serve <packages>`** is `uv add` plus `init`. Without a `pyproject.toml` it first creates a
  minimal one, so the project stays reproducible (`uv.lock` is written next to it). If the very
  first `serve` fails, nothing is left behind. Without package names it behaves like `init`.
- Options: `--python 3.12` (or a path), `--link-mode hardlink|symlink|copy`, `--offline`,
  `-C <dir>`, `--lang python`, `--auto` (see conflicts below).
- Data lives in `$CAIRN_HOME`, else `$XDG_DATA_HOME/cairn`, else `~/.local/share/cairn`
  (the `store/` and `registry.db`). Keep your projects on the same filesystem as this folder to
  get hardlinks; otherwise cairn falls back to symlinks and tells you so.

- **`cairn ls [--unused]`** lists the shared store: each package version, its size and how many live
  projects use it. `--unused` shows what `gc` could reclaim.
- **`cairn gc [--dry-run]`** removes store entries that nothing references and forgets projects whose
  environment is gone. An entry is removed only if no project references it (registry *and* the venv's
  own receipt), no virtualenv still hardlinks it, and it is older than `--grace-hours` (default 24).
  A vanished project keeps protecting its packages for `--ttl-days` (default 30). Always try
  `--dry-run` first.

- **`cairn import <file>`** creates the project from a requirements file: specifiers with markers,
  comments, continuation lines, `--hash=` and `-r` includes. Anything cairn cannot honour (`-e`, URLs,
  VCS references, `-c`, index options) is refused up front, every line listed, so the result never silently
  differs from the file.
- **`cairn doctor [--fix]`** compares the registry with what is really in each environment and reports
  drift, vanished environments, unreadable receipts, dangling links and packages missing from the store.
  `--fix` repairs the registry; the rest is reported with the command that fixes it. Exits 1 while
  problems remain.

### Conflicts

When resolution fails because a pin in your `pyproject.toml` clashes with what a dependency needs,
cairn reads uv's explanation and proposes the edit, for example replacing `idna==2.0` with `idna>=2.5`
because `requests==2.31.0` needs it. On a terminal it asks; with `--auto` it applies the first proposal;
in a script without `--auto` it only reports the conflict and edits nothing. If the attempt fails, your
`pyproject.toml` and `uv.lock` are restored exactly. Decisions are appended to `audit.log` in the data
folder. Conflicts in other shapes are reported as uv's plain error.

## Project layout

A Cargo workspace. The core does no I/O; everything that touches the disk, `uv`, or a
database sits behind a trait.

| Crate | Role | State |
|---|---|---|
| [`cairn-core`](crates/cairn-core) | Domain types, ports (traits), and the pure planners `plan` and `plan_gc` | done |
| [`cairn-store`](crates/cairn-store) | Filesystem `Store`: staged, atomic, read-only entries; `flock` locking | done |
| [`cairn-link`](crates/cairn-link) | Filesystem `Linker` and the per-environment `Receipt` | done |
| [`cairn-python`](crates/cairn-python) | Python ecosystem: `uv`-backed resolver, fetcher and manifest editor; how a package maps onto a venv | done |
| [`cairn-engine`](crates/cairn-engine) | Orchestration: `init`, `serve`, `import`, `gc`, `ls`, `doctor`, conflict proposals, locking | done |
| [`cairn-cli`](crates/cairn-cli) | The `cairn` binary (published as the `cairn-pm` crate) | done |
| [`cairn-registry`](crates/cairn-registry) | SQLite index of projects and the store entries they use | done |
| Cargo ecosystem | See the roadmap | planned |

## Building and testing

Requires Rust 1.89 or newer, Linux (the store and linker use Unix file semantics), and
[`uv`](https://docs.astral.sh/uv/) on `PATH` (or set `CAIRN_UV`). The SQLite library is bundled, so a
C compiler is needed on first build.

```bash
cargo build --workspace
cargo test --workspace
```

### Checks CI runs

Run these before pushing; CI runs exactly the same commands (`.github/workflows/ci.yml`):

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo +1.89 check --workspace --all-targets --locked   # the minimum supported Rust version
```

`cargo fmt --all` fixes formatting (the width is set in `rustfmt.toml`). When you raise `rust-version`
in `Cargo.toml`, change the toolchain in the `msrv` job too.

The real-`uv` end-to-end suite is a separate workflow (`e2e.yml`): it runs on `main`, weekly, and on
demand, so a PyPI outage cannot block a merge.

Some linker tests exercise the cross-filesystem fallback and need `/dev/shm` to be on a
different device from the temp directory; they skip themselves otherwise.

The engine is tested twice: against a fake ecosystem (fast, offline, runs by default) and
end to end against the real `uv` and PyPI. The second set needs the network, so it is opt-in:

```bash
cargo test -p cairn-engine --test e2e -- --ignored
```

## Roadmap

1. Cargo support, behind the same `Ecosystem` trait.
2. Parallel fetching.
3. More conflict shapes (transitive against transitive, `requires-python`).

Known limitations are listed in [docs/DESIGN.md](docs/DESIGN.md).
