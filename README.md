# cairn

[![CI](https://github.com/JoeChala/cairn/actions/workflows/ci.yml/badge.svg)](https://github.com/JoeChala/cairn/actions/workflows/ci.yml)

**A shared-store dependency manager.** Download each package once, keep it in one
immutable store, and give every project a `.venv` that links into it.

> **Status: Python support is complete; Cargo is not started.** `init`, `serve`, `import`, `mv`, `ls`, `gc`,
> `doctor`, `verify`, `audit`, `unify`, `sweep` and `vet` work for Python projects (resolution and downloads are
> delegated to [`uv`](https://github.com/astral-sh/uv)). Pre-1.0: expect rough edges.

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
- **Compiled bytecode is shared too.** Each package is compiled once when it enters the store, and venvs link
  the matching `.pyc` files instead of compiling their own. On `requests` and its dependencies that is
  about 1 MB per venv stored once instead of per project, and the first import is faster (216 ms vs 349 ms in
  one trial). Only bytecode for the venv's own Python version is linked.
- **Linking.** Hardlinks by default (the OS refcounts files, so a deleted venv frees its
  references automatically), falling back to symlinks and then copies when the store and the
  project are on different filesystems. Paths are validated so a package cannot write outside
  its environment, and a failed install is rolled back.
- **Commands in `bin/`.** Console scripts are regenerated for each venv. Other files a package puts in `bin/`
  (a compiled `ruff`, a script such as docutils' `rst2html.py`) are kept: a script with a Python shebang is written
  out with that venv's interpreter, anything else is linked as it is. Store entries made before this was fixed
  have no `bin/`; to get those commands, remove the entry (`cairn gc` skips entries still in use, so unlink the
  package from every project first, or delete it from the store by hand) and install again.
- **GC.** An entry is removed only if the registry shows no live project using it, no venv
  still hardlinks it, and it is older than a grace period.

The design is explained in [docs/DESIGN.md](docs/DESIGN.md).

## Usage

```bash
cairn serve requests "flask>=3"   # no pyproject.toml? one is created (not next to a package.json). Builds .venv
cairn init                        # pyproject.toml already here? build .venv from it
cairn import requirements.txt     # start a project from an existing requirements file
cairn remove requests             # take a package out of pyproject.toml and .venv
cairn upgrade [pkg]               # newest allowed versions (all packages if none named)
cairn run pytest -q               # run a command inside .venv, no activation needed
cairn export > requirements.txt   # what is installed, pinned
cairn stats                       # how much disk sharing saves
cairn adopt ~/code --dry-run       # move your existing projects onto cairn (preview first)
cairn ls --unused                 # what could be reclaimed?
cairn gc --dry-run                # what would be removed?
cairn doctor                      # does the registry match reality?
cairn -C ~/code/app mv ~/code/web # move a project folder and rebuild its .venv there
cairn vet --run requests          # look inside a package, and import it in a sandbox, before installing
```

- **`cairn init`** sets up `.venv` for the `pyproject.toml` in the current folder (it fails with a
  hint if there is none). Run it again after editing the file and the venv follows: removed
  packages are unlinked and changed versions are swapped. Like `serve`, it lets `uv` write a `uv.lock`
  next to `pyproject.toml`, and it picks versions from `pyproject.toml` alone (other tools' lock files are
  not read).
- **`cairn serve <packages>`** is `uv add` plus `init`. Without a `pyproject.toml` it first creates a
  minimal one, so the project stays reproducible (`uv.lock` is written next to it). If the very
  first `serve` fails, nothing is left behind. Without package names it behaves like `init`.
- Downloads print `[2/5] downloading numpy 2.5.5`, with a small spinner and elapsed time under it on a terminal
  (plain lines when piped), then the size and time when each one finishes. `uv` does not report byte progress to cairn,
  so there is no percentage bar.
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
  A vanished project keeps protecting its packages for `--ttl-days` (default 30). It also deletes the
  leftovers of installs that were killed mid-download. Always try `--dry-run` first.

- **`cairn import <file>`** creates the project from a requirements file: specifiers with markers,
  comments, continuation lines, `--hash=` and `-r` includes. Anything cairn cannot honour (`-e`, URLs,
  VCS references, `-c`, index options) is refused up front, every line listed, so the result never silently
  differs from the file.
- **`cairn adopt [folder] [--dry-run]`** moves existing projects onto cairn. It searches the folder
  (`--depth`, default 3; hidden folders, `node_modules`, `target` and venvs are skipped), and for each
  project moves the old `.venv` to `.venv.pre-cairn`, builds a cairn environment from `pyproject.toml`
  with the **same interpreter the old venv used**, and on any failure puts the old one back and removes
  files the attempt created, so a project is never left without a working environment. Projects already
  on cairn are skipped (safe to re-run); unusable manifests such as Poetry's are skipped with the reason,
  and so are projects with a `poetry.lock`, `pdm.lock` or `Pipfile.lock`, because cairn would pick new
  versions. Each adopted project gets a `uv.lock`, and the kept `.venv.pre-cairn` carries a `.gitignore`
  so `git add -A` leaves it alone.
  `--import-requirements` also adopts folders that only have a `requirements.txt` (this creates a
  `pyproject.toml`), and `--delete-old` removes each old venv after its project succeeded.
- **`cairn remove <pkgs>`** and **`cairn upgrade [pkgs]`** edit `pyproject.toml` through `uv` (`uv remove`,
  `uv lock --upgrade`) and then bring `.venv` in line. Removed packages stay in the store until `gc`.
  `serve` and `remove` act on the main dependencies; add `--dev` (the `dev` group: test and lint tools) or
  `--group <name>` to act on a dependency group instead, e.g. `cairn serve --dev pytest`.
- **`cairn run <command>`** runs a command with `.venv` first on `PATH` and `VIRTUAL_ENV` set. **`cairn export`**
  prints what is installed as `name==version` lines (from the receipt, so no network). **`cairn stats`**
  compares the store's size with what your projects would take if each had its own copies.
- **`cairn doctor [--fix]`** compares the registry with what is really in each environment and reports
  drift, vanished environments, unreadable receipts, dangling links and packages missing from the store.
  `--fix` repairs the registry and re-links broken environments (it runs `init` for them, which also
  heals on its own: files that vanished are linked again, entries the store lost are fetched again).
  The rest is reported. Exits 1 while problems remain.
- **`cairn projects`** lists every project cairn knows: its folder, how many packages it holds, whether its
  environment still exists, and when it was last seen. **`cairn who <package> [version]`** shows which projects
  use a package and at which version (any spelling works: `Flask`, `flask`, `typing_extensions`). Both are
  offline and read the registry plus each environment's receipt, the same view `gc` uses.
- **`cairn sweep [ROOT...] [--older-than-days 30] [--remove [--yes]]`** finds Cargo `target/` folders (next to a
  `Cargo.toml`) and `node_modules/` folders (next to a `package.json`) under the folders you name, or the current
  one. It lists the ones whose project nobody has touched for 30 days, with their size, and does nothing else
  until you add `--remove`, which asks once (`--yes` skips the question; without a terminal it refuses to ask).
  "Touched" means the newest change to the folder *or* to any other file in the project, or a git commit, pull or
  checkout, so a project you edit but have not rebuilt is kept. It skips a folder while a build runs (Cargo's lock
  on `.cargo-lock`), never follows symlinks, and deletes only that folder, never the project. Removing a
  `target/` costs compile time; removing `node_modules/` costs an install, which needs the network unless your
  package manager has a cache. With pnpm the size shown can be larger than what removal frees, because most files
  are hardlinks into pnpm's own store. It needs no store and no registry.
- **`cairn unify [PACKAGE]`** finds packages the store holds at several versions that some projects could do
  without. For each package it picks the cheapest set of versions that still gives every project one it can use,
  and lists which projects would have to move, from what to what, and how many bytes the dropped copies free.
  "Can use" is asked of `uv` for each candidate (`uv lock --dry-run` with that version pinned, so the project's
  own constraints and those of its dependencies both count; nothing is written), about a second per question.
  Only versions already in the store are candidates. It reports and changes nothing; to move a project, run
  `cairn serve 'name==version'` in it (that pins the version in its `pyproject.toml`) and then `cairn gc`. A
  question that cannot be answered (no network, a broken project) counts as "no" and is reported. The resolution
  is universal, so a version that does not fit every Python the project allows is "no" even if it would work on
  yours.
- **Before it installs, cairn asks osv.dev about every package it is about to link** and refuses the whole install
  if one is listed as malware (an OSV `MAL-` record). Only name and version are sent, only for packages new to that
  environment, and never with `--offline`. If osv.dev cannot be reached the install goes ahead and says the check
  did not happen. Pass `--no-malware-check` to skip it. Ordinary vulnerabilities never block an install; `audit`
  reports those. The check runs after `uv` has resolved, and for a source-only package uv may run its build step to
  read metadata, so this gate is not a defence against a package that is not yet in the feed.
  The same switch covers a second, local check: before a package is linked, cairn reads its files with the "high"
  rules of `cairn vet` (below) and refuses the install if one fires, for example a `.pth` file that decodes and runs
  data. The package stays in the store but not in your environment. This works offline and needs no feed, so it can
  catch a package nobody has reported yet; it is a fixed set of rules, not a guarantee.
- **`cairn vet <package>[==version] [--against <older version>]`** looks inside a package before you install it. It
  unpacks the wheel into a scratch folder, reads the files, and deletes the folder; nothing is installed or run. It
  reports code that runs on its own (a `.pth` file that imports, which runs at every Python start), data decoded and
  then run, hard-coded webhook addresses, and files that mention several credential paths. With `--against` it
  also lists dependencies and commands the new version adds, which is how a hijacked release usually differs. It
  exits 1 only for findings that look like malware ("high"); "review" findings are things legitimate packages also
  do (setuptools has a `.pth`, `botocore` reads every environment variable for proxy settings). A package with no
  wheel for your machine is refused, because building it would run its code. In a trial on 20 popular packages it
  gave no "high" findings. A clean result is never a guarantee: code that waits, checks where it runs, or arrives
  in a later version is not visible to a file scan.

  **`cairn vet --run`** also imports the package, and the wheels it depends on, inside a sandbox: `bwrap` with no
  network, no host processes, an empty environment, and a root made of `/usr`, the package and a fake home that holds
  decoy credentials (`~/.ssh/id_rsa`, `~/.aws/credentials`, `.npmrc`, `.pypirc`, `.netrc`). `strace` runs outside the
  sandbox, so the package cannot edit its own record, and cairn reports reads of the decoys, attempts to connect or
  look up a host, programs it starts, and attempts to write outside `/tmp` (such as `~/.bashrc`). It needs `bwrap` and
  `strace`, blocks risky system calls with a seccomp filter (`io_uring`, `ptrace`, `bpf`, `mount`, kernel modules, the
  kernel key ring and a few more fail with "operation not permitted", and nested user namespaces are off), reports any
  attempt to use them, and stops after 30 seconds. On Ubuntu 24.04 and later AppArmor may refuse user namespaces to ordinary
  programs; cairn then prints an example profile for `bwrap` and changes nothing itself. `--run` does run the
  package's import code, so the sandbox is all that stands between it and your machine: it shares your kernel, its
  seccomp filter is a deny list (a dangerous call nobody listed still works), and its memory cap (8 GiB of address
  space) only stops a runaway allocation. Treat it as a way to watch a package, not as a vault. If the package cannot be imported (a missing optional dependency, for example), cairn says so, because
  what it does at import was then not seen.
- **`cairn mv <new-folder>`** (with `-C <old-folder>`) moves a project and rebuilds its `.venv` at the new place. A
  venv cannot simply be carried along, because its scripts name the interpreter by absolute path. The rebuild costs
  links, not downloads, since every package is already in the store. It refuses if the new folder exists, if the
  `.venv` holds packages cairn did not put there, or if the folders are on different disks (it says what to do
  instead). The old registry record is dropped, which also removes the moved-symlink-project problem in `gc`.
- **`--cooldown-days N`** (or `CAIRN_COOLDOWN_DAYS`) resolves only to files uploaded at least N days ago, through uv's
  `--exclude-newer`. Most malicious versions are pulled within hours, so 3 to 7 days avoids most of them. It is off by
  default, because uv records the setting in `uv.lock` and treats a different value as a stale lock: turning it on
  re-locks every project once, and `init --locked` in CI needs the same value as the machine that made the lock. A
  `UV_EXCLUDE_NEWER` you set yourself wins. To take one urgent fix, rerun with `--cooldown-days 0`.
- **`cairn audit`** checks every package version your projects hold against [osv.dev](https://osv.dev), once per
  version rather than once per project, then lists the projects each hit affects. It exits 1 if anything has a
  known advisory, so it can gate CI. **Only the ecosystem, package name and version leave your machine**: no
  project names or paths. It needs `curl` and the network. The count can run high because OSV lists the same flaw
  under several ids (a GHSA and a PYSEC entry, for example); follow the `details` link for the first one.
- **`cairn verify [--baseline]`** re-hashes every store entry against the sha256 hashes recorded when it was
  stored. Every project shares one copy of each file, so one bad write would damage them all; this finds it.
  Entries stored by an older cairn have no hashes: `--baseline` records what they hold now. Exits 1 on damage.
  The hashes sit beside the store, so this catches accidents (bit rot, a tool run as root that edited a file),
  not someone who is out to fool it. `root` ignores the read-only bits that otherwise guard the store.

### In CI

`cairn init --locked` is the CI form of `init`: it installs exactly what `uv.lock` says and **fails** if the lock is
missing or older than `pyproject.toml`. It never edits `pyproject.toml` or `uv.lock`, never asks a question (a
conflict is an error even with `--auto`), and exits non-zero on any problem. Cache the data directory between
jobs and later jobs download nothing they already have:

```yaml
- uses: actions/cache@v4
  with:
    path: ~/.local/share/cairn          # or set CAIRN_HOME to a path you choose
    key: cairn-${{ hashFiles('uv.lock') }}
    restore-keys: cairn-
- run: cairn init --locked
```

`cairn audit` also exits 1 on a known advisory, so it can be a second step.

### How it compares with plain `uv`

`bench/run.sh` installs the same five projects (requests+flask, requests+django, flask+sqlalchemy, numpy+pandas,
requests+numpy+matplotlib) with `uv sync` and with `cairn init`, each with its own cold uv cache. Disk counts the
venvs and every cache, with a hardlinked file counted once. One run, uv 0.13.5, Python 3.12, Linux x86_64:

| tool | first project (cold) | other projects | all 5 again, venvs deleted | disk (venvs + caches) |
|---|---|---|---|---|
| uv sync | 1.6s | 114.1s | 0.5s | 272 MB |
| uv sync + bytecode | 35.0s | 111.4s | 3.7s | 382 MB |
| cairn init | 54.8s | 1257.2s | 2.4s | 370 MB |

How to read it, honestly:
- **The cold columns are mostly the network and are not a fair speed test.** The same downloads have taken from 12 s
  to 46 s for `uv sync` and from 20 s to 195 s for `cairn init` on identical input, and one earlier run died on a
  PyPI timeout. In the quietest of those runs cairn took about 1.7 times as long as uv (20.5 s against 11.9 s for
  numpy + pandas + matplotlib), because it downloaded one package at a time. It now downloads four at once (see below); that has not been re-timed
  end to end, because the network was too unreliable when I tried.
- **Cairn is slower than `uv sync` for a repeat install** (2.4 s against 0.5 s for five projects, 3.7 s with
  bytecode): it links file by file and writes a receipt after every package, where uv clones whole directories.
  Linking now skips re-checking every parent folder for each file, which took one project with 7,300 files from
  0.34 s to 0.22 s (no `uv sync` number was taken in that run, so the gap to uv is not re-measured).
- **Disk: a tie at 5 projects, a clear win over compiled venvs at 20.** The same script with `N=20` (the first five
  projects plus fifteen more built from a pool of ten packages):

  | tool | disk, 5 projects | disk, 20 projects |
  |---|---|---|
  | uv sync (no bytecode) | 272 MB | 347 MB |
  | uv sync --compile-bytecode | 382 MB | 1024 MB |
  | cairn init (always compiles, shares the `.pyc` files) | 370 MB | 475 MB |

  Each extra project costs cairn about 7 MB, and costs `uv sync --compile-bytecode` about 43 MB, because uv writes
  a new set of `.pyc` files into every venv. Plain `uv sync` stays smallest because it does not compile anything
  at install; those files are written into each venv the first time Python imports the packages, which this
  benchmark does not measure. So the fair reading is: if you want compiled bytecode, cairn holds it once.
  Before cairn installed with `--no-cache` it took 617 MB for five projects, because uv kept a second copy of
  every wheel.
- What cairn adds is not install speed: shared bytecode, project-aware `gc`, receipts and `verify`.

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
| [`cairn-osv`](crates/cairn-osv) | `Advisories` over osv.dev (`audit`, the malware gate) | done |
| [`cairn-sweep`](crates/cairn-sweep) | Finds stale `target/` folders (`sweep`) | done |
| [`cairn-vet`](crates/cairn-vet) | File rules, package diff and the `bwrap` sandbox behind `vet` (std only) | done |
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
cargo test -p cairn-vet --test sandbox -- --ignored   # needs bwrap, strace and user namespaces
```

## Roadmap

1. Cargo support, behind the same `Ecosystem` trait (later: `sweep` covers its biggest cost first, see ADR-6 in docs/ARCHITECTURE.md).
2. Installing the project's own package, dependency groups and extras, editable/VCS dependencies, a custom venv path.
3. More conflict shapes (transitive against transitive, `requires-python`).

Known limitations are listed in [docs/DESIGN.md](docs/DESIGN.md).

## License

[MIT](LICENSE).
