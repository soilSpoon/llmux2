#!/usr/bin/env bash
# Non-operational regression test for wait-main-checks.sh.
# Uses a stub `gh` (and `sleep`); no network, no real repository, no production.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
script="$here/wait-main-checks.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/bin" "$work/norepo"
cat >"$work/bin/gh" <<'STUB'
#!/bin/sh
echo "$@" >>"$GH_CALLED_LOG"
api=""
for a in "$@"; do
  case "$a" in
    repos/*) api=$a ;;
  esac
done
case "$api" in
  repos/{owner}/*|repos/*/{repo}/*)
    echo "gh stub: literal placeholder not substituted: $api" >&2
    exit 1
    ;;
esac
repo=$(printf '%s' "$api" | sed -n 's|^repos/\([^/]*\)/\([^/]*\)/.*|\1/\2|p')
if [ "$repo" != "$EXPECT_REPO" ]; then
  echo "gh stub: repo not found: $repo" >&2
  exit 1
fi
cat "$GH_RESPONSE_FILE"
STUB
cat >"$work/bin/sleep" <<'STUB'
#!/bin/sh
exit 0
STUB
chmod +x "$work/bin/gh" "$work/bin/sleep"

fail=0
checks='"check","coverage","advisories","tlc"'
ok_json() { # $1 sha
  printf '{"check_runs":[{"id":1,"name":"check","status":"completed","conclusion":"success"},{"id":2,"name":"coverage","status":"completed","conclusion":"success"},{"id":3,"name":"advisories","status":"completed","conclusion":"success"},{"id":4,"name":"tlc","status":"completed","conclusion":"success"}]}' >"$work/resp.json"
}
failed_json() {
  printf '{"check_runs":[{"id":1,"name":"check","status":"completed","conclusion":"failure"},{"id":2,"name":"coverage","status":"completed","conclusion":"success"},{"id":3,"name":"advisories","status":"completed","conclusion":"success"},{"id":4,"name":"tlc","status":"completed","conclusion":"success"}]}' >"$work/resp.json"
}
pending_json() {
  printf '{"check_runs":[{"id":1,"name":"check","status":"in_progress","conclusion":null},{"id":2,"name":"coverage","status":"completed","conclusion":"success"},{"id":3,"name":"advisories","status":"completed","conclusion":"success"},{"id":4,"name":"tlc","status":"completed","conclusion":"success"}]}' >"$work/resp.json"
}

run() { # name, then env assignments..., then -- , args
  name=$1; shift
  envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done
  shift
  ( cd "$work/norepo" && env -i PATH="$work/bin:/usr/bin:/bin" \
      HOME="$work" GH_CALLED_LOG="$work/called" GH_RESPONSE_FILE="$work/resp.json" \
      GH_TOKEN=dummy EXPECT_REPO=soilSpoon/llmux2 "${envs[@]}" \
      bash "$script" "$@" ) >"$work/out" 2>"$work/err"
  rc=$?
  return $rc
}

expect_rc() { # name expected actual
  if [ "$2" != "$3" ]; then echo "FAIL $1: rc=$3 want=$2"; sed 's/^/    /' "$work/err" >&2; fail=1; else echo "ok $1"; fi
}

sha=0123456789abcdef0123456789abcdef01234567

# 1. missing GITHUB_REPOSITORY -> early failure, gh never called
: >"$work/called"; ok_json
run missing-repo -- "$sha"; rc=$?
expect_rc missing-repo 1 "$rc"
if [ -s "$work/called" ]; then echo "FAIL missing-repo: gh was called"; cat "$work/called" >&2; fail=1; else echo "ok missing-repo-no-gh-call"; fi

# 2. empty GITHUB_REPOSITORY -> early failure, gh never called
: >"$work/called"
run empty-repo GITHUB_REPOSITORY= -- "$sha"; rc=$?
expect_rc empty-repo 1 "$rc"
if [ -s "$work/called" ]; then echo "FAIL empty-repo: gh was called"; fail=1; else echo "ok empty-repo-no-gh-call"; fi

# 3. correct repo + intended SHA + all required checks success -> pass; real call path
: >"$work/called"; ok_json
run correct GITHUB_REPOSITORY=soilSpoon/llmux2 -- "$sha"; rc=$?
expect_rc correct 0 "$rc"
calls=$(cat "$work/called" 2>/dev/null || true)
want="repos/soilSpoon/llmux2/commits/$sha/check-runs?per_page=100"
case "$calls" in
  *"$want"*) echo "ok correct-call-path" ;;
  *) echo "FAIL correct-call-path: want '$want' got: $calls"; fail=1 ;;
esac
case "$calls" in
  *'{owner}'*|*'{repo}'*) echo "FAIL literal-placeholder"; fail=1 ;;
  *) echo "ok no-literal-placeholder" ;;
esac
if grep -q 'required checks passed' "$work/out"; then echo "ok success-message"; else echo "FAIL success-message"; sed 's/^/    /' "$work/out" >&2; fail=1; fi

# 4. wrong repo value -> real call path with wrong repo; non-zero; no implicit fallback
: >"$work/called"; ok_json
run wrong-repo GITHUB_REPOSITORY=wrong/repo -- "$sha"; rc=$?
expect_rc wrong-repo 1 "$rc"
case "$(cat "$work/called" 2>/dev/null || true)" in
  *"repos/wrong/repo/commits/$sha/check-runs"*) echo "ok wrong-repo-call-path" ;;
  *) echo "FAIL wrong-repo-call-path"; cat "$work/called" >&2; fail=1 ;;
esac

# 5. implicit inference removed: no GH_REPO/git remote, only explicit env matters
: >"$work/called"; ok_json
run no-inference GH_REPO=soilSpoon/llmux2 -- "$sha"; rc=$?
expect_rc no-inference 1 "$rc"
if [ -s "$work/called" ]; then echo "FAIL no-inference: gh called without GITHUB_REPOSITORY"; fail=1; else echo "ok no-implicit-inference"; fi

# 6. intended SHA + a failed required check -> non-zero
: >"$work/called"; failed_json
run failed GITHUB_REPOSITORY=soilSpoon/llmux2 -- "$sha"; rc=$?
expect_rc failed-check 1 "$rc"

# 7. intended SHA + pending required check -> keeps waiting, never reports success
#    (stubbed sleep + unchanging response would loop; bound it with `timeout`.)
: >"$work/called"; pending_json
( cd "$work/norepo" && timeout 5 env -i PATH="$work/bin:/usr/bin:/bin" HOME="$work" \
    GH_CALLED_LOG="$work/called" GH_RESPONSE_FILE="$work/resp.json" GH_TOKEN=dummy \
    EXPECT_REPO=soilSpoon/llmux2 GITHUB_REPOSITORY=soilSpoon/llmux2 \
    bash "$script" "$sha" ) >"$work/out" 2>"$work/err"
rc=$?
if [ "$rc" = 0 ]; then echo "FAIL pending-check reported success"; fail=1; else echo "ok pending-not-success rc=$rc"; fi
if grep -q 'required checks passed' "$work/out"; then echo "FAIL pending printed success"; fail=1; else echo "ok pending-no-success-message"; fi

if [ "$fail" != 0 ]; then echo "wait-main-checks.test.sh FAILED"; exit 1; fi
echo "wait-main-checks.test.sh PASSED"
