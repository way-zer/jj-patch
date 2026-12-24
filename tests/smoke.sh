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

echo "smoke tests passed"
