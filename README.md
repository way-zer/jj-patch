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
jjpatch [--series <path>] <command> [options]

jjpatch [--series <path>] apply [--base <rev>]
jjpatch [--series <path>] pop
jjpatch [--series <path>] status
jjpatch clean [--workspace <name>] [--all]
jjpatch [--series <path>] eval [--replace <rev>] ['<directive>']
jjpatch vendor <dir> <repo[@<rev>]>
jjpatch vendor-rebase <dir> [<rev>]
jjpatch exec <shell command...>
```

`--series` is a global option (accepted before the command, and for
compatibility after `apply`/`pop`/`status`/`eval`). It defaults to
`<repo>/patches/series`. Only `pop` creates the series file; commands that
need it (`apply`, `status`, and `eval` when actively handling a `[PATCH]`)
fail if it does not exist.

`eval` parses and executes a single series directive and creates a jj commit
whose description is that directive line, just like one step of `apply`. The
existing working-copy commit `@` is preserved: a temporary working commit is
used to build the directive commit on top of `@-`, then `@` (same change id,
including its current changes) is rebased onto it. It accepts `[VENDOR] ...`,
`[EXEC] ...`, and `[PATCH] ...`. A `[PATCH]` path is resolved relative to the
directory containing the `--series` file, like `apply` and `pop`, and the
series file must exist. On failure the staged transaction is discarded and the
working copy is restored without recording a jj operation. This supports
workflows like:

```sh
jjpatch apply --series patches/foo/series
jj new <some-rev>
jjpatch eval '[VENDOR] third/foo /path/to/repo@<rev>'
# ... a [VENDOR] commit is created; then jj rebase/describe as usual
```

#### eval --replace

`eval --replace <rev>` keeps the target pipeline commit's change id but resets
its tree to its parent and regenerates it from the directive; the directive is
the one given on the command line, or the target's existing directive when
omitted. `jjpatch eval` with no arguments is shorthand for
`eval --replace @-` with the existing directive. The target must be a jjpatch
pipeline commit in the current workspace's chain (not `@`).

Descendants of the target are updated in the same jj operation:

- `[VENDOR]` descendants are re-vendored at their pinned revision (whole-tree
  replacement, not a 3-way merge of the old vendor diff).
- `[EXEC]` descendants are re-executed on the new tree. On success the new
  output replaces the old one. On failure the commit becomes a jj conflict
  whose tree merges the old result (3-way rebased onto the new parent) with
  the failed partial output plus a `.jjpatch/exec-failed-<step>` file carrying
  stderr; the two sides differ so the commit is conflicted, and its
  description gets a `Jjpatch-Failed: exec <status>` trailer.
- `[PATCH]` descendants are not re-applied from patch files; they are rebased
  with jj's three-way tree merge, preserving their change ids.
- `@` and other non-pipeline descendants are rebased with jj's three-way tree
  merge.

After a conflict appears, the remaining chain commits are only three-way
rebased; further `[EXEC]`/`[VENDOR]` directives are not re-run. An EXEC failure
still records the new state as one jj operation and exits non-zero. After
fixing the problem, re-run `jjpatch eval --replace <rev> ''` (or supply a new
directive) to regenerate the step and continue with its descendants.

Old pipeline commits replaced by the new ones are abandoned, and each new
commit records the old commit as its predecessor, so `jj evolog` shows the
evolution. An explicitly replaced `[PATCH]` is applied strictly from the
current patch file, exactly like `apply` (so `--series` is required). Failures
of a directly replaced PATCH or VENDOR roll back without recording an
operation.

#### vendor-rebase

`jjpatch vendor-rebase <dir> [<rev>]` is a convenience wrapper around
`eval --replace` for updating one vendor. It finds the unique `[VENDOR] <dir>`
commit in the current workspace's pipeline chain, replaces its directive with
`[VENDOR] <dir> <repo>@<rev>` (same repo as the existing directive; when
`<rev>` is omitted the repo is left unpinned so VENDOR resolves HEAD as usual)
and runs the same regeneration/rebase logic as `eval --replace`. The series
file and patch files are updated when `pop` exports them, not by this command.
As with `[VENDOR]`, HEAD is resolved from the vendor cache; pass a revision
that is not cached yet to refresh the cache from upstream.
If multiple `[VENDOR] <dir>` directives exist in the chain, the command errors
and asks you to use `eval --replace <rev>` explicitly.

`vendor` and `exec` are convenience forms equivalent to `eval '[VENDOR] ...'`
and `eval '[EXEC] ...'`. All single-step commands exit non-zero on error.

`--series` defaults to `<repo>/patches/series`; only `pop` creates it.

Every intermediate commit created by `apply`/`eval`/`vendor`/`exec` carries a
`Jjpatch-Workspace: <workspace-name>` trailer in its description, binding it to
the jj workspace that created it. The directive line stays the first line, and
`pop` strips the marker when it writes the quahog preamble back to a patch
file. `pop` and `status` recognize both marked commits and older
description-only (first-line `[VENDOR]`/`[EXEC]`/`[PATCH]`) pipeline commits.

A workspace is expected to own at most one pipeline chain. Every pipeline
commit carrying a `Jjpatch-Workspace` trailer must belong to the current
workspace; commands that operate on a chain owned by another workspace fail.
`apply` and `eval` (both new steps and `--replace`) abandon stray marker
commits of the current workspace that are not part of the active chain before
doing their work, in the same jj operation. `pop` and `clean` also use jj
`abandon` semantics (descendants are three-way rebased onto the abandoned
commits' parents), so the whole command can be undone with `jj undo`.
Legacy description-only markers cannot be attributed to a workspace and are
not auto-cleaned (use `clean --all`); if a current-workspace marker belongs to
another workspace's active chain, auto-clean refuses instead of rewriting it.

Each `apply`, `pop`, `eval`, `vendor`, and `exec` command stages its
working-copy snapshot, pipeline commits, and final view update in a single jj
transaction and commits exactly one jj operation (an `eval --replace` that
records EXEC conflicts also commits exactly one operation, then exits
non-zero). `jj undo` and `jj op restore` therefore undo or restore the whole
command. While a command runs, jjpatch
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
   chain ending directly at a marker commit `@` is also accepted. The chain
   must belong to the current workspace.
2. Generates each `[PATCH]` commit's diff in standard git unified-diff format
   from the jj store using `jj-lib`'s unified diff presentation and writes it
   back to its normalized patch file path; writes the marker descriptions
   verbatim into the `series` file, creating or overwriting
   `<repo>/patches/series` (or `--series <path>`).
3. Abandons the temporary chain commits (`jj abandon` semantics), so `@` and
   any other descendants are three-way rebased onto the base commit. `@` keeps
   its change id and description, and its own working-copy edits are preserved
   by the merge instead of being discarded. If the merge leaves `@`
   conflicted, pop fails without recording an operation.
4. Leaves the updated patch files and series file as working-copy changes in
   `@`; the user commits them to keep the repository's history.

The whole pop (including abandoning the chain, rebasing `@`, and snapshotting
the written patch files) is committed as one jj operation.

### status

Prints repo/series info and whether the current `@` is a pipeline commit. It
snapshots the working copy first, recording a `jjpatch: snapshot working copy`
operation only if there were uncommitted changes.

### clean

Abandons stray jjpatch temporary commits. With no options it targets marker
commits bound to the current workspace name; `--workspace <name>` targets
another workspace's markers, and `--all` targets every marked commit, including
older description-only (unbound) pipeline commits.

Marker commits that are part of any workspace's active chain (an ancestor of
its working-copy commit) or that are a workspace's working-copy commit are
never abandoned. Because cleanup uses `jj abandon` semantics, unmarked
descendants of abandoned chains are three-way rebased onto their parents;
conflicts are reported by jj. The cleanup is recorded as one jj operation and
can be undone with `jj undo`.

## Building

Requires Rust 1.100.1 (see `rust-toolchain.toml`):

```sh
cargo build --release --locked
```

`tests/smoke.sh` exercises apply/pop/re-apply, eval and eval --replace,
vendor-rebase, vendor caching, patch conflicts, rollback, single-operation
records, workspace markers, `clean`, workspace ownership, auto-clean on apply,
pop preserving working-copy edits, and EXEC-failure conflicts.
It uses `jj` and `git` only to set up test repositories and inspect the
result, not to run `jjpatch`.
