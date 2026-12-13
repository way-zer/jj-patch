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
jjpatch pop   [--series <path>]
jjpatch status [--series <path>]
jjpatch eval '<directive>'
jjpatch vendor <dir> <repo[@<rev>]>
jjpatch exec <shell command...>
```

`eval` parses and executes a single series directive and creates a jj commit
whose description is that directive line, just like one step of `apply`. If
`@` is an ordinary empty working-copy commit it is reused; otherwise a new
empty commit is inserted after `@` and existing children of `@` are rebased
onto the new commit (the same semantics as `jj new --insert-after @`). It
accepts `[VENDOR] ...`, `[EXEC] ...`, and `[PATCH] ...`; for `[PATCH]` the
path is resolved relative to the repository root. On failure it rolls back to
the pre-operation repository view. This supports workflows like:

```sh
jjpatch apply --series patches/foo/series
jj new <some-rev>
jjpatch eval '[VENDOR] third/foo /path/to/repo@<rev>'
# ... a [VENDOR] commit is created; then jj rebase/describe as usual
```

`vendor` and `exec` are convenience forms equivalent to `eval '[VENDOR] ...'`
and `eval '[EXEC] ...'`. All single-step commands exit non-zero on error.

`--series` defaults to `<repo>/series`, or a unique `<repo>/patches/*/series`.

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
5. Leaves `@` as the final pipeline commit.

Each apply creates new jj changes (change ids are not preserved across
apply/pop). There is no shared state outside jj, so multiple workspaces can
apply/pop independently; temporary commits are scoped by the workspace's own
`@` chain.

#### apply failures and patch conflicts

`apply` follows quahog's strict conflict behavior: a `[PATCH]` that does not
apply cleanly is an error. No conflict markers or 3-way merge are attempted.

All failures print to stderr and stop the pipeline, then restore the repository
view to the operation captured before apply and check out the previous
working-copy commit (the equivalent of `jj op restore`, implemented through
`jj-lib`):

- not inside a jj repo; missing/ambiguous `series`, invalid directive, empty
  `[EXEC]`/`[PATCH]`, unsafe paths
- `@` is already a pipeline commit (run `pop` first or pass `--base`)
- VENDOR errors: cache/lock failures, clone errors, missing revision or target
  path issues
- EXEC errors: shell spawn failure or non-zero exit status
- PATCH errors: missing patch file, unsupported binary patch, patch does not
  apply cleanly

Restoring the view is repository-wide; avoid running concurrent workspace
operations while an apply is in progress if you depend on rolling back only
this workspace.

### pop

1. Snapshots the working copy (so edits to the final `[PATCH]` commit are
   captured).
2. Walks the marker chain ending at `@` back to the base commit.
3. Generates each `[PATCH]` commit's diff in standard git unified-diff format
   from the jj store using `jj-lib`'s unified diff presentation and writes it
   back to its patch file; writes the
   marker descriptions back into the `series` file (comments/blank lines are
   preserved; marker order must match).
4. Switches the workspace to a new empty working-copy commit on top of the
   base.
5. Hides the temporary chain commits from the visible head set through
   `jj-lib` (no `jj abandon`, no descendant rewriting, no data deletion). In
   the normal case they disappear from `jj log` but remain in the repo store
   and are still reachable by commit id/op log. If another workspace/commit
   descends from the chain, those commits stay visible as ancestors and are
   left untouched (no stale workspace).
6. Leaves the updated patch files and series file as working-copy changes in
   the new `@` commit; commit them to keep the repository's history.

### status

Prints repo/series info and whether the current `@` is a pipeline commit.

## Building

Requires Rust 1.100.1 (see `rust-toolchain.toml`):

```sh
cargo build --release --locked
```

`tests/smoke.sh` exercises apply/pop/re-apply, eval, vendor caching, patch
conflicts, and rollback. It uses `jj` and `git` only to set up test
repositories, not to run `jjpatch`.
