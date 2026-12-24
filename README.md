# jjpatch

A small Rust tool for maintaining a patch pipeline on top of Jujutsu (jj).

The tool talks to the repository through `jj-lib` and imports Git upstreams
through `gix`; it does not require the `jj`, `git`, or `tar` executables.
The only external process it starts is the user-supplied shell for `[EXEC]`
(`sh -c` on Unix, `cmd /C` on Windows).

It reads an ordered `series` file containing:

```text
# comments and blank lines are ignored
[VENDOR] third/xnu /path/or/url/to/upstream-repo@<rev>
[EXEC] cd third/xnu && ./prepare.sh
[PATCH] 0001-fix-something.patch
[PATCH] 0002-fix-something-else.patch
```

- `[VENDOR] <dir> <repo[@<rev>]>` imports a pinned/given revision of a git repo
  into `<dir>` (the tree is replaced, old files are removed). The upstream is
  cached as a bare mirror under `~/.cache/jjpatch/vendor/<hash>/repo.git`
  (override with `JJPATCH_CACHE` or `XDG_CACHE_HOME`): remote URLs are cloned
  with `gix`, while local repository paths are copied from their Git directory
  (no `git` binary is involved). If `<rev>` is already present in the cache, no
  network access is needed. Without `<rev>`, the cache's `HEAD` is used. When
  the requested revision is missing, the cache is refreshed from the upstream.
- `[EXEC] <shell command>` runs the command with the repository root as the
  current directory. Non-zero exit status fails the apply.
- `[PATCH] <path>` applies `<path>` relative to the directory containing the
  `series` file. Patches are parsed and applied by the built-in strict
  unified-diff applier (exact context, no fuzz, no reject files, no 3-way
  merge). Standard git-style unified diffs are supported, including text
  changes, file creation/deletion, mode changes, symlinks (120000),
  rename/copy metadata, and binary patches (`GIT binary patch`, `literal` and
  `delta` blocks). Paths are quoted with standard git C-style quoting when
  needed. Submodule (160000) changes are rejected. An optional quahog-style
  description preamble before the diff is preserved as the commit description
  body and written back by `pop`.

## Commands

```text
jjpatch apply [--series <path>] [--base <rev>]
jjpatch pop [--series <path>]
jjpatch status [--series <path>]
jjpatch clean [--workspace <name>] [--all]
jjpatch eval '<directive>'
jjpatch vendor <dir> <repo[@<rev>]>
jjpatch exec <shell command...>
```

`eval` parses and executes a single series directive and creates a jj commit
whose description is that directive line, just like one step of `apply`. The
existing working-copy commit `@` is preserved: a temporary working commit is
used to build the directive commit on top of `@-`, then `@` (same change id,
including its current changes) is rebased onto it. It accepts `[VENDOR] ...`,
`[EXEC] ...`, and `[PATCH] ...`; for `[PATCH]` the path is resolved relative
to the repository root. On failure the staged transaction is discarded and the
working copy is restored without recording a jj operation. This supports
workflows like:

```sh
jjpatch apply --series patches/foo/series
jj new <some-rev>
jjpatch eval '[VENDOR] third/foo /path/to/repo@<rev>'
# ... a [VENDOR] commit is created; then jj rebase/describe as usual
```

`vendor` and `exec` are convenience forms equivalent to `eval '[VENDOR] ...'`
and `eval '[EXEC] ...'`. All single-step commands exit non-zero on error.

`--series` defaults to `<repo>/patches/series`.

Every intermediate commit created by `apply`/`eval`/`vendor`/`exec` carries a
`Jjpatch-Workspace: <workspace-name>` trailer in its description, binding it to
the jj workspace that created it. The directive line stays the first line, and
`pop` strips the marker when it writes the quahog preamble back to a patch
file. `pop` and `status` recognize both marked commits and older
description-only (first-line `[VENDOR]`/`[EXEC]`/`[PATCH]`) pipeline commits.

Each `apply`, `pop`, `eval`, `vendor`, and `exec` command stages its
working-copy snapshot, pipeline commits, and final view update in a single jj
transaction and commits exactly one jj operation. `jj undo` and `jj op restore`
therefore undo or restore the whole command. While a command runs, jjpatch
holds the workspace working-copy lock, so `[EXEC]` commands must not invoke
`jj` or `jjpatch` on the same workspace. In a colocated Git repository the
Git HEAD/index reset and ref export are performed in the same operation too,
so no follow-up `export git refs` operation is needed.

If a jjpatch process is killed or crashes while a command is running (for
example, during a long `[EXEC]`), the transaction is not recorded but the
working tree may already contain partially applied files. Run `jj restore` to
reset the working copy to the unchanged working-copy commit, then re-run the
command.

Configuration is loaded from the same locations jj uses: `JJ_CONFIG` when set,
otherwise `~/.jjconfig.toml`, `$XDG_CONFIG_HOME/jj/config.toml` (or
`~/.config/jj/config.toml`), and `$XDG_CONFIG_HOME/jj/conf.d`, plus the
repository and workspace config layers.

### apply

1. Snapshots the working copy natively into `@`.
2. Determines the base commit: `--base` if given; otherwise the parent of an
   empty working-copy commit, or the current working-copy commit itself.
3. Ensures the working-copy commit `@` is an empty child of the base.
4. For each series directive it creates/applies one temporary jj commit with
   the directive as its description:
   `[VENDOR] ...`, `[EXEC] ...`, or `[PATCH] ...`.
5. Leaves `@` as a fresh empty working-copy commit above the final pipeline
   commit, so the pipeline ends at `@-`.

Each apply creates new jj changes (change ids are not preserved across
apply/pop). There is no shared state outside jj, so multiple workspaces can
apply/pop independently; temporary commits are scoped by the workspace's own
`@` chain.

#### apply failures and patch conflicts

`apply` follows quahog's strict conflict behavior: a `[PATCH]` that does not
apply cleanly is an error. No conflict markers or 3-way merge are attempted.

All failures print to stderr and stop the pipeline. The staged transaction is
discarded and the working copy is restored to the state captured before apply.
No jj operation is recorded, so a failed apply leaves the operation log and
visible history unchanged:

- not inside a jj repo; missing/ambiguous `series`, invalid directive, empty
  `[EXEC]`/`[PATCH]`, unsafe paths
- `@` is already a pipeline commit (run `pop` first or pass `--base`)
- VENDOR errors: cache/lock failures, clone errors, missing revision or target
  path issues
- EXEC errors: shell spawn failure or non-zero exit status
- PATCH errors: missing patch file, unsupported binary patch, patch does not
  apply cleanly

The workspace working-copy lock is held for the whole command; do not run
another `jj`/`jjpatch` command on the same workspace while an apply is in
progress.

### pop

1. Walks the marker chain ending at `@-` back to the base commit, exporting
   each temporary `[PATCH]` commit's diff (the working copy `@` is kept as the
   working commit and its edits are not mixed into patch exports). A legacy
   chain ending directly at a marker commit `@` is also accepted.
3. Generates each `[PATCH]` commit's diff in standard git unified-diff format
   from the jj store using `jj-lib`'s unified diff presentation and writes it
   back to its normalized patch file path; writes the marker descriptions
   verbatim into the `series` file, creating or overwriting
   `<repo>/patches/series` (or `--series <path>`).
4. Resets the existing working-copy commit `@` onto the base tree (same change
   id and description, preserving the working commit) and snapshots the popped
   result into it.
5. Hides the temporary chain commits from the visible head set through
   `jj-lib` (no `jj abandon`, no descendant rewriting, no data deletion). In
   the normal case they disappear from `jj log` but remain in the repo store
   and are still reachable by commit id/op log. If another workspace/commit
   descends from the chain, those commits stay visible as ancestors and are
   left untouched (no stale workspace).
6. Leaves the updated patch files and series file as working-copy changes in
   `@`; the user commits them to keep the repository's history.

The whole pop (including hiding the chain and snapshotting the written patch
files) is committed as one jj operation.

### status

Prints repo/series info and whether the current `@` is a pipeline commit. It
snapshots the working copy first, recording a `jjpatch: snapshot working copy`
operation only if there were uncommitted changes.

### clean

Hides orphaned jjpatch temporary chains. With no options it targets temporary
commits marked with the current workspace name; `--workspace <name>` targets
another workspace's markers, and `--all` targets every marked commit, including
older description-only (unbound) pipeline commits.

Only commits that are visible DAG heads are hidden; marked commits that are
still ancestors of a visible commit (the active pipeline ending at `@-`) or
that are a workspace's working-copy commit are never touched. The cleanup is
recorded as one jj operation.

## Building

Requires Rust 1.100.1 (see `rust-toolchain.toml`):

```sh
cargo build --release --locked
```

`tests/smoke.sh` exercises apply/pop/re-apply, eval, vendor caching, patch
conflicts, rollback, single-operation records, workspace markers, and `clean`.
It uses `jj` and `git` only to set up test repositories and inspect the
result, not to run `jjpatch`.
