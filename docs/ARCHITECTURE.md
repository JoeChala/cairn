# cairn architecture review

Status of this document: a snapshot review of the code as of the `dev` branch, with a backlog of features and
design changes. `docs/DESIGN.md` explains *why the current design is the way it is*; this file asks *what should
change next*. Everything below is backed by something in the code or by a command that was run.

## 1. How it fits together

```mermaid
flowchart TD
    CLI["cairn-cli<br/>commands, output, prompts"]
    ENG["cairn-engine<br/>init, serve, remove, upgrade, import,<br/>adopt, gc, doctor, ls, stats, export"]
    CORE["cairn-core<br/>traits (ports) + pure planners, no I/O"]
    STORE["cairn-store<br/>shared read-only entries, flock"]
    LINK["cairn-link<br/>hardlink / symlink / copy, receipt"]
    REG["cairn-registry<br/>SQLite project index"]
    PY["cairn-python<br/>venv layout, uv resolver and fetcher"]
    FS[("filesystem<br/>store dir, venvs")]
    DB[("SQLite")]
    UV[("uv, Python")]

    CLI --> ENG
    ENG --> CORE
    STORE --> CORE
    LINK --> CORE
    REG --> CORE
    PY --> CORE
    STORE --> FS
    LINK --> FS
    REG --> DB
    PY --> UV
    CLI -. "wires them (wiring.rs)" .-> STORE
    CLI -.-> LINK
    CLI -.-> REG
    CLI -.-> PY
```

Arrows mean "depends on". The dotted arrows are the composition root: only `cairn-cli` (`wiring.rs`) knows which
concrete adapters make up the real cairn. `cairn-engine` depends on `cairn-core` alone; its tests use the adapters
as dev-dependencies.

### One `init` / `serve` run

```mermaid
flowchart TD
    A["1 Find the project<br/>pyproject.toml; serve edits it via uv add"] --> B["2 Guard the venv<br/>refuse packages cairn did not install"]
    B --> C["3 Lock the project<br/>one cairn at a time; id kept in the receipt"]
    C --> D["4 Resolve<br/>uv lock, then conflict proposals"]
    D --> E["5 Lock the store (shared), heal<br/>re-link files that vanished"]
    E --> F["6 Plan<br/>unlink first, then fetch, then link"]
    F --> G["7 Execute<br/>download into store, link into venv"]
    G --> H["8 Record<br/>registry updated, locks released"]
    G -. "on failure, still" .-> H
```

### Where the truth lives

| Fact | Source of truth | Derived copy |
|---|---|---|
| What a venv contains | `.venv/.cairn/receipt.json` | `registry.db` `env_entries` |
| Which projects exist | `registry.db` `projects` | nothing: a project with no registry row is invisible to `gc` and `doctor` |
| Package files | `store/<eco>/<name>/<ver>/<variant>/` | hardlinks in venvs |
| Who is using the store right now | `flock` on `store/.lock` (shared = installing, exclusive = gc, doctor) | none |
| Decisions taken | `audit.log` (append-only) | none |

Lock order is always: project lock (`.venv/.cairn/lock`, try-lock) then store lock (shared). `gc` and `doctor`
take only the store lock (exclusive); `doctor --fix` releases it before calling `init`. No path holds two store
locks, so there is no cycle to deadlock on.

## 2. What is strong (keep it)

- **The ports are real.** `cairn-core` has no I/O and no dependencies, and the engine tests run the whole flow against
  a fake ecosystem in milliseconds. This is what made every feature in this repo cheap to test.
- **Failure leaves a usable state.** Staged-then-renamed store entries, all-or-nothing linking, a receipt saved after
  every step, the registry updated even on failure, the old venv restored by `adopt`, the manifest restored by a
  failed conflict fix.
- **Derived state is disposable.** The registry can lie without causing data loss, because `gc` also reads receipts.
- **Hashes are mandatory.** The fetcher refuses a package with no sha256, and uv enforces `--require-hashes`.

## 3. Design changes

Ordered by value. D1 to D3 have full ADRs in section 5.

| # | Change | Why | Cost |
|---|---|---|---|
| D1 | Move language knowledge from the engine into `Ecosystem` | **Done (ADR-1).** The engine is no longer Python-aware in code; five error-message sentences remain | Medium |
| D2 | Take the composition root and the `Receipt` type out of the engine | **Done (ADR-2).** The engine depends on `cairn-core` only | Small to medium |
| D3 | Record per-file hashes in the store | **Done (ADR-3), without `--repair`.** Was: no integrity check exists; a hardlink shared by every project is one bad write from corrupting all of them | Medium |
| D4 | Store each project's link mode in the registry | `gc` can break a moved symlink-mode project (documented limit) | Small |
| D5 | Split `Engine::sync` (157 lines, ten jobs) into named steps | Hardest function to change safely; every feature touched it | Small |
| D6 | Check the `uv` version at startup | Resolver relies on uv's `pylock.toml` output and error text; an unsupported uv fails confusingly | Small |
| D7 | Split `cairn-cli/src/main.rs` (918 lines) and `engine/tests/engine.rs` (2,068 lines) by feature | One file holds printer, deciders, formatting and every command | Small |
| D8 | Remove two stale crate dependencies | `cairn-python` lists `cairn-link` but never uses it; `cairn-link` needs `cairn-store` only in tests | Trivial |
| D9 | Design parallel fetch before building it | Workers need a `Sync` lock guard and a progress display that is not one spinner | Medium |

### Evidence for D1: language knowledge inside `cairn-engine` (as found; fixed by ADR-1)

| Where | What it hard-codes |
|---|---|
| `lib.rs:40` | `ENV_DIR = ".venv"` |
| `lib.rs:443`, `lib.rs:609`, `adopt.rs:165`, `adopt.rs:249` | `pyvenv.cfg` means "this is an environment" |
| `lib.rs:630-636` | `lib/python*/site-packages`, `*.dist-info`, `*.egg-info` |
| `lib.rs:340`, `conflict.rs:168`, `adopt.rs:188` | `uv.lock` and `pyproject.toml` as the files a run may create |
| `lib.rs:391` | `name==version` as the export format |
| `adopt.rs:33`, `adopt.rs:130`, `adopt.rs:252` | `poetry.lock`, `pdm.lock`, `Pipfile.lock`, `requirements.txt`, `pyproject.toml` as what makes a folder a project |
| `adopt.rs:39` | `site-packages` in the list of folders never searched |
| `import.rs` (whole file, 246 lines) | requirements.txt parsing |
| `adopt.rs:274` | reading the Python version from `pyvenv.cfg` |

### Evidence for D2 (as found; fixed by ADR-2)

`cairn-engine/Cargo.toml` depends on `cairn-store`, `cairn-link`, `cairn-registry` and `cairn-python`.
`Engine::open_default` (`lib.rs:279`) builds them. `gc.rs`, `doctor.rs`, `adopt.rs` and `lib.rs` use
`cairn_link::receipt::Receipt` directly, so the receipt is not behind a port even though everything else is.

## 4. Feature backlog

**Now (ship what exists)**
- `LICENSE-MIT` and `LICENSE-APACHE` (Cargo already declares both).
- Commit the uncommitted work in logical pieces; push `dev` and fix whatever the first GitHub Actions run finds.
- Tag `0.1.0`; build Linux release binaries in CI; publish `cairn-pm`.
- Use it on real projects for two weeks before building more.

**Next**
- `cairn projects`: list known projects with last-seen time and size (the registry already has it).
- `cairn verify` (needs D3).
- Parallel downloads (needs D9).
- `cairn mv <new-path>`: move a project and repair the venv's absolute paths (also removes the D4 failure mode).
- Persist the chosen dependency groups and extras so `init` does not flip-flop; then `--group` can also install.
- macOS in CI (hardlinks behave the same; untested).

**Later**
- Cargo: share nothing the registry already shares. The real cost in Rust is each project's `target/`; the useful
  tool is a sweeper (`cairn sweep`) that finds stale `target/` folders, shows sizes and removes the old ones.
- Byte-level download progress (cairn would download wheels itself instead of through `uv pip install`).
- Editable, path and VCS dependencies (these break the "entries are immutable" rule, so they need their own design).
- `--json` output, shell completions, a config file: only once something consumes them.

**Deliberately not planned:** Windows (the store relies on Unix hardlinks, `flock` and permission bits), automatic
GC after installs, and wrappers around `uv tree` / `uv pip list --outdated`.

## 5. Decision records

### ADR-1: Language knowledge belongs to the ecosystem, not the engine

**Status:** Accepted and implemented (2026-12-19)  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** The engine is documented as language-neutral, but section 3 lists about eighteen lines in `lib.rs`, `adopt.rs`
and `conflict.rs` where it knows Python's file names and layout, plus all of `import.rs`. `import.rs` and most of `adopt.rs` are Python features living in the engine crate. Adding
Cargo today would mean either more `if python / else rust` in the engine, or a second copy of `adopt` and `import`.

**Decision.** Add the questions the engine asks to `Ecosystem` and have it ask them, instead of reading files itself.

**Options considered**

| | A: leave it | B: more `Ecosystem` methods | C: move `adopt`/`import` into each ecosystem crate |
|---|---|---|---|
| Complexity | none | low to medium | medium: each ecosystem re-implements orchestration |
| Cargo cost | high: branches everywhere | low: implement the methods | low per ecosystem, high total |
| Test cost | unchanged | fake ecosystem gains a few methods | tests move with the code |

**Decision detail (option B).** New methods on `Ecosystem`, each with a Python implementation and a fake:
`env_dir() -> &str`, `is_environment(&Path) -> bool`, `foreign_content(&Path) -> usize`,
`generated_files() -> &[&str]` (what a run may create: `uv.lock`), `foreign_locks() -> &[&str]`,
`projects_under(&Path, depth) -> Vec<PathBuf>`, `import_requirements(&Path) -> Result<Vec<String>>`,
`environment_interpreter(&Path) -> Option<String>` and `export_line(&StoreKey) -> String`.
`import.rs` moves to `cairn-python`. `adopt.rs` keeps the generic loop (backup, init, restore) and loses every
file name.

**Trade-off.** B grows the trait by about nine methods, which is the honest size of "what differs between
ecosystems". C avoids that but duplicates the safest, most-tested code (the restore-on-failure loop) per language.

**Consequences.** Easier: Cargo is a new crate plus an `Ecosystem` impl. Harder: the trait must be kept small, so
each new method needs a second ecosystem's perspective. Revisit once Cargo exists; some methods may turn out to be
the same for both.

**Action items**
1. [x] Add the methods; implement for Python and for the test fake.
2. [x] Move the requirements parser and its tests to `cairn-python` (`requirements.rs`); `Engine::import` is a thin call.
3. [x] Replace the literals in `lib.rs`, `adopt.rs`, `conflict.rs` with the methods; existing tests pass unchanged.

**Outcome (what was actually built).** Eleven methods, not nine, and only three are required:
`env_dir`, `is_environment`, `manifest_name`. The rest have defaults that mean "this ecosystem has no such thing":
`lock_name`, `foreign_packages`, `foreign_locks`, `import_source`, `parse_import`, `environment_interpreter`,
`skip_dirs`, `export_line`. A new ecosystem implements what it has and nothing else.
Three deliberate deviations from the sketch above:
- *Discovery stays generic.* `adopt` keeps one directory walk and asks the ecosystem three questions
  (`is_environment`, `detect`/`import_source`, `skip_dirs`) instead of a `projects_under` method.
- *One ecosystem per `adopt` run*, chosen from the root folder, where it used to be chosen per project. With
  one ecosystem today the behaviour is identical; with two, run `adopt` once per language.
- *Prose was left alone.* Five error-message sentences in `lib.rs` still say `pyproject.toml` / `.venv`. They are
  text for the user, not logic; make them generic when a second ecosystem exists and the right wording is known.
  `BACKUP_DIR` is gone: the backup is the environment folder's name plus `.pre-cairn`.

### ADR-2: The engine is wired from outside

**Status:** Accepted, implemented  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** `cairn-engine` constructs every concrete adapter and uses `cairn_link::receipt::Receipt` directly, so
it compiles against all of them and a second ecosystem would add another dependency to it.

**Decision.** Move `Engine::open_default` and `Paths` into `cairn-cli` (the composition root). Put the receipt
behind a port in `cairn-core`.

| | A: leave | B: move wiring to the CLI, receipt port in core | C: new `cairn` library crate for wiring |
|---|---|---|---|
| Complexity | none | low | low, one more crate |
| Effect | engine depends on 4 adapters | engine depends only on core | same, plus tests can reuse the wiring |

**Receipt port.** A small trait `EnvRecord { load, save, installed, dangling, broken, record, take }` in core with
the JSON implementation staying in `cairn-link`. The engine's tests already use real receipts through the fake
layout, so they keep working with a re-export.

**Consequences.** Easier: engine builds and tests without the adapters; Cargo adds no engine dependency. Harder:
integration tests that need the real wiring (`tests/e2e.rs`) need a dev-dependency on the CLI's wiring, so C is the
fallback if that gets awkward.

**Action items**
1. [ ] Move `Paths` and `open_default` to `cairn-cli`; update `tests/e2e.rs` to build the engine itself.
2. [ ] Introduce the receipt trait in core; make `Engine` hold a `Box<dyn ...>` or generic.
3. [ ] Drop `cairn-store`, `cairn-link`, `cairn-registry`, `cairn-python` from the engine's `[dependencies]`.

**Outcome (what was actually built).** All three items done. Differences from the sketch:
- *The port is `Receipts`, not `EnvRecord`.* `Receipt` itself became a plain value type in core (`record`, `take`,
  `installed`, `entries`). The trait does the work that touches the disk: `path`, `load`, `save`, `dangling`,
  `broken`. `cairn-link` supplies `JsonReceipts`. `Engine::new` takes it as a fifth argument, so there is no
  hidden default.
- *Option B, not C.* No new crate. `tests/e2e.rs` carries an eight-line `open()` that repeats the CLI's wiring;
  the CLI has its own tests for `Paths` and `open_default`. The two copies can drift, which is the price of not
  adding a crate.
- *`adopt` no longer uses `cairn_store::force_remove_all`* to delete the old backup; plain `remove_dir_all`
  is enough because the backup is a legacy venv, not a store entry with read-only directories.
### ADR-3: Record per-file hashes when an entry enters the store

**Status:** Accepted, implemented  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** Every project hardlinks the same inode, so a single write through one venv changes the file for all of
them. The store protects against this with read-only permission bits, which `root` ignores (containers). Nothing
records what a file should contain, so corruption from a bad disk, a tool run as root, or a crash is undetectable,
and `verify` cannot be built.

**Decision.** At commit time, write `<store>/.manifests/<eco>/<name>/<ver>/<variant>.sha256` listing each file's
sha256. `cairn verify` re-hashes entries and reports mismatches; `cairn gc` removes the manifest with its entry.

| | A: nothing | B: manifest beside the entry | C: manifest inside the entry |
|---|---|---|---|
| Complexity | none | medium | medium; it would be linked into venvs unless filtered |
| Cost | none | one hash per file at install; a new dependency (`sha2`) | same |
| Detects tampering | no | yes | yes, but the manifest sits next to what it protects |

**Trade-offs.** Hashing adds time to every fresh download (small next to the download). Entries stored before this
change have no manifest: `verify` should report them as "unverifiable" and offer to record a baseline now (trust on
first use). Bytecode files are covered too, since they are part of the entry.

**Consequences.** Easier: `verify`, safer shared inodes, and later a `--repair` that re-fetches a bad entry. Harder:
one more thing to keep in step with the store layout. Revisit if per-file hashing shows up in install time.

**Action items**
1. [ ] Add the manifest writer to `FsStore::commit` and a `Store::verify(key)` method.
2. [ ] `cairn verify [--repair]`; unit test with a flipped byte.
3. [ ] Document the root-user caveat in the README.

**Outcome (what was actually built).** Items 1 and 3 done; item 2 partly.
- `FsStore::commit` hashes the staged tree and writes the manifest after the rename. `Store::verify` and
  `Store::record_baseline` (both under the shared lock) are new, with an `Integrity` result in core
  (`Intact`, `Unverified`, `Damaged { changed, missing, extra }`).
- `cairn verify` checks every entry and exits non-zero on damage. `cairn verify --baseline` records the current
  contents of entries stored before hashes existed (trust on first use). `gc` removes a manifest with its entry.
- *`--repair` was not built.* Re-fetching needs the resolver and a decision about entries that projects still
  link; reporting first is enough to find out whether damage ever happens.
- *The manifest is not tamper-proof.* It sits beside the entry, so a process that can rewrite files as root can
  rewrite the manifest too. It catches bit rot, a crashed write and an accidental edit, not an attacker.

## 6. Not decided here

- **Whether `cairn` should own downloading.** It would unlock byte-level progress and true parallelism, but it makes
  cairn responsible for index handling, authentication, markers and wheel selection, all of which `uv` does well.
  The current position (delegate to `uv`) should stand until a concrete need outweighs that cost.
- **Whether to publish the library crates.** Only `cairn-pm` (the binary) is planned; the others are internal.
