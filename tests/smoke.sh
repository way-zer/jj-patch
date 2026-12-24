#!/usr/bin/env bash
# Smoke test for jjpatch. Requires `jj`, `git`, and a built jjpatch binary.
set -euo pipefail

JJPATCH="${JJPATCH:-$(cd "$(dirname "$0")/.." && pwd)/target/debug/jjpatch}"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/jjpatch-smoke.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
export JJPATCH_CACHE="$WORK/cache"
export JJ_CONFIG="$WORK/jjconfig.toml"
printf 'user.name = "jjpatch test"\nuser.email = "test@example.com"\n' > "$JJ_CONFIG"

fail() { echo "FAIL: $*" >&2; exit 1; }
check() { [ "$1" = "$2" ] || fail "$3: expected [$2], got [$1]"; }
new_repo() {
  local dir="$1"
  mkdir -p "$dir"
  cd "$dir"
  jj git init --quiet
  jj config set --repo user.name test >/dev/null 2>&1 || true
  jj config set --repo user.email test@example.com >/dev/null 2>&1 || true
}

# ---------------------------------------------------------------------------
# A. apply / pop / re-apply (with VENDOR cache, EXEC, PATCH)
# ---------------------------------------------------------------------------
mkdir -p "$WORK/upstream"
git -C "$WORK/upstream" init -q
git -C "$WORK/upstream" config user.name test
git -C "$WORK/upstream" config user.email test@example.com
printf 'alpha\n' > "$WORK/upstream/a.txt"
printf 'old\n' > "$WORK/upstream/patchme.txt"
git -C "$WORK/upstream" add .
git -C "$WORK/upstream" commit -qm upstream
UP=$(git -C "$WORK/upstream" rev-parse HEAD)

new_repo "$WORK/root"
printf 'root\n' > README.md
mkdir -p patches/foo
cat > patches/foo/series <<EOF
# test series
[VENDOR] third/foo $WORK/upstream@$UP
[EXEC] printf 'exec\\n' >> third/foo/a.txt
[PATCH] 0001-change.patch
EOF
cat > patches/foo/0001-change.patch <<'EOF'
--- a/third/foo/patchme.txt
+++ b/third/foo/patchme.txt
@@ -1 +1 @@
-old
+new
EOF
jj commit --quiet -m base

"$JJPATCH" apply --series patches/foo/series >/dev/null
check "$(cat third/foo/patchme.txt)" "new" "apply patch"
check "$(cat third/foo/a.txt)" $'alpha\nexec' "apply exec"
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[PATCH] 0001-change.patch" "apply marker"

"$JJPATCH" pop --series patches/foo/series >/dev/null
check "$(grep -c '^\[PATCH\]' patches/foo/series)" "1" "series patched directive"
check "$(grep -c '^# test series$' patches/foo/series)" "0" "pop overwrites series"
grep -q '^+new$' patches/foo/0001-change.patch || fail "pop did not export temp commit diff to patch"
[ ! -e third/foo/patchme.txt ] || fail "pop should restore base tree"
[ "$(jj log --no-graph -r 'description(substring:"[VENDOR]")' -T 'change_id' 2>/dev/null | wc -l | tr -d ' ')" = "0" ] || fail "hidden VENDOR commit should not be visible"
jj commit --quiet -m 'update patches'

"$JJPATCH" apply --series patches/foo/series >/dev/null
check "$(cat third/foo/patchme.txt)" "new" "re-apply after pop"

# cache works after upstream disappears (same path key, normalized)
rm -rf "$WORK/upstream"
new_repo "$WORK/cache_root"
printf 'root\n' > README.md
mkdir -p patches/foo
printf '[VENDOR] third/foo %s@%s\n' "$WORK/upstream" "$UP" > patches/foo/series
jj commit --quiet -m base
"$JJPATCH" apply --series patches/foo/series >/dev/null
check "$(cat third/foo/a.txt)" "alpha" "vendor cache offline"

# ---------------------------------------------------------------------------
# A2. PATCH directive names are normalized (path, spaces, .patch suffix)
# ---------------------------------------------------------------------------
new_repo "$WORK/norm_root"
printf 'old\n' > f.txt
mkdir -p patches
cat > patches/0001-foo.patch <<'EOF'
--- a/f.txt
+++ b/f.txt
@@ -1 +1 @@
-old
+new
EOF
printf '[PATCH] ./0001 foo\n' > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
check "$(cat f.txt)" "new" "normalized patch path applied"
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[PATCH] ./0001 foo" "marker name unchanged"
"$JJPATCH" pop >/dev/null
check "$(cat patches/series)" "[PATCH] ./0001 foo" "series name unchanged"
check "$(grep -c '^+new$' patches/0001-foo.patch)" "1" "pop normalized patch file"
jj commit --quiet -m 'commit patches'

# ---------------------------------------------------------------------------
# B. eval creates marker commit and inserts after @ when needed
# ---------------------------------------------------------------------------
new_repo "$WORK/eval_root"
printf 'base\n' > f
jj commit --quiet -m base
"$JJPATCH" eval '[EXEC] echo eval > eval.txt' >/dev/null
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[EXEC] echo eval > eval.txt" "eval marker"
check "$(cat eval.txt)" "eval" "eval file"

new_repo "$WORK/insert_root"
printf 'base\n' > f
jj commit --quiet -m base
printf 'a\n' > a
jj commit --quiet -m A
printf 'b\n' > b
jj commit --quiet -m B
A_REV=$(jj log --no-graph -r 'description(substring:"A")' -T 'change_id')
jj edit "$A_REV" >/dev/null 2>&1
"$JJPATCH" eval '[EXEC] echo inserted > inserted.txt' >/dev/null
# @ is preserved (same change id) and rebased onto the new pipeline commit
check "$(jj log --no-graph -r @ -T 'change_id')" "$A_REV" "eval preserves working-copy change"
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[EXEC] echo inserted > inserted.txt" "eval marker parent of @"
A_NEW=$(jj log --no-graph -r @ -T 'commit_id')
check "$(jj log --no-graph -r 'parents(description(substring:"B"))' -T 'commit_id')" "$A_NEW" "eval rebases descendants"

# ---------------------------------------------------------------------------
# C. conflicting patch fails and rolls back
# ---------------------------------------------------------------------------
# recreate upstreams (the earlier upstream was deleted for the cache test)
rm -rf "$WORK/upstream" "$WORK/upstream2"
mkdir -p "$WORK/upstream"
git -C "$WORK/upstream" init -q
git -C "$WORK/upstream" config user.name test
git -C "$WORK/upstream" config user.email test@example.com
printf 'alpha\n' > "$WORK/upstream/a.txt"
printf 'old\n' > "$WORK/upstream/patchme.txt"
git -C "$WORK/upstream" add .
git -C "$WORK/upstream" commit -qm upstream
UP=$(git -C "$WORK/upstream" rev-parse HEAD)
mkdir -p "$WORK/upstream2"
cp -r "$WORK/upstream/." "$WORK/upstream2/"
cd "$WORK/upstream2"
printf 'conflict\n' > patchme.txt
git commit -qam conflict
UP2=$(git -C "$WORK/upstream2" rev-parse HEAD)

new_repo "$WORK/conflict_root"
printf 'root\n' > README.md
mkdir -p patches/foo
printf -- '--- a/third/foo/patchme.txt\n+++ b/third/foo/patchme.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/foo/0001-change.patch
printf '[VENDOR] third/foo %s@%s\n[PATCH] 0001-change.patch\n' "$WORK/upstream2" "$UP2" > patches/foo/series
jj commit --quiet -m base
BEFORE=$(jj log --no-graph -r @ -T 'commit_id')
if "$JJPATCH" apply --series patches/foo/series >/dev/null 2>"$WORK/conflict.err"; then
  fail "conflicting patch should fail"
fi
grep -q 'patch does not apply cleanly' "$WORK/conflict.err" || fail "conflict stderr missing: $(cat "$WORK/conflict.err")"
check "$(jj log --no-graph -r @ -T 'commit_id')" "$BEFORE" "conflict rollback working copy"
[ ! -e third/foo/patchme.txt ] || fail "conflict rollback should remove vendored tree"

# ---------------------------------------------------------------------------
# D. EXEC failure rolls back
# ---------------------------------------------------------------------------
new_repo "$WORK/fail_root"
printf 'root\n' > README.md
mkdir -p patches/foo
printf '[EXEC] false\n' > patches/foo/series
jj commit --quiet -m base
BEFORE=$(jj log --no-graph -r @ -T 'commit_id')
if "$JJPATCH" apply --series patches/foo/series >/dev/null 2>"$WORK/exec.err"; then
  fail "failing exec should fail"
fi
grep -qi 'EXEC command failed' "$WORK/exec.err" || fail "exec stderr missing"
check "$(jj log --no-graph -r @ -T 'commit_id')" "$BEFORE" "exec rollback"

# ---------------------------------------------------------------------------
# E. vendor / exec convenience commands create marker commits
# ---------------------------------------------------------------------------
new_repo "$WORK/alias_root"
printf 'root\n' > README.md
jj commit --quiet -m base
"$JJPATCH" vendor third/foo "$WORK/upstream@$UP" >/dev/null
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[VENDOR] third/foo $WORK/upstream@$UP" "vendor alias marker"
"$JJPATCH" exec 'echo alias > alias.txt' >/dev/null
check "$(cat alias.txt)" "alias" "exec alias file"

# ---------------------------------------------------------------------------
# F. each command records exactly one operation; failures record none
# ---------------------------------------------------------------------------
new_repo "$WORK/op_root"
printf 'old\n' > f.txt
printf 'root\n' > README.md
mkdir -p patches
cat > patches/0001-change.patch <<'EOF'
--- a/f.txt
+++ b/f.txt
@@ -1 +1 @@
-old
+new
EOF
cat > patches/series <<'EOF'
[PATCH] 0001-change.patch
[EXEC] printf 'exec\n' > extra.txt
EOF
jj commit --quiet -m base
ops() { jj op log --no-graph -T 'id.short() ++ "\n"' | wc -l | tr -d ' '; }
BEFORE=$(ops)
"$JJPATCH" apply >/dev/null
check "$(ops)" "$((BEFORE + 1))" "apply records exactly one operation"
check "$(cat f.txt)" "new" "apply added patch"
[ -e extra.txt ] || fail "apply did run exec"

# A single jj undo reverts the whole apply.
jj undo >/dev/null 2>&1
check "$(cat f.txt)" "old" "single undo reverts the whole apply"
[ ! -e extra.txt ] || fail "single undo should remove exec output"

# A failed apply records no operation and restores the working copy.
printf '[EXEC] false\n' > patches/fail-series
# Let jj snapshot the new file first so the working copy is clean relative to
# the repository before measuring what a failed apply records.
jj status >/dev/null 2>&1
BEFORE=$(ops)
if "$JJPATCH" apply --series patches/fail-series >/dev/null 2>"$WORK/op_fail.err"; then
  fail "failing exec should fail"
fi
check "$(ops)" "$BEFORE" "failed apply records no operation"
check "$(cat f.txt)" "old" "failed apply restores working copy"

# eval records one operation.
BEFORE=$(ops)
"$JJPATCH" eval '[EXEC] printf "eval\n" > eval.txt' >/dev/null
check "$(ops)" "$((BEFORE + 1))" "eval records exactly one operation"
check "$(cat eval.txt)" "eval" "eval ran"

# pop records one operation (including writing exported patches into @).
BEFORE=$(ops)
"$JJPATCH" pop --series patches/series >/dev/null
check "$(ops)" "$((BEFORE + 1))" "pop records exactly one operation"
check "$(cat f.txt)" "old" "pop restored base tree"
[ ! -e extra.txt ] || fail "pop should remove exec output"

# ---------------------------------------------------------------------------
# G. workspace marker, pop stripping, and clean of orphaned chains
# ---------------------------------------------------------------------------
new_repo "$WORK/mark_root"
printf 'old\n' > f.txt
mkdir -p patches
cat > patches/0001-change.patch <<'EOF'
preamble line

--- a/f.txt
+++ b/f.txt
@@ -1 +1 @@
-old
+new
EOF
printf '[PATCH] 0001-change.patch\n' > patches/series
jj commit --quiet -m base
BASE=$(jj log --no-graph -r @- -T 'commit_id')
"$JJPATCH" apply >/dev/null
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[PATCH] 0001-change.patch" "marker directive stays first line"
jj log --no-graph -r @- -T 'description' | grep -q '^Jjpatch-Workspace: default$' || fail "missing workspace marker trailer on intermediate commit"

# clean on the active chain must not hide anything.
"$JJPATCH" clean >/dev/null
check "$(jj log --no-graph -r @- -T 'description.first_line()')" "[PATCH] 0001-change.patch" "clean keeps active chain"

"$JJPATCH" pop >/dev/null
grep -q '^preamble line$' patches/0001-change.patch || fail "pop lost patch preamble"
! grep -q 'Jjpatch-Workspace' patches/0001-change.patch || fail "pop left marker in patch file"
check "$(cat patches/series)" "[PATCH] 0001-change.patch" "pop series has no marker"
jj commit --quiet -m 'update patches'

# Create an orphaned marked chain: move @ to the base and abandon the old
# working commit so the pipeline commit becomes a visible head.
"$JJPATCH" apply >/dev/null
OLD_AT=$(jj log --no-graph -r @ -T 'commit_id')
jj new "$BASE" >/dev/null 2>&1
jj abandon "$OLD_AT" >/dev/null 2>&1
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "1" "orphan marker visible before clean"
BEFORE=$(ops)
"$JJPATCH" clean --workspace other >/dev/null
check "$(ops)" "$BEFORE" "clean with nothing to hide records no operation"
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "1" "clean --workspace other leaves markers"
BEFORE=$(ops)
"$JJPATCH" clean --workspace default >/dev/null
check "$(ops)" "$((BEFORE + 1))" "clean records exactly one operation"
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "0" "clean hides orphaned workspace markers"

# ---------------------------------------------------------------------------
# H. eval --replace: regenerate a step, re-run EXEC, ignore recursive PATCH
# ---------------------------------------------------------------------------
new_repo "$WORK/replace_root"
printf 'root\n' > README.md
jj commit --quiet -m base
"$JJPATCH" eval '[EXEC] printf "one\n" > x.txt' >/dev/null
"$JJPATCH" eval '[EXEC] cp x.txt y.txt' >/dev/null
E1=$(jj log --no-graph -r @-- -T 'change_id')
E2=$(jj log --no-graph -r @- -T 'change_id')
BEFORE=$(ops)
"$JJPATCH" eval --replace @-- '[EXEC] printf "two\n" > x.txt' >/dev/null
check "$(ops)" "$((BEFORE + 1))" "eval --replace records exactly one operation"
check "$(cat x.txt)" "two" "eval --replace regenerates target EXEC"
check "$(cat y.txt)" "two" "eval --replace re-runs descendant EXEC"
check "$(jj log --no-graph -r @-- -T 'change_id')" "$E1" "eval --replace keeps target change id"
check "$(jj log --no-graph -r @- -T 'change_id')" "$E2" "eval --replace keeps descendant change id"
jj evolog -r @-- --no-graph -T 'commit.description().first_line() ++ "\n"' > "$WORK/evolog.txt"
grep -q 'printf "one' "$WORK/evolog.txt" || fail "eval --replace did not record predecessor evolution"

# No-argument eval = --replace @- with the existing directive.
"$JJPATCH" eval >/dev/null
check "$(cat y.txt)" "two" "eval with no args regenerates @-"

# Failed descendant EXEC becomes a conflict, still recording one operation.
BEFORE=$(ops)
if "$JJPATCH" eval --replace @- '[EXEC] false' >/dev/null 2>"$WORK/exec_conflict.err"; then
  fail "failing EXEC replace should exit non-zero"
fi
check "$(ops)" "$((BEFORE + 1))" "failed EXEC replace still records one operation"
check "$(jj log --no-graph -r @- -T 'if(conflict,"conflict","clean")')" "conflict" "failed EXEC creates a jj conflict"
jj log --no-graph -r @- -T 'description' | grep -q 'Jjpatch-Failed: exec' || fail "failed EXEC missing trailer"
[ -e .jjpatch/exec-failed-2 ] || fail "failed EXEC missing sentinel in working copy"
"$JJPATCH" eval --replace @- '[EXEC] printf "fixed\n" > y.txt' >/dev/null
check "$(cat y.txt)" "fixed" "eval --replace after conflict fixes the step"
check "$(jj log --no-graph -r @- -T 'if(conflict,"conflict","clean")')" "clean" "fixing clears the conflict"

# Recursive PATCH is not re-applied strictly; it is 3-way rebased.
new_repo "$WORK/replace_patch_root"
mkdir patches
cat > patches/0001.patch <<'EOF'
--- a/src.txt
+++ b/src.txt
@@ -1 +1 @@
-one
+two
EOF
printf '[EXEC] printf "one\\n" > src.txt\n[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
PATCH_CHANGE=$(jj log --no-graph -r @- -T 'change_id')
"$JJPATCH" eval --replace @-- '[EXEC] printf "two\n" > src.txt' >/dev/null
check "$(cat src.txt)" "two" "recursive PATCH three-way rebased"
check "$(jj log --no-graph -r @- -T 'change_id')" "$PATCH_CHANGE" "recursive PATCH keeps change id"
check "$(jj log --no-graph -r @- -T 'if(conflict,"conflict","clean")')" "clean" "recursive PATCH merge is clean"

# Recursive VENDOR re-vendors; descendant EXEC re-runs.
mkdir -p "$WORK/vup"
git -C "$WORK/vup" init -q
git -C "$WORK/vup" config user.name test
git -C "$WORK/vup" config user.email test@example.com
printf 'v1\n' > "$WORK/vup/a.txt"
git -C "$WORK/vup" add .
git -C "$WORK/vup" commit -qm v1
V1=$(git -C "$WORK/vup" rev-parse HEAD)
printf 'v2\n' > "$WORK/vup/a.txt"
git -C "$WORK/vup" commit -qam v2
V2=$(git -C "$WORK/vup" rev-parse HEAD)
new_repo "$WORK/replace_vendor_root"
mkdir patches
printf '[VENDOR] third/foo %s@%s\n[EXEC] cp third/foo/a.txt copy.txt\n' "$WORK/vup" "$V1" > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
check "$(cat copy.txt)" "v1" "vendor replace setup"
VENDOR_CHANGE=$(jj log --no-graph -r @-- -T 'change_id')
"$JJPATCH" eval --replace @-- "[VENDOR] third/foo $WORK/vup@$V2" >/dev/null
check "$(cat third/foo/a.txt)" "v2" "eval --replace re-vendors target"
check "$(cat copy.txt)" "v2" "eval --replace re-runs EXEC after VENDOR"
check "$(jj log --no-graph -r @-- -T 'change_id')" "$VENDOR_CHANGE" "vendor replace keeps change id"

# ---------------------------------------------------------------------------
# I. global --series; only pop creates the series file
# ---------------------------------------------------------------------------
new_repo "$WORK/series_root"
printf 'old\n' > src.txt
mkdir -p patches/sub
printf -- '--- a/src.txt\n+++ b/src.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/sub/0001.patch
printf '[PATCH] 0001.patch\n' > patches/sub/series
jj commit --quiet -m base
"$JJPATCH" --series patches/sub/series apply >/dev/null
check "$(cat src.txt)" "new" "global --series apply"

new_repo "$WORK/series_eval_root"
printf 'old\n' > src.txt
mkdir -p patches/sub
printf -- '--- a/src.txt\n+++ b/src.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/sub/0001.patch
printf '[PATCH] 0001.patch\n' > patches/sub/series
jj commit --quiet -m base
"$JJPATCH" --series patches/sub/series eval '[PATCH] 0001.patch' >/dev/null
check "$(cat src.txt)" "new" "eval PATCH path relative to series dir"

new_repo "$WORK/no_series_root"
printf 'root\n' > README.md
jj commit --quiet -m base
if "$JJPATCH" apply >/dev/null 2>&1; then fail "apply should require series file"; fi
if "$JJPATCH" status >/dev/null 2>&1; then fail "status should require series file"; fi
if "$JJPATCH" eval '[PATCH] x.patch' >/dev/null 2>&1; then fail "eval PATCH should require series file"; fi
[ ! -e patches/series ] || fail "eval must not create series file"
"$JJPATCH" exec 'echo hi > hi.txt' >/dev/null
[ ! -e patches/series ] || fail "exec must not create series file"
"$JJPATCH" pop >/dev/null
[ -f patches/series ] || fail "pop should create series file"

# ---------------------------------------------------------------------------
# J. vendor-rebase convenience command
# ---------------------------------------------------------------------------
new_repo "$WORK/vendor_rebase_root"
mkdir patches
printf '[VENDOR] third/foo %s@%s\n[EXEC] cp third/foo/a.txt copy.txt\n' "$WORK/vup" "$V1" > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
check "$(cat copy.txt)" "v1" "vendor-rebase setup"
VR_CHANGE=$(jj log --no-graph -r @-- -T 'change_id')
"$JJPATCH" vendor-rebase third/foo "$V2" >/dev/null
check "$(cat third/foo/a.txt)" "v2" "vendor-rebase updates vendor tree"
check "$(cat copy.txt)" "v2" "vendor-rebase re-runs descendant EXEC"
check "$(jj log --no-graph -r @-- -T 'change_id')" "$VR_CHANGE" "vendor-rebase keeps vendor change id"
if "$JJPATCH" vendor-rebase third/nope "$V2" >/dev/null 2>&1; then
  fail "vendor-rebase should fail for unknown vendor dir"
fi

# Omitting the revision leaves the directive unpinned and resolves HEAD.
new_repo "$WORK/vendor_rebase_head_root"
mkdir patches
printf '[VENDOR] third/foo %s@%s\n' "$WORK/vup" "$V1" > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
"$JJPATCH" vendor-rebase third/foo >/dev/null
check "$(cat third/foo/a.txt)" "v2" "vendor-rebase without rev resolves HEAD"
jj log --no-graph -r @- -T 'description.first_line()' | grep -q "@$V2$" || fail "vendor-rebase did not pin resolved HEAD"

# Explicitly replaced PATCH uses strict apply from the current patch file.
new_repo "$WORK/replace_active_patch_root"
printf 'old\n' > src.txt
mkdir patches
printf -- '--- a/src.txt\n+++ b/src.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/0001.patch
printf '[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
AP_PATCH_CHANGE=$(jj log --no-graph -r @- -T 'change_id')
printf -- '--- a/src.txt\n+++ b/src.txt\n@@ -1 +1 @@\n-old\n+newer\n' > patches/0001.patch
"$JJPATCH" --series patches/series eval --replace @- '[PATCH] 0001.patch' >/dev/null
check "$(cat src.txt)" "newer" "explicit PATCH replace re-applies patch"
check "$(jj log --no-graph -r @- -T 'change_id')" "$AP_PATCH_CHANGE" "explicit PATCH replace keeps change id"
check "$(jj log --no-graph -r @- -T 'if(conflict,"conflict","clean")')" "clean" "explicit PATCH replace is clean"

# ---------------------------------------------------------------------------
# K. abandon semantics: auto-clean, unmarked-head cleanup, ownership, pop edits
# ---------------------------------------------------------------------------
new_repo "$WORK/autoclean_root"
printf 'old\n' > f.txt
mkdir patches
printf -- '--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/0001.patch
printf '[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
AC_BASE=$(jj log --no-graph -r @- -T 'commit_id')
"$JJPATCH" apply >/dev/null
jj new "$AC_BASE" >/dev/null 2>&1
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "1" "stray chain present before apply"
BEFORE=$(ops)
"$JJPATCH" apply >/dev/null
check "$(ops)" "$((BEFORE + 1))" "apply with auto-clean records one operation"
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "1" "apply auto-cleans stray chains"
check "$(cat f.txt)" "new" "apply after auto-clean"

new_repo "$WORK/abandon_clean_root"
printf 'old\n' > f.txt
mkdir patches
printf -- '--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/0001.patch
printf '[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
CL_BASE=$(jj log --no-graph -r @- -T 'commit_id')
"$JJPATCH" apply >/dev/null
jj new "$CL_BASE" >/dev/null 2>&1
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "1" "stray chain under unmarked head"
BEFORE=$(ops)
"$JJPATCH" clean >/dev/null
check "$(ops)" "$((BEFORE + 1))" "clean records one operation"
check "$(jj log --no-graph -r 'description(substring:"Jjpatch-Workspace: default")' -T 'change_id ++ "\n"' | wc -l | tr -d ' ')" "0" "clean abandons chain under unmarked head"

new_repo "$WORK/owner_root"
printf 'old\n' > f.txt
mkdir patches
printf -- '--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/0001.patch
printf '[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
OTHER_DESC=$(printf '[PATCH] 0001.patch\n\nJjpatch-Workspace: other')
jj describe -r @- -m "$OTHER_DESC" >/dev/null 2>&1
if "$JJPATCH" pop >/dev/null 2>&1; then fail "pop should refuse another workspace's chain"; fi
if "$JJPATCH" status >/dev/null 2>&1; then fail "status should refuse another workspace's chain"; fi

new_repo "$WORK/pop_edits_root"
printf 'old\n' > f.txt
printf 'keep\n' > README.md
mkdir patches
printf -- '--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-old\n+new\n' > patches/0001.patch
printf '[PATCH] 0001.patch\n' > patches/series
jj commit --quiet -m base
"$JJPATCH" apply >/dev/null
printf 'edited\n' > README.md
"$JJPATCH" pop >/dev/null
check "$(cat README.md)" "edited" "pop preserves working-copy edits"
check "$(cat f.txt)" "old" "pop reverts the applied patch"

echo "smoke tests passed"
