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
    OSV["cairn-osv<br/>osv.dev advisories"]
    VET["cairn-vet<br/>file rules, bwrap sandbox"]
    FS[("filesystem<br/>store dir, venvs")]
    DB[("SQLite")]
    UV[("uv, Python")]

    CLI --> ENG
    ENG --> CORE
    STORE --> CORE
    LINK --> CORE
    REG --> CORE
    PY --> CORE
    OSV --> CORE
    STORE --> FS
    LINK --> FS
    REG --> DB
    PY --> UV
    CLI -. "wires them (wiring.rs)" .-> STORE
    CLI -.-> LINK
    CLI -.-> REG
    CLI -.-> PY
    CLI -.-> OSV
    CLI -.-> VET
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
| D7 | Split `cairn-cli/src/main.rs` (about 1,500 lines) and `engine/tests/engine.rs` (about 2,000 lines) by feature | One file holds printer, deciders, formatting and every command | Small |
| D8 | Remove a stale crate dependency | ~~`cairn-python` lists `cairn-link` but never uses it~~ (done); `cairn-link` needs `cairn-store` only in tests | Trivial |
| D9 | Design parallel fetch before building it | **Done.** `SharedLock` is `Sync`, `Reporter` is `Sync`, the spinner shows only for a lone download | Medium |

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

**Next** (the order that makes cairn stand out: ADR-7, ADR-4, ADR-5, ADR-6)
- `bench/` comparison against plain `uv` (ADR-7), then `cairn projects`, `cairn who`, `cairn audit` (ADR-4), then `cairn unify` (ADR-8).
- `cairn init --locked` for CI (ADR-5).
- `cairn sweep` for stale `target/` folders (ADR-6).
- Tune the download count (4, fixed) and re-time cold installs on a quiet network.
- Persist the chosen dependency groups and extras so `init` does not flip-flop; then `--group` can also install.
- macOS in CI (hardlinks behave the same; untested).

**Later**
- A real Cargo ecosystem (see ADR-6 for why `sweep` comes first and may be enough).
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

### ADR-4: Position cairn on what `uv` cannot do: questions across projects

**Status:** Proposed  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** `uv` already keeps a global cache and hardlinks wheels from it into each venv, so "shared store" alone
is not a reason to choose cairn. What `uv` does not have is a **registry of every project on the machine** plus a
receipt of what each one holds. That makes cairn the only tool that can answer questions about *all* projects at
once, and that is where new features should go. Today the registry is used only by `gc`, `ls`, `stats` and `doctor`.

**Decision.** Build the cross-project features in this order, each small and each useful without the next:
1. `cairn projects`: every known project, last seen, size on disk, number of packages. (Registry already has it.)
2. `cairn who <package> [version]`: which projects use it, at which version. Offline. Needs one new `Registry`
   method that reads `set_env_contents` back out (`projects_using(name)`), or a scan of receipts.
3. `cairn audit`: check each *distinct* (name, version) in the store once against OSV (one HTTP request per batch,
   not per project), then use `who` to say which projects are hit. This is the feature `uv` cannot match, since it
   would audit each project separately.
4. Later, and only after `who` has proved useful: `cairn upgrade --package urllib3` across every project that uses it.

| | A: stay a better installer | B: cross-project queries | C: become a full project tool (build, publish, run scripts) |
|---|---|---|---|
| Complexity | none | low to medium | high, overlaps `uv` |
| Differentiation | weak: `uv` is faster at install | strong: needs the registry | none |
| Risk | users see no reason to switch | `audit` adds an HTTP dependency | maintaining a second `uv` |

**Trade-offs.** `audit` is the only item that touches the network and needs a client crate (or a call to `curl`);
that is why it is third, not first. `who` and `projects` can ship alone in a day.

**Consequences.** Easier: a clear sentence for the README ("find and fix a vulnerable package across every project
on your machine"). Harder: the registry must stay accurate, so `doctor` matters more. Revisit `audit` if OSV's
terms or API change; the data source should sit behind a small trait.

**Action items**
1. [x] `cairn projects`. No new `Registry` method was needed: `referenced_keys` already reads the contents back.
2. [x] `cairn who <package> [version]`, matching names through `Ecosystem::normalize_name`. Size per project was
   left out: venvs are hardlinks of the store, so a per-project size would double count what `ls` already shows.
3. [x] `cairn audit` behind an `Advisories` port (core), implemented by the new `cairn-osv` crate and faked in the
   engine tests. Choices: the transport is `curl` (no HTTP/TLS stack in cairn; the transport is injectable, so
   its tests never touch the network); only packages that registered projects hold are checked, not every store
   entry; the default source is `NoAdvisories`, which errors instead of reporting "all clear"; it exits 1 on a hit.
   Not done: severity, fixed-in versions and OSV's paging for a package with hundreds of advisories.
4. [ ] A reproducible comparison against plain `uv` (see ADR-7) so the README's claims are measured.

### ADR-5: A CI mode: `--locked`

**Status:** Proposed  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** `cairn init` and `serve` may rewrite `uv.lock` and may ask questions. A CI job needs the opposite: fail
if the lock is stale, never prompt, never change a file. Without it nobody can put cairn in a pipeline, and a
pipeline is where a shared store pays off (cache one directory, reuse it across jobs).

**Decision.** `cairn init --locked`: do not run `uv lock`; fail if `uv.lock` is missing or does not match
`pyproject.toml` (`uv lock --check`); never prompt (conflicts abort); never write the manifest. Document
`CAIRN_HOME` as the directory to cache in CI.

| | A: nothing | B: `--locked` on `init` | C: a separate `cairn ci` command |
|---|---|---|---|
| Complexity | none | low, one flag through `ResolveHints` | medium, a second code path |
| Effect | no CI story | CI gets reproducible, read-only runs | same, with more to maintain |

**Consequences.** Easier: CI adoption, and a test that proves `init` is deterministic. Harder: one more mode to test.

**Action items**
1. [x] Flag on `init`; the engine passes `locked` to the resolver in `ResolveHints`. The Python resolver runs
   `uv lock --check` instead of `uv lock`. The conflict-proposal loop is skipped when `locked`, so nothing asks
   and nothing edits, whatever decider is installed.
2. [x] Tests: the engine test (a conflict plus `AutoDecider` still errors and leaves the manifest alone) and an
   e2e test against real uv (a fresh lock installs; a stale lock and a missing lock fail and change nothing).
3. [x] README "In CI" section with a cache example. The example is untested in an actual workflow.

Not done: a `serve --locked` (it exists to edit the manifest, so it has no meaning) and a check that
`uv.lock` is up to date with the *installed* environment beyond what `uv lock --check` verifies.

### ADR-6: `cairn sweep` instead of a Cargo store

**Status:** Proposed  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** The first design said cairn would one day manage Rust too. Cargo already shares downloaded sources
(`~/.cargo/registry`); the disk goes to each project's `target/` directory, which often holds several GB of build
output that is rebuilt on demand. Sharing build artifacts between projects is a hard problem (`sccache` exists for
it). A sweeper is not hard.

**Decision.** `cairn sweep [--older-than 30d] [--dry-run]`: find directories with a `Cargo.toml` and a `target/`
(and, later, `node_modules` next to a `package.json`) under the roots you give it or the registry's known
project dirs, show size and last-modified, and remove the stale ones. This needs no `Ecosystem` and no store.

| | A: a Cargo ecosystem with a shared store | B: `sweep` | C: nothing |
|---|---|---|---|
| Complexity | very high (build artifacts depend on flags and paths) | low | none |
| Disk saved | maybe large, unproven | large for stale projects, immediate | none |
| Risk | corrupts builds | deletes a build you wanted (it is rebuildable) | none |

**Consequences.** Easier: a visible win for the Rust projects already on this machine, and it makes "multi-language"
true without a second dependency model. Harder: deleting is outward-facing, so `--dry-run` is the default and the
real run asks once.

**Action items**
1. [x] Walk, size and age; table output. The default is a listing; `--remove` deletes and asks once (the ADR's
   `--dry-run` default, turned around so the safe behaviour needs no flag). Built as the small `cairn-sweep` crate
   with a table of (marker file, folder) pairs, so `node_modules` next to `package.json` is one more row.
2. [x] Skips a `target/` whose `.cargo-lock` is held by a running build (`File::try_lock`, stable since Rust 1.89,
   which is the MSRV), and anything newer than the cutoff. Size counts a hardlinked file once; age is the newest
   file inside. A read-only listing of `~/Desktop/Projects` found 4 stale folders, 1.8 GB, in under a second.

Update: `node_modules` is in (one more row in `KINDS`). It forced a change to how age is measured. The first version
used the newest file inside the folder, which is wrong for `node_modules` (files keep the dates of the packages they
came from) and for a project you edit and run daily without rebuilding. Age is now the newest of the folder's files,
the project's other files (outside the build folders and `.git`, `venv` and similar) and git's `index` and `HEAD`.
That is more conservative for `target/` too: an edited but unbuilt project is kept.

Not done: a configurable search depth (fixed at 8, marked `shortcut:` in the code); a `target/` shared through
`CARGO_TARGET_DIR` outside the project (not next to a `Cargo.toml`, so not found); sizes that are right for pnpm
(hardlinks into pnpm's store are counted once but may free nothing); `.next`, `dist` and other build folders.

### ADR-7: Prove the value before adding more; and do not build a content-addressed store

**Status:** Accepted  **Date:** 2026-12-19  **Deciders:** project owner

**Context.** Two questions about the store's design came up: would file-level deduplication (as pnpm does) save
space, and does cairn actually beat plain `uv`? Neither had a number.

**Measured.** Three scratch projects with different versions of `requests`, `urllib3`, `idna`, `certifi`,
`charset-normalizer`, `flask`, `jinja2`, `werkzeug` and `click` (20.8 MB in the store). Hashing every file: 3.3 %
of the bytes are duplicates across entries, 6.5 % if `.pyc` files (which embed source timestamps) are left out.

**Decision.** Do **not** move to a content-addressed file store. A saving of 3 to 7 % does not pay for a new store
layout, a migration, and a harder `gc`. Instead add `bench/`: a script that installs the same set of projects with
plain `uv` and with cairn, and reports disk used and time for first install and for a repeat install. Publish those
numbers in the README, whichever way they come out.

**Consequences.** Easier: claims in the README are numbers anyone can rerun. Harder: the numbers may show that, for a
single project, cairn is no faster than `uv`; the honest pitch is then disk and cross-project features (ADR-4).
Revisit CAS only if a different workload (large ML wheels sharing blobs, for example) shows a saving of 25 % or more.

**Action items**
1. [x] `bench/run.sh` with a fixed list of requirements; output as a Markdown table.
2. [x] README section "How it compares", with the machine and `uv` version stated.

**Result (first run).** The measurement found a problem, not a win. Cairn used 617 MB against uv's 272 MB for five
projects, because `uv pip install --target` leaves every wheel in uv's own cache as well as in cairn's store.
With uv's cache switched off for two small projects the total fell from 130 MB to 72 MB. The fix is `--no-cache` on
the install step (`UvFetcher`), at the price that a store miss always downloads, even if uv had the wheel cached.
**Fixed:** `--no-cache` is in. Two projects (requests + numpy) now take 75 MB instead of 130 MB. Rerun on five
projects: cairn 370 MB, `uv sync` 272 MB, `uv sync --compile-bytecode` 382 MB. So at five projects cairn matches
uv-with-bytecode on disk and does not beat it; repeat installs are slower (2.4 s against 0.5 s); cold installs
are about 1.7 times slower in the one quiet run, because downloads are sequential. Cold timings are too noisy to
publish as a ranking. The honest pitch is therefore ADR-4 (cross-project features), not install speed or disk.
At 20 projects (`N=20 bench/run.sh`) shared bytecode does show: cairn 475 MB, `uv sync --compile-bytecode` 1024 MB,
`uv sync` 347 MB (which compiles nothing at install). Marginal cost per project: cairn about 7 MB, uv with bytecode
about 43 MB. Open: runtime `__pycache__` growth in plain uv venvs is not measured.

Speed update. Profiling a repeat install of one project (17 packages, 7,300 files, store hit) with `strace -c`
showed 60,567 `statx` calls: for each file the linker re-checked every parent folder, then checked the target.
It now remembers which folders it has checked in the call, and tries the link first once the mode is known
(`link` refuses to overwrite, so an existing file still takes the careful path). That cut `statx` to 8,478 and
wall time from 0.34 s to 0.22 s. Downloads now run on up to four threads (`FETCH_JOBS`): `prefetch` fetches in
parallel, the walk then consumes results in plan order, so one failed download still leaves every earlier package
linked (tested). A separate test of `uv pip install` for 40 pinned wheels with `xargs -P` took 15.4 s and 16.4 s with
one job, and 7.2 s and 3.9 s with four; I did not check those runs' exit codes, so treat them as a hint, not proof.
Not done: the end-to-end cold comparison with the old build (the network stalled for ten minutes; I stopped it).

### ADR-8: `cairn unify`: fewer copies of the same package, chosen by a minimum hitting set

**Status:** Accepted and built (report only). **Context:** the store holds one entry per version. Projects pin
different versions of the same package mostly by accident (one locked last spring), and neither `uv` nor `gc` can
see that. **Decision:** for one package at one variant let `U` be the versions some project holds, `size(v)` their
bytes, and `A_i` the versions project `i` could use (its own plus every one the resolver accepts). Choose `S ⊆ U`
minimising `Σ size(v)` subject to `S ∩ A_i ≠ ∅` for every `i`, then fewest projects moved, then lowest index. That is
a minimum hitting set: exact over all subsets up to 16 candidates, greedy beyond (marked `shortcut:` in the code).
The pure function is `choose` in `unify.rs`, tested on its own.

**The oracle.** `Ecosystem::accepts(dir, env, key, offline) -> Yes | No | Unknown` (default: unknown). Python runs
`uv lock --dry-run --python <venv> --upgrade-package name==version` in the project: exit 0 is yes, "No solution
found" is no, anything else is unknown and counts as no. I tried writing a temporary copy of `pyproject.toml` with a
`constraint-dependencies` entry first, and dropped it: `--dry-run` writes nothing, so no copy is needed, and path
dependencies and workspaces keep working. Because uv's lock is universal, a version that does not fit every Python
in `requires-python` is a no even when it would run on the project's own interpreter (numpy 2.2.6 was refused for
`>=3.9`). That is conservative, and consistent with what `cairn init` would then do.

**Rejected:** parsing `uv.lock` and evaluating PEP 440 specifiers ourselves (a version-matching engine to maintain, for
an answer uv already gives exactly); querying the index for the list of versions (network and a much larger search;
only versions already in the store are candidates); applying the plan (it would edit manifests in several projects
at once; the report names the command instead, and `cairn serve 'name==version'` is verified to work).

**Result.** Real run, three scratch projects holding idna 3.4, 3.22 and 3.6: it kept 3.22 and 3.6, dropped 3.4
(495 KB) and named the one project that could move; six questions took about six seconds. After `cairn serve
'idna==3.22'` in that project the question count fell to three and `cairn ls` showed 3.4 as unused. The saving is
small here because idna is small; the point is the answer it gives for numpy-sized packages.

**Not done:** only same-variant versions are candidates (a project on another interpreter cannot take a copy built for
this one); versions are compared as text, so "newest" is not a tie-break; questions run one at a time; a project's
other packages can change when it moves (uv may re-pin them) and the report does not list that; no `--apply`.

### ADR-9: `cairn vet`: a layered gate for packages, never a verdict of "safe"

**Context.** Malicious packages (typosquats, hijacked releases, `.pth` payloads) are the likeliest way a dependency
manager harms its user. The research behind this (`reports/`, not committed) found no cheap way to prove a package
safe and several cheap ways to cut exposure.

**Decision.** Four layers, each small, none claiming safety:
1. *Lock time:* a cooldown (`--cooldown-days`, through uv's `--exclude-newer`) and the OSV `MAL-` feed, asked only
   about packages new to the environment (`Engine::refuse_malware`). Off or fail-open when offline.
2. *Before linking:* the engine's `Inspector` port (`cairn-core`), implemented in `wiring.rs` over `cairn-vet`, reads
   the stored package and refuses on "high" findings. Local, so it works offline. Same `--no-malware-check` switch.
3. *On demand:* `cairn vet <pkg> [--against v]` unpacks the wheel and reports; `--run` imports it in `bwrap` with
   no network, an empty environment, decoy credentials, a seccomp deny list, no nested user namespaces and an 8 GiB
   address-space cap, while `strace` runs outside and records opens, execs and connects.
4. *Not built:* a threat feed of our own, a rule language, an LLM verdict, a registry proxy, eBPF, gVisor,
   macOS/Windows sandboxes, typosquat and package-age signals (they need index metadata cairn does not fetch).

**Consequences.** `cairn-vet` is std only, so the engine stays free of it. A seccomp deny list is weaker than an
allow list but does not break packages. Detection rate against real malware is unmeasured; only false positives
were checked (0 "high" in 20 popular packages). Python wheels only; npm and Cargo adapters are future work.

### ADR-10: `cairn mv` rebuilds the environment instead of repairing it

A venv holds absolute paths (script shebangs, `pyvenv.cfg`), so a moved one is broken. Rewriting them in place is
fragile; the store makes a rebuild cost links only. `Engine::mv` renames the folder, deletes the old `.venv`, forgets
the old registry id and runs `init` in the new place. Refused before anything moves: target exists, foreign packages
in the venv, another cairn running in the project. Across disks `rename` fails, and the error says how to do it by
hand. Not done: moving a project that was already moved by hand (run `cairn init` there; the stale record is
forgotten by `gc`), and carrying packages installed outside cairn.

## 6. Not decided here

- **Whether `cairn` should own downloading.** It would unlock byte-level progress and true parallelism, but it makes
  cairn responsible for index handling, authentication, markers and wheel selection, all of which `uv` does well.
  The current position (delegate to `uv`) should stand until a concrete need outweighs that cost.
- **Whether to publish the library crates.** Only `cairn-pm` (the binary) is planned; the others are internal.
