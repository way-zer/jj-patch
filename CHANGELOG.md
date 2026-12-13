# Changelog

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
