#!/usr/bin/env bash
set -euo pipefail

sha=${1:?usage: publish-autodeploy-release.sh SHA RUN_ID DIST_DIR}
run_id=${2:?usage: publish-autodeploy-release.sh SHA RUN_ID DIST_DIR}
dist=${3:?usage: publish-autodeploy-release.sh SHA RUN_ID DIST_DIR}
tag=main-autodeploy
repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}
tarball="$dist/llmux2-$sha-aarch64-linux-gnu.tar.gz"
inner_manifest="$dist/llmux2-$sha-aarch64-linux-gnu/manifest.json"
[[ -f $tarball ]] || { echo "missing $tarball" >&2; exit 1; }
[[ -f $inner_manifest ]] || { echo "missing $inner_manifest" >&2; exit 1; }

current=$(gh api "repos/$repo/commits/main" --jq .sha)
if [[ $current != "$sha" ]]; then
  echo "not publishing latest manifest for $sha: main is now $current"
  exit 0
fi

if ! gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  gh release create "$tag" --repo "$repo" --title "Main autodeploy candidates" \
    --notes "Rolling machine-readable release assets for trusted main deployment candidates. Tags are infrastructure metadata; the manifest and workflow-run validation are authoritative." \
    --prerelease --latest=false
fi

rolling_tarball="$dist/llmux2-main-aarch64-linux-gnu.tar.gz"
cp "$tarball" "$rolling_tarball"
# Keep the release small and bounded: the audit artifact remains the immutable
# workflow artifact, while the host consumes this one rolling tarball whose
# hash is pinned by latest.json.
gh release upload "$tag" "$rolling_tarball" --repo "$repo" --clobber

tar_sha=$(sha256sum "$rolling_tarball" | awk '{print $1}')
tar_size=$(stat -c %s "$rolling_tarball")
latest="$dist/latest.json"
jq -n \
  --arg schema "1" \
  --arg sha "$sha" \
  --arg run_id "$run_id" \
  --arg tar_name "$(basename "$rolling_tarball")" \
  --arg tar_sha "$tar_sha" \
  --argjson tar_size "$tar_size" \
  --slurpfile inner "$inner_manifest" '
  {
    schema_version: ($schema | tonumber),
    commit_sha: $sha,
    workflow_run_id: ($run_id | tonumber),
    workflow_path: ".github/workflows/deploy-release.yml",
    required_checks: ["check", "coverage", "advisories", "tlc"],
    tarball: {name: $tar_name, sha256: $tar_sha, size: $tar_size},
    files: $inner[0].files,
    systemd_files: $inner[0].systemd_files
  }' > "$latest"

# Publish the mutable pointer only after the rolling tarball for this commit
# is present. Consumers validate both the commit and workflow run.
gh release upload "$tag" "$latest" --repo "$repo" --clobber
echo "published autodeploy manifest for $sha"
