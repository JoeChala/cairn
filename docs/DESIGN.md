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
3. Illegal states are unrepresentable: `remove` needs `ExclusiveLock`, `execute` needs
   `Plan<Validated>`, `Staging` deletes itself unless committed.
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

## Next
1. SQLite registry.
2. Python ecosystem: uv resolver/fetcher, `materialize` (per-file links, copied dist-info,
   generated entry points, `.pth` handling).
3. Engine (orchestration, project locking) and CLI commands.
