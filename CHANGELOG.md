# Changelog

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
