# cairn design notes

## Decisions
- **Own the store** (not uv's cache). Stored under the XDG *data* dir, never `~/.cache`,
  because losing it breaks every project.
- **Hardlink default**, symlink/copy as fallbacks. Hardlinks need one filesystem, but let the
  OS refcount files, so dead venvs release space automatically.
- **Wrap uv** for resolution and fetching, behind `Resolver` / `Fetcher`.
- **Conflicts are proposals**, not silent retries: `ConflictStrategy` proposes, a `Decider`
  (interactive or `--auto`) chooses, every choice goes to the `AuditLog`.

## Principles
1. `cairn-core` does no I/O; adapters live behind traits.
2. The ecosystem *describes* what to install where (`Materialization`); the core *executes*.
3. Illegal states are unrepresentable: `remove` and `clear_staging` need `ExclusiveLock`, the only way to
   get a `Plan<Validated>` is `validate()`, `Staging` deletes itself unless committed.
4. Derived state (registry) is disposable; the filesystem and per-env receipt are the truth.

## Store layout
```
<root>/.lock   <root>/.staging/<unique>/   <root>/<eco>/<name>/<version>/<variant>/
```

## GC
Mark: entries referenced by live projects (alive on disk, or seen within `project_ttl`).
Sweep: entries that are unreferenced in the registry, have no extra hardlinks, and are older
than `entry_grace`. The nlink check can only veto a deletion, never authorise one.

## Linker (`cairn-link`)
- Paths from a `Materialization` are untrusted (they derive from wheel contents): plain relative
  paths only, never through a symlinked directory. Receipt paths get the same checks on removal.
- `apply` is all-or-nothing and idempotent; a different file at the destination is a collision error.
- One artifact = one mode. Fallback goes downward only (hardlink → symlink → copy) and only on
  "cannot link here" errors (e.g. crossing filesystems); `FsLinker::strict()` disables it.
- `LinkOutcome` records the effective mode, every file, and the directories it created. Removal
  prunes only those directories, so `site-packages` is never deleted. Known residue: a shared
  directory created by package A stays (empty) after A and B are both removed. Harmless.
- Receipt (`<env>/.cairn/receipt.json`, versioned, atomic write) is the ground truth of an env.

## Registry (`cairn-registry`)
- SQLite (bundled), WAL + 5s busy timeout, immediate transactions; schema versioned with
  `PRAGMA user_version`, and a database from a newer cairn is refused rather than guessed at.
- Tables: `projects(id, eco, project_dir, env UNIQUE, last_seen)` and `env_entries` (cascade
  on project delete, indexed by store key for reverse lookup).
- `set_env_contents` replaces a project's entries in one transaction. `upsert_project` with the
  same id follows a moved project; a *different* id at an existing env path evicts the stale
  record (the venv was recreated). `touch`/`set_env_contents` on an unknown project is an error;
  `forget` is idempotent.
- It is a derived index: if it is lost or corrupt it is rebuilt from the per-env receipts
  (`cairn doctor`, not written yet). It is never the only record of what an env contains.

## Python ecosystem (`cairn-python`)
Resolution, locking and downloading are delegated to `uv`; this crate decides what the results
mean for the store.
- **Resolve** = `uv lock` (reproducible, writes `uv.lock`) -> `uv export` (exact pins) ->
  `uv pip compile --format pylock.toml --python <venv python>` (only the artifacts compatible with
  *this* interpreter and platform; PEP 751 is a standard format, unlike `uv.lock`'s internals).
  `uv export --format pylock.toml` is not used: it is universal and lists every platform's wheels.
- **Variant** (part of the store key): all compatible wheels are `*-none-any` -> `py3-none-any`
  (shared across interpreters); any binary wheel -> the interpreter tag (`cp313-linux_x86_64`);
  sdist only -> `sdist-<tag>`. uv makes the final wheel choice at fetch time, so the key only has to
  be stable and honest, not to predict uv.
- **Fetch** = `uv pip install --no-deps --require-hashes --link-mode copy --target <staging>`.
  Hashes: every locked digest is accepted and anything else is refused. `--link-mode copy`: uv's
  default hardlinks into its own cache, and making those files read-only would change uv's files.
  `bin/` and uv's `.lock` are stripped from the artifact.
- **Materialize**: files are linked into `lib/pythonX.Y/site-packages`; `RECORD` and root `.pth`
  files are copied; `INSTALLER` is generated; `REQUESTED`/`direct_url.json` are dropped; console
  scripts are regenerated from `entry_points.txt` with a shebang for *this* venv. Symlinks inside a
  package are refused.
- **Interpreter**: always explicit. `uv init --bare` otherwise writes `requires-python >= 3.13` and
  downloads a managed CPython, regardless of the system Python. `--python` is passed to every uv call
  and the resolver uses the venv's own interpreter.
- **Errors**: uv's stderr is classified (conflict / missing package / build failure / network /
  other). "Not found" is checked before "no solution", because uv reports a missing package as an
  unsatisfiable resolution. Unrecognised output is passed through verbatim.
- `uv add a==1 a==2` is not a conflict: uv merges duplicate specs (last wins).

## Engine (`cairn-engine`)
`sync` is the reconcile loop: ensure env -> project lock -> load receipt -> resolve -> `plan` ->
execute -> update registry.
- `plan` emits **unlinks first**. A new version ships the same paths as the old one, so the old files
  must be gone before the new ones are linked.
- The shared **store lock is held until the registry is updated**. GC takes the exclusive lock, so it
  can never see links the registry does not know about.
- The receipt is saved after every step and the registry is updated **even when a step fails**, so a
  failed fetch keeps earlier progress and a re-run only does the remainder.
- One cairn per project (`.venv/.cairn/lock`); a `.venv` that is not a virtualenv is never touched;
  a failed first `serve` removes the manifest it created, but never a manifest that was already there.
- `serve` without a `pyproject.toml` creates a minimal one (`uv init --bare`) instead of keeping a
  hidden list of packages: state stays declarative and `cairn init` works on the folder later.

## GC and `ls` in practice (`cairn-engine`)
- Runs under the **exclusive** store lock. A running `init`/`serve` holds the shared lock until its
  registry update, so GC waits for it and can never see a half-recorded install.
- A live project's references are the **union of the registry and its env receipt**. The registry is a
  derived index; if it lags (e.g. a crash between linking and recording) GC still keeps what the venv links.
- Under the exclusive lock `gc` also deletes everything in `.staging`: no insert can be running, so what
  is there was abandoned by a killed process.
- Link-count lookups that fail count as "heavily linked", never "unlinked". `plan_gc` treats the kernel
  link count as a veto only, so symlink/copy environments rely on the registry and receipt.
- Liveness (`env_is_live` in `gc.rs`) is decided from the environment's **receipt**, not the manifest:
  no receipt means nothing links into the store any more (dead); a receipt naming a different project means
  the path was reused (dead); an unreadable receipt means "cannot tell" (alive, so a guess never reclaims
  packages); otherwise alive. A user who deleted `pyproject.toml` but kept `.venv` still has a working
  environment. `plan_gc` calls a project dead only if liveness is false *and* it has been unseen longer
  than the TTL, so a wrong "dead" is softened by the TTL while a wrong "alive" only delays reclamation.
- GC never touches a venv on disk and never deletes a user's project directory.

## The ecosystem boundary
The engine asks the ecosystem about files and folders instead of knowing them: where the environment lives
(`env_dir`), whether a folder is one (`is_environment`), the manifest and lock file names, foreign lock files,
what `import` can read and how, which folders `adopt` skips, the interpreter an old environment used, and how
an export line looks. Only `env_dir`, `is_environment` and `manifest_name` are required; the rest default to
"none". Python's versions live in `cairn-python` (`requirements.rs`, `layout::foreign_packages`,
`Interpreter::of_environment`). See `docs/ARCHITECTURE.md`, ADR-1.

## `doctor`, `import` and conflict proposals (`cairn-engine`)
- **`doctor`** compares the registry (a derived index) with each environment's receipt (the truth), under
  the exclusive store lock. It reports registry drift, vanished or reused environments, unreadable
  receipts, dangling links and packages missing from the store. `--fix` repairs registry rows directly and
  re-links broken environments by running `init` for them (after releasing its exclusive lock, which
  `init` needs); everything else is only reported.
  It exits non-zero while problems remain, so it can gate scripts.
- **`import`** parses a requirements file into specifiers and calls `serve`, so manifest creation,
  rollback and linking stay in one code path. Unsupported lines (`-e`, URLs, VCS, `name @ url`, `-c`,
  index options) are all reported with line numbers rather than silently dropped.
- **Conflict proposals.** `Ecosystem::propose` turns a resolver conflict into manifest edits; a `Decider`
  chooses (`AbortDecider` by default, `AutoDecider` for `--auto`, a prompt in the CLI when stdin is a
  terminal); the engine applies the choice through the normal editor and resolves again, at most
  `MAX_ROUNDS` times. Guarantees: nothing changes without a decision, and a failed attempt restores the
  manifest and lock file byte for byte. Every decision goes to an append-only `audit.log`
  (`<unix-seconds> TAB kind TAB detail`), which also records each store entry `gc` removes.
- The Python strategy handles the most common conflict, a direct pin clashing with a dependency,
  by reading uv's own sentence ("Because X depends on P>=2.5 and your project depends on P==2.0") and
  proposing to replace the project's entry with the dependency's constraint. This was checked against
  real uv: a bare `uv add P` cannot fix it (uv resolves the whole manifest first), replacing the pin can.
  Conflicts in any other shape produce no proposal and are reported as before.

## `adopt` (`cairn-engine`)
- Per project: classify (already adopted / skipped with a reason / would adopt), move `.venv` to
  `.venv.pre-cairn`, run `init` (or `import` for requirements-only folders when opted in), and on failure
  delete the new `.venv`, remove `pyproject.toml`/`uv.lock` only if this attempt created them, and move the
  backup back. After the move, whatever is at `.venv` was created by this attempt, so removing it is safe.
- The interpreter is resolved from the old venv before anything moves (the real file behind `bin/python`,
  else `major.minor` from `pyvenv.cfg`), so adoption never makes `uv` fetch a different Python.
- Adoption is sequential and a failure never stops the remaining projects. The command exits 1 if any failed.
- It is idempotent: an environment with a cairn receipt is "already adopted".
- Projects with another tool's lock file (`poetry.lock`, `pdm.lock`, `Pipfile.lock`) are skipped: cairn
  resolves from `pyproject.toml` alone and would change their pins.
- The kept `.venv.pre-cairn` gets a `.gitignore` containing `*` (the usual `.venv/` rule does not match it).

## Shared bytecode
- The fetcher passes `--compile-bytecode`, so a store entry contains `__pycache__/*.<tag>.pyc`. `uv` skips
  files that do not compile (checked with a Python 2 file), so a quirky package cannot fail an install.
- A `.pyc` is valid when the source's mtime and size match what it recorded. A hardlink *is* the same inode,
  so both match and Python uses the file untouched (checked: inode and mtime unchanged after an import).
  When Python must rewrite a stale `.pyc` it replaces the file, never writes through the link.
- `materialize` links only the `.pyc` whose tag matches the venv's `lib/pythonX.Y` (`cpython-313`, `cpython-313t`).
- Limits: a `py3-none-any` entry is shared across Python versions but compiled for the one that fetched it, so
  venvs on another version compile their own. Entries fetched before this feature have no bytecode and behave as
  before. `.pyc` files cover every module, so disk savings are against compiling everything, not only what is imported.

## `remove`, `upgrade`, `export`, `run`, `stats`
- `remove` and `upgrade` are `serve` without the creating: `ManifestEditor::remove`/`upgrade` (`uv remove --no-sync`,
  `uv lock --upgrade[-package]`) edit the manifest and lock, then the normal sync reconciles the venv.
- **Sync heals.** Before planning, entries whose recorded files are gone are dropped from the receipt, so the plan
  links them again. Without this a receipt that says "installed" hides the damage forever. A lost *store* entry is
  deliberately not part of this: `plan` already fetches it, and the venv's hardlinks still work, so tearing them up
  first would only risk leaving the venv broken if the fetch then fails (offline).
- `export` reads the receipt (what is *linked*), not a fresh resolve. `run` replaces itself with the command
  (`exec`) and needs no store or registry. `stats` compares the store with what each project would hold
  with private copies.

## Deliberately not built
- `verify` (needs per-file hashes recorded at commit: a hash dependency and a manifest format), `outdated`/`why`/`tree`
  (`uv pip list --outdated`, `uv tree` already do it), `--json`, shell completions, a config file (nothing consumes
  them yet), automatic GC after installs (deleting as a side effect of `serve` would surprise), parallel
  downloads (bandwidth-bound for one user, and it fights the single progress line), dependency groups/extras
  (a plain `init` would unlink them unless the selection is persisted; uv's default `dev` group is installed).
  `--dev`/`--group` exist only for `serve` and `remove`, where they choose which list in the manifest is edited.

## Known limitations
- A failed `init` (e.g. a conflict) leaves the freshly created, empty `.venv` behind; the next run reuses it.
- Moving a project directory keeps its identity (the id lives in the receipt) and the registry follows it,
  but the venv itself is not relocatable: its `pyvenv.cfg` and generated script shebangs hold absolute paths.
- Pure-Python packages are shared across interpreter versions; binary ones are per interpreter tag.
- Packages from VCS, local directories or direct archives are rejected with a clear error.
- Downloads run up to four at a time (one `uv` call per missing package); linking is sequential.
- The project's own package (a manifest with `[build-system]`) is not installed, only its dependencies, so
  `import mylib` fails where `uv sync` would work. `cairn init` prints the `uv pip install -e . --no-deps` line to run.
- `--python` only applies when the venv is created. On an existing venv of another version cairn says so and
  keeps the venv; delete `.venv` to change it.
- Conflict proposals are parsed from uv's prose, so a change in uv's wording degrades to "no proposal"
  (the plain error), never to a wrong edit. Conflicts raised while *adding* packages in `serve` are
  reported but not proposed on, because the new spec is not in the manifest yet.
- GC can break a **symlink-mode** project that was moved or renamed by hand and not touched by cairn for longer
  than the TTL: its registry path no longer exists, so it counts as gone, and unlike hardlinks symlinks
  leave no link count to protect the packages. Hardlink and copy modes are unaffected. Use `cairn mv` to move a
  project, or run `cairn init` in one that was moved by hand.
- The store is fsynced file by file when an entry is committed, and receipts and manifests are fsynced before their
  rename. The directory entries themselves are not fsynced, so a power cut can still lose the newest entry (it is
  then fetched again), but not leave one with empty files.
- The malware check matches the exact version OSV lists, so a new version of a known-bad name is not caught
  until it is reported. It runs after `uv` resolved, and a source-only package may run its build step while uv reads
  its metadata. A cooldown (`--cooldown-days`) and the check reduce exposure; neither proves a package safe.
- `vet` reads files with fixed rules (no rule language, no scoring) and only for Python wheels. It does not
  inspect source distributions or compiled code. `vet --run` only imports the package: code that waits, checks its
  environment, or acts when a function is called is not seen, and a hostname lookup is reported without the name
  because the sandbox has no network. The sandbox shares the host kernel, caps address space at 8 GiB (no CPU or disk limit), and its
  seccomp filter is a hand-built deny list for x86_64 and aarch64 (other CPUs run without one and the report says so). Its precision was checked by hand on 20 popular packages, not measured against a malware corpus, so its
  detection rate is unknown.
- `doctor` cannot discover environments the registry never recorded; there is no filesystem-wide scan.
- Only plain requirements files import; see above for what is rejected.

## Next
1. Cargo support (the `Ecosystem` trait is the seam; nothing in the engine is Python-specific except the
   lock-file name used when restoring a manifest).
2. More conflict shapes (transitive-vs-transitive, `requires-python`).
