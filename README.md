# jjpatch

A small Rust tool for maintaining a patch pipeline on top of Jujutsu (jj).

It reads an ordered `series` file containing:

```text
# comments and blank lines are ignored
[VENDOR] third/xnu /path/or/url/to/upstream-repo@<rev>
[EXEC] cd third/xnu && ./prepare.sh
[PATCH] 0001-fix-something.patch
[PATCH] 0002-fix-something-else.patch
```

- `[VENDOR] <dir> <repo[@<rev>]>` imports a pinned/given revision of a git repo
  into `<dir>` (the tree is replaced, old files are removed). The repo clone is
  cached under `~/.cache/jjpatch/vendor/<hash>/repo.git` (override with
  `JJPATCH_CACHE` or `XDG_CACHE_HOME`). If `<rev>` is already present in the
  cache, no network access is needed. Without `<rev>`, the cache's `HEAD` is
  used; the first fetch is performed when the cache is populated or when the
  requested revision is missing.
- `[EXEC] <shell command>` runs the command with the repository root as the
  current directory. Non-zero exit status fails the apply.
- `[PATCH] <path>` applies `<path>` relative to the directory containing the
  `series` file using `git apply` (strict, no fuzz/reject).

## Commands

```text
jjpatch apply [--series <path>] [--base <rev>]
jjpatch pop   [--series <path>]
jjpatch status [--series <path>]
jjpatch eval '<[VENDOR]|[EXEC]|[PATCH]> ...'
jjpatch vendor <dir> <repo[@<rev>]>
jjpatch exec <shell command...>
```

`eval` parses and executes a single series directive and creates a jj commit
whose description is that directive line, just like one step of `apply`. If
`@` is an ordinary empty working-copy commit it is reused; otherwise a new
empty commit is inserted after `@` with `jj new --insert-after @` (so existing
children of `@` are rebased onto the new commit). It accepts `[VENDOR] ...`, `[EXEC] ...`,
and `[PATCH] ...`; for `[PATCH]` the path is resolved relative to the repository
root. On failure it rolls back with `jj op restore`. This supports workflows
like:

```sh
jjpatch apply --series patches/foo/series
jj new <some-rev>
jjpatch eval '[VENDOR] third/foo /path/to/repo@<rev>'
# ... a [VENDOR] commit is created; then jj rebase/describe as usual
```

`vendor` and `exec` are convenience forms equivalent to `eval '[VENDOR] ...'`
and `eval '[EXEC] ...'`. All single-step commands exit non-zero on error.

`--series` defaults to `<repo>/series`, or a unique `<repo>/patches/*/series`.

### apply

1. Determines the base commit: `--base` if given; otherwise the parent of an
   empty working-copy commit, or the current working-copy commit itself.
2. Ensures the working-copy commit `@` is an empty child of the base.
3. For each series directive it creates/applies one temporary jj commit with
   the directive as its description:
   `[VENDOR] ...`, `[EXEC] ...`, or `[PATCH] ...`.
4. Leaves `@` as the final pipeline commit.

Each apply creates new jj changes (change ids are not preserved across
apply/pop). There is no shared state outside jj, so multiple workspaces can
apply/pop independently; temporary commits are scoped by the workspace's own
`@` chain.

#### apply failures and patch conflicts

`apply` follows quahog's strict conflict behavior: a `[PATCH]` that does not
apply cleanly (`git apply --check` fails) is an error. No conflict markers or
3-way merge are attempted.

All failures print to stderr and stop the apply pipeline, then rollback the
repository state with `jj op restore` to the operation captured before apply:

- not inside a jj repo; missing/ambiguous `series`, invalid directive, empty
  `[EXEC]`/`[PATCH]`, unsafe paths
- `@` is already a pipeline commit (run `pop` first)
- VENDOR errors: cache/lock failures, clone/fetch/rev-parse/archive/tar errors,
  missing revision or target path issues
- EXEC errors: shell spawn failure or non-zero exit status
- PATCH errors: missing patch file, patch does not apply cleanly, git/jj errors

`jj op restore` is repository-wide; avoid running concurrent workspace
operations while an apply is in progress if you depend on rolling back only
this workspace.

### pop

1. Snapshots the working copy (so edits to the final `[PATCH]` commit are
   captured).
2. Walks the marker chain ending at `@` back to the base commit.
3. Switches the workspace to a new empty working-copy commit on top of the base.
4. Rewrites every `[PATCH]` commit's diff back into its patch file, and writes
   the marker descriptions back into the `series` file (comments/blank lines are
   preserved; marker order must match).
5. Hides the temporary chain commits from the visible head set by editing the
   jj view through `jj-lib` (no `jj abandon`, no descendant rewriting, no data
   deletion). In the normal case they disappear from `jj log` but remain in the
   repo store and are still reachable by commit id/op log. If another
   workspace/commit descends from the chain, those commits stay visible as
   ancestors and are left untouched (no stale workspace).
6. Leaves the updated patch files and series file as working-copy changes in
   the new `@` commit; commit them to keep the root repository's history.

### status

Prints repo/series info and whether the current `@` is a pipeline commit.
