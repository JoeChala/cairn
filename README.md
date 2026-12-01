# cairn

**A shared-store dependency manager.** Download each package once, keep it in one
immutable store, and give every project a `.venv` that links into it.

> **Status: early development.** The storage and linking layers work and are tested.
> There is no usable command line yet. Python comes first (via [`uv`](https://github.com/astral-sh/uv));
> Cargo support is a later goal.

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

## Planned commands

Not implemented yet; this is the intended surface.

```bash
cairn init                      # detect the ecosystem from pyproject.toml / Cargo.toml
cairn add requests "flask>=3"   # resolve, fetch what is missing, link into .venv
cairn import requirements.txt
cairn sync                      # reconcile .venv with the lockfile
cairn ls --unused               # store entries no live project references
cairn gc --dry-run              # show what would be reclaimed, then `cairn gc`
cairn doctor                    # repair dangling links, rebuild the registry
```

## Project layout

A Cargo workspace. The core does no I/O; everything that touches the disk, `uv`, or a
database sits behind a trait.

| Crate | Role | State |
|---|---|---|
| [`cairn-core`](crates/cairn-core) | Domain types, ports (traits), and the pure planners `plan` and `plan_gc` | done |
| [`cairn-store`](crates/cairn-store) | Filesystem `Store`: staged, atomic, read-only entries; `flock` locking | done |
| [`cairn-link`](crates/cairn-link) | Filesystem `Linker` and the per-environment `Receipt` | done |
| [`cairn-cli`](crates/cairn-cli) | The `cairn` binary (published as the `cairn-pm` crate) | stub |
| [`cairn-registry`](crates/cairn-registry) | SQLite index of projects and the store entries they use | done |
| Python ecosystem | `uv`-backed resolver and fetcher; how a package maps onto a venv | planned |
| engine | Orchestration, locking, and the conflict-proposal workflow | planned |

## Building and testing

Requires Rust 1.89 or newer and Linux (the store and linker use Unix file semantics). The SQLite library is bundled, so a C compiler is needed on first build.

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
```

Some linker tests exercise the cross-filesystem fallback and need `/dev/shm` to be on a
different device from the temp directory; they skip themselves otherwise.

## Roadmap

1. Python ecosystem: `uv` resolver and fetcher, and the mapping of a package onto a venv
   (per-file links, copied `dist-info`, generated entry points, `.pth` handling).
2. Engine and CLI commands.
3. Cargo support.
