#!/usr/bin/env bash
set -euo pipefail

sha=${1:?usage: wait-main-checks.sh SHA}
# Explicit repository; no implicit inference from the checkout/remote.
repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required (owner/repo)}
[[ $repo == */* ]] || { echo "GITHUB_REPOSITORY must be owner/repo, got '$repo'" >&2; exit 1; }
required=(check coverage advisories tlc)
deadline=$((SECONDS + 2700))

while :; do
  json=$(gh api "repos/$repo/commits/$sha/check-runs?per_page=100")
  pending=()
  failed=()
  for name in "${required[@]}"; do
    row=$(jq -r --arg name "$name" '
      [.check_runs[] | select(.name == $name)] | sort_by(.id) | last // empty |
      [.status, (.conclusion // "")] | @tsv
    ' <<<"$json")
    if [[ -z $row ]]; then
      pending+=("$name:missing")
      continue
    fi
    status=${row%%$'\t'*}
    conclusion=${row#*$'\t'}
    if [[ $status != completed ]]; then
      pending+=("$name:$status")
    elif [[ $conclusion != success ]]; then
      failed+=("$name:$conclusion")
    fi
  done
  if ((${#failed[@]})); then
    printf 'required check failed: %s\n' "${failed[@]}" >&2
    exit 1
  fi
  if ((${#pending[@]} == 0)); then
    echo "required checks passed for $sha"
    exit 0
  fi
  if ((SECONDS >= deadline)); then
    printf 'timed out waiting for required checks: %s\n' "${pending[@]}" >&2
    exit 1
  fi
  printf 'waiting for required checks: %s\n' "${pending[@]}"
  sleep 30
done
