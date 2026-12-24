# Changelog

## 0.3.0

### Added

- `apply`, `eval` (including `--replace`), and `vendor-rebase` now abandon
  stray marker commits belonging to the current workspace that are not part of
  the active pipeline chain, inside the same jj operation. Commands validate
  that a pipeline chain belongs to the current workspace and reject chains
  owned by another workspace.
- `pop` and `clean` now use jj `abandon` semantics instead of hiding commits
  from the head set: descendants are three-way rebased onto the abandoned
  commits' parents. `pop` therefore preserves working-copy edits on `@`
  (conflicting merges fail without recording an operation), and `clean` can
  remove temporary chains even when they are reachable only through an
  unmarked head, while still protecting every workspace's active chain and
  working-copy commits.
- `eval --replace`/`vendor-rebase` record the old pipeline commits as
  predecessors of their regenerated replacements, so `jj evolog` shows the
  evolution.
- `--series` is now a global option (`jjpatch --series <path> <command>`); it
  still works after `apply`/`pop`/`status`/`eval` for compatibility. Only
  `pop` creates the series file; `apply`, `status`, and `eval` when actively
  handling `[PATCH]` require it to exist.
- `eval` accepts `--replace <rev>` (and no arguments as shorthand for
  `--replace @-`): keeps the target pipeline commit's change id, resets its
  tree to its parent, and regenerates it from the given directive or the
  existing one. Descendants are updated in the same operation: `[VENDOR]`
  re-vendors, `[EXEC]` re-executes, `[PATCH]` is only three-way rebased, and
  `@` is rebased with jj's three-way merge.
- EXEC failures during `eval --replace` are recorded as a jj conflict instead
  of rolling back: the commit tree merges the old result with the failed
  partial output and a `.jjpatch/exec-failed-<step>` file carrying stderr,
  and the description gains a `Jjpatch-Failed: exec <status>` trailer. The
  state is committed as one operation with a non-zero exit code; rerunning
  `eval --replace` clears the conflict on success. After the first conflict,
  remaining commits are only three-way rebased.
- New `jjpatch vendor-rebase <dir> [<rev>]` command: finds the unique
  `[VENDOR] <dir>` pipeline commit in the current workspace chain and replaces
  it with the same repo at the given revision (or an unpinned HEAD when
  omitted), using the `eval --replace` regeneration and descendant rules.
- An explicitly replaced `[PATCH]` (and `eval` of a `[PATCH]`) uses the same
  strict patch application as `apply`, resolving the patch path relative to
  the series file directory and requiring `--series` (or the default series
  file) to exist.
- Intermediate commits now carry a `Jjpatch-Workspace: <name>` description
  trailer binding them to the workspace that created them. `jj log` still
  shows the directive as the first line, and `pop` strips the marker when
  exporting patch descriptions.
- New `jjpatch clean [--workspace <name>] [--all]` command abandons orphaned
  temporary chains: by default markers bound to the current workspace, with
  `--workspace` for another workspace and `--all` for every marker (including
  legacy description-only pipeline commits). Active chains of every workspace
  and working-copy commits stay untouched, and cleanup records one jj
  operation.

### Changed

- `apply`, `pop`, `eval`, `vendor`, and `exec` now stage all repository and
  working-copy changes (including the initial snapshot and intermediate
  pipeline commits) in a single jj transaction and commit exactly one jj
  operation. `jj undo` / `jj op restore` reverts the whole command.
- Failed commands now discard the staged transaction and restore the working
  copy without recording any operation, so the operation log and visible
  history are left unchanged.
- A process killed mid-command cannot roll back; the working tree may contain
  partially applied files with no recorded operation. `jj restore` resets the
  working copy.
- The workspace working-copy lock is held for the whole command; `[EXEC]`
  commands must not invoke `jj` or `jjpatch` on the same workspace.
- In colocated Git repositories, Git HEAD/index reset and ref export now happen
  inside the command's transaction, so the next `jj` command does not need to
  record a separate `export git refs` operation.

## 0.2.3

### Changed

- `[PATCH]` directive lines and commit descriptions stay verbatim (and match
  in the series file), while the patch file path is normalized: `.`
  components collapsed, spaces replaced with `-`, and `.patch` appended when
  the name does not already end in `.patch` or `.diff` (matching quahog's
  patch file naming).


## 0.2.2

### Changed

- `[VENDOR]` without a revision resolves the current HEAD, prints a warning,
  and pins the resolved commit in the directive recorded in the commit
  description (and thus in the series written by `pop`).
- `@` is now always treated as the working-copy commit; `apply`/`eval` build
  the pipeline with temporary working commits and then rebase the original
  `@` (content and change id preserved) onto the pipeline tip, so the pipeline
  chain ends at `@-`. On `pop`, the existing `@` is reset onto the base tree
  and the popped patch/series result is snapshotted into `@` for the user.
- Default series location is `patches/series`; `pop` creates/overwrites the
  series file from the popped chain without reading the previous series.
- `apply` rejects a working copy whose parent is already a pipeline commit.


## 0.2.1

### Added

- Symlink patch support (creation, modification, deletion) on Unix.
- Binary patch support using standard `GIT binary patch` format: export emits
  `literal` blocks (forward + reverse); import accepts both `literal` and
  `delta` blocks from git-generated binary patches.
- Patch export now uses standard git unified-diff format with full-index
  `index` lines, standard mode headers, standard hunk range formatting, and
  git C-style path quoting for special characters.
- Empty patches are treated as no-op commits; file<->directory replacements and
  empty directory pruning are handled; patched/vendored paths are force-tracked
  even if ignored by `.gitignore`.
- Quahog-style patch description preambles are preserved in the commit
  description body and written back by `pop`.


## 0.2.0

### Changed

- Replaced external `jj`, `git`, and `tar` subprocess calls with native
  `jj-lib` and `gix` usage. The only external process now is the shell used by
  `[EXEC]` (`sh -c` on Unix, `cmd /C` on Windows).
- Repository operations (`apply`, `pop`, `eval`, `status`) now load workspaces
  and transactions through `jj-lib`, including native working-copy snapshot,
  checkout, commit creation/rewriting, insert-after, hide, and view rollback.
- `[PATCH]` application uses a built-in strict unified-diff parser/applier
  (text files, add/delete, mode changes, rename/copy metadata). Binary patches
  and symlink round-trips are not supported and fail with an error.
- `[VENDOR]` uses `gix` to maintain the cached bare mirror and extracts the
  requested tree directly into the working copy. Cache hits for an existing
  revision remain offline.
- `pop` generates patch files from jj tree diffs via `jj-lib` diff
  presentation instead of calling `jj diff --git`.
- Apply/eval rollback restores the jj view and checks out the previous
  working-copy commit natively instead of invoking `jj op restore`.
- Configuration loading covers `JJ_CONFIG`, user config files, and repo /
  workspace config layers.

### Added

- `--version` / `-V`.
- GitHub Actions build workflow for Linux x64, Windows x64, and macOS arm64.
- `tests/smoke.sh` covering apply/pop/re-apply, eval insert-after, vendor
  offline cache, conflict rollback, and error rollback.

## 0.1.0

### Added

- `series` pipeline with `[VENDOR]`, `[EXEC]`, and `[PATCH]` directives.
- `jjpatch apply`: applies a series as temporary jj commits and rolls back on failure.
- `jjpatch pop`: converts `[PATCH]` commits back to patch files, rewrites the series file, hides temporary commits without rewriting descendants, and leaves updates in a new empty working-copy commit.
- `jjpatch eval '<directive>'`: evaluates a single directive into its own jj commit; inserts after the current working-copy commit when needed.
- `jjpatch vendor <dir> <repo[@rev]>` and `jjpatch exec <cmd>` convenience commands.
- `jjpatch status`.
- Cached VENDOR mirrors under `~/.cache/jjpatch/vendor` (override with `JJPATCH_CACHE`/`XDG_CACHE_HOME`).
- Strict quahog-style conflict behavior: conflicting patches fail and roll back via `jj op restore`.
- Multi-workspace support (no shared state outside jj).
