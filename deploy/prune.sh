#!/usr/bin/env bash
# llmux2-prune.service: regenerate the gateway config without swept dead
# routes and deploy it through the normal slot-swap path.
#
# This wrapper is a release artifact installed by llmux2-autodeploy at
# ~/llmux2/bin/llmux2-prune.sh together with ~/llmux2/bin/llmux2-prune.sh.sha256.
# The startup self-check compares this file's bytes with that hash and refuses
# to run on a mismatch, so a box cannot drift back to an older contract (or a
# local fork of this script) without reinstalling it from a release.
#
# The producer's snapshot must carry a manifest beside it, which states when
# the input was observed, which source produced it, and which models,
# deployments and credentials it covers. The freshness step refuses a missing,
# stale, or serving-inconsistent manifest before the import runs. This wrapper
# does not choose how the snapshot is produced; it only refuses an input whose
# producer did not state its observation and coverage.
#
# The site's importer arguments live in ~/llmux2/import.env as a bash array —
# the same supplemental flags the original import used (e.g.
# --omniroute-fallback, --nous-state, --kilo-free-models), so a prune
# regenerates the same catalog, not a smaller one:
#   IMPORT_FLAGS=(--omniroute-fallback http://127.0.0.1:8410/v1 ...)
#
# ~/llmux2/site.toml carries the site's overlay (extra [server]/[routing]
# settings and site-added credentials/models the export does not carry);
# without it a prune would silently drop them. Create an empty file when
# the site has no overlay.
#
# ~/llmux2/site-patch.toml declares the extra deployments the site attaches to
# specific models. It is applied by `llmux2-deploy site-patch`, which fails when
# the anchor model is missing instead of skipping or appending the block
# somewhere else. A file with `schema_version = 1` and no [[patch]] entries is
# a valid no-op, so this file is required even when the site adds no legs.
#
# ~/llmux2/producer.env is optional. When present it declares the snapshot
# producer's name and prerequisites; the wrapper proves them before it touches
# any input, so a missing container, image, DB or key is a named failure here
# rather than an opaque error from a systemd ExecStartPre step.
#
# No step here executes a container. The box's untracked helpers are hard
# failures instead: filter-export.py (which rewrote a connection key from a
# secret file), site-patch.py (which appended a block when its anchor was
# missing and exited 0), apply-runtime-state.sh (which skipped a credential the
# admin API did not know) and sync-ci2-models.sh (which re-derived
# allowed_models through the retired `omniroute` container, which no longer
# exists). Each behavior belongs in tracked data or the importer's own output.
set -euo pipefail

dir="$HOME/llmux2"

fail() {
    echo "llmux2-prune: $1" >&2
    exit 1
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        fail "no sha256 tool (sha256sum or shasum) to verify the released wrapper"
    fi
}

# This process must be running the released bytes. A missing hash is a failure
# too: without it there is no proof which contract this box runs.
verify_released_wrapper() {
    local expected="$dir/bin/llmux2-prune.sh.sha256"
    [[ -f "$expected" ]] || fail "no released wrapper hash at $expected; reinstall the wrapper from a release before running prune"
    local want actual
    want="$(tr -d '[:space:]' < "$expected")"
    [[ -n "$want" ]] || fail "released wrapper hash at $expected is empty"
    actual="$(sha256_of "${BASH_SOURCE[0]}")"
    [[ "$want" == "$actual" ]] || fail "wrapper ${BASH_SOURCE[0]} is not the released file (sha256 $actual, release $want); reinstall it from a release"
}

# When producer.env declares how this site produces the snapshot, prove its
# prerequisites before the import can read a stale, absent or unfresh file.
# The declared names are the site's; the wrapper never chooses a source.
check_producer() {
    local env_file="$dir/producer.env"
    [[ -f "$env_file" ]] || return 0
    # shellcheck source=/dev/null
    source "$env_file"
    local variable path
    if [[ -n "${PRODUCER_CONTAINER:-}" ]]; then
        command -v podman >/dev/null 2>&1 || fail "producer declares container $PRODUCER_CONTAINER but podman is not installed"
        podman container exists "$PRODUCER_CONTAINER" >/dev/null 2>&1 || fail "producer container $PRODUCER_CONTAINER does not exist; produce the snapshot before prune"
    fi
    if [[ -n "${PRODUCER_IMAGE:-}" ]]; then
        command -v podman >/dev/null 2>&1 || fail "producer declares image $PRODUCER_IMAGE but podman is not installed"
        podman image exists "$PRODUCER_IMAGE" >/dev/null 2>&1 || fail "producer image $PRODUCER_IMAGE is not present; produce the snapshot before prune"
    fi
    for variable in PRODUCER_DB PRODUCER_KEY; do
        path="${!variable:-}"
        [[ -n "$path" ]] || continue
        [[ -r "$path" ]] || fail "producer input $variable=$path is missing or unreadable; produce the snapshot before prune"
    done
}

use_legacy_export() {
    [[ -z "${LLMUX_IMPORT_SNAPSHOT:-}" && ! -e "$dir/export.snapshot.json" && -f "$dir/export.json" ]]
}

snapshot_uses_legacy_export() {
    local snapshot="${LLMUX_IMPORT_SNAPSHOT:-$dir/export.snapshot.json}"
    [[ "$snapshot" == "$dir/export.json" || "$snapshot" -ef "$dir/export.json" ]]
}

# The file the importer actually reads, when the site names it in
# IMPORT_FLAGS as `--input PATH` or `--input=PATH`. The environment default is
# a different file here, so holding the drift against it would bind the plan
# to bytes the import never consumed.
flags_snapshot() {
    local index
    for ((index = 0; index < ${#IMPORT_FLAGS[@]}; index++)); do
        case "${IMPORT_FLAGS[index]}" in
            --input=*)
                printf '%s' "${IMPORT_FLAGS[index]#--input=}"
                return 0
                ;;
            --input)
                ((index + 1 < ${#IMPORT_FLAGS[@]})) || return 1
                printf '%s' "${IMPORT_FLAGS[index + 1]}"
                return 0
                ;;
        esac
    done
    return 1
}

shred_legacy_export() {
    if use_legacy_export; then
        if [[ "$(stat -c %h -- "$dir/export.json" 2>/dev/null)" == 1 ]] && command -v shred >/dev/null; then
            shred -u "$dir/export.json" 2>/dev/null || rm -f "$dir/export.json"
        else
            rm -f "$dir/export.json"
        fi
        # The statement about those bytes goes with them: a leftover manifest
        # would describe a file nobody produced.
        rm -f "$dir/export.json.manifest.json"
    fi
}

# The box ran four helper scripts that are not in the release. A release
# install would drop them, and two of them hide a failure when the thing they
# touch is gone: apply-runtime-state.sh re-applied a credential's disabled
# state through the admin API and skipped when the id was absent, and
# sync-ci2-models.sh re-derived allowed_models through the retired `omniroute`
# container, which no longer exists. A step that depends on an absent container
# must never reach exit 0, so their presence is a named failure here instead.
# Each hook's behavior belongs in tracked data or in the importer's own output.
# Scripts the producer owns (dump-omniroute.js) are not in this list: the input
# source is still a user decision.
refuse_hook() {
    case "$1" in
        filter-export.py)
            fail "untracked input filter $dir/$1 is still installed; it rewrote a connection key from a secret file. Declare its rules as importer flags in $dir/import.env and remove it, otherwise the filter would be dropped silently"
            ;;
        site-patch.py)
            fail "untracked site postprocessor $dir/$1 is still installed; declare its blocks in $dir/site-patch.toml and remove it, otherwise its hooks would be dropped silently"
            ;;
        apply-runtime-state.sh)
            fail "untracked post-deploy hook $dir/$1 is still installed; it re-applied a credential's disabled state through the admin API and skipped when the id was absent. Declare disabled = true on that credential in $dir/site.toml and remove the hook"
            ;;
        sync-ci2-models.sh)
            fail "untracked post-deploy hook $dir/$1 is still installed; it re-derived allowed_models through the retired omniroute container, which does not exist and whose database this path must not read. Remove the hook; the catalog is the importer's tracked output"
            ;;
        *)
            fail "untracked helper $dir/$1 is installed; this wrapper runs no postprocessor outside the release, so a helper whose presence a release install would drop cannot stay here"
            ;;
    esac
}

refuse_untracked_hooks() {
    local hook
    for hook in "$dir"/*.py "$dir"/*.sh; do
        [[ -e "$hook" ]] || continue
        refuse_hook "${hook##*/}"
    done
}

verify_released_wrapper

check_producer

trap shred_legacy_export EXIT
IMPORT_FLAGS=()
# shellcheck source=/dev/null
[[ -f "$dir/import.env" ]] && source "$dir/import.env"

refuse_untracked_hooks

if snapshot_uses_legacy_export; then
    echo "llmux2-prune: export.json is reserved for the transient export; use a separate snapshot file" >&2
    trap - EXIT
    exit 1
fi

import_args=()
if use_legacy_export; then
    import_args+=(--input "$dir/export.json")
else
    export LLMUX_IMPORT_SNAPSHOT="${LLMUX_IMPORT_SNAPSHOT:-$dir/export.snapshot.json}"
fi

[[ -f "$dir/dead-models.json" ]] || { echo "llmux2-prune: no sweep output yet; nothing to do"; exit 0; }

[[ -f "$dir/site.toml" ]] || fail "no site overlay at $dir/site.toml; create it (an empty file is a valid no-op)"
[[ -f "$dir/site-patch.toml" ]] || fail "no site patch at $dir/site-patch.toml; create it with schema_version = 1 (no [[patch]] entries is a valid no-op)"

# The deploy gate rejects a config whose listen differs from the installed
# one; read the deployed address back from active.json instead of hardcoding.
listen="$(grep -o '"listen": *"[^"]*"' "$dir/active.json" | head -1 | sed 's/.*"\([^"]*\)"$/\1/' || true)"
[[ -n "$listen" ]] || fail "no deployed listen in $dir/active.json"
slot="$(grep -o '"slot": *"[ab]"' "$dir/active.json" | head -1 | sed 's/.*"\([ab]\)"$/\1/' || true)"
[[ -n "$slot" ]] || fail "no deployed slot in $dir/active.json"
trusted="$dir/llmux-$slot.toml"
[[ -f "$trusted" ]] || fail "no active slot config at $trusted"

# Resolve the file the importer will read and prove it is fresh and covers the
# served inventory before the candidate is removed or the import starts.
source_snapshot="${LLMUX_IMPORT_SNAPSHOT:-$dir/export.snapshot.json}"
if use_legacy_export; then
    source_snapshot="$dir/export.json"
fi
if explicit_snapshot="$(flags_snapshot)"; then
    source_snapshot="$explicit_snapshot"
fi
[[ -f "$source_snapshot" ]] || fail "no import snapshot at $source_snapshot; produce one before prune"
"$dir/bin/llmux2-deploy" freshness \
    --snapshot "$source_snapshot" \
    --config "$trusted" \
    --now "$(date +%s)" \
    --max-age "${LLMUX_SNAPSHOT_MAX_AGE_SECONDS:-86400}"

# Only the candidate config is removed: deploy atomically copies it to the
# idle slot, and the shared secrets directory stays live — the importer
# reuses identical secret files and aborts on any that differ.
rm -f "$dir/llmux-next.toml"
import_args+=(
    --output "$dir/llmux-next.toml"
    --secrets-dir "$dir/secrets"
    --exclude-models "$dir/dead-models.json"
    --listen "$listen"
    --overlay "$dir/site.toml"
    --trusted-config "$trusted"
)
if ((${#IMPORT_FLAGS[@]})); then
    import_args+=("${IMPORT_FLAGS[@]}")
fi
"$dir/bin/llmux-import" "${import_args[@]}"

# Site blocks are applied by declared data, and a missing anchor stops the
# run instead of appending or skipping the block silently.
"$dir/bin/llmux2-deploy" site-patch --config "$dir/llmux-next.toml" --patch "$dir/site-patch.toml"

# Hold the billing classes that drifted from the served slot where the served
# class cannot send a free-only request to a leg that now costs money, so the
# deploy gate needs no acknowledgement for those legs and a regenerated catalog
# is never admitted with a class nobody reviewed. A leg whose served class
# could carry a free-only request and whose candidate class spends money is
# left at the candidate class and recorded as unheld_needs_ack: the gate then
# demands --ack-billing-change for it and this run stops before the swap. The
# step also records the held plan and the build inputs it consumed; a failure
# stops the run before the swap.
hold_args=(
    hold-drift
    --config "$dir/llmux-next.toml"
    --observed-at "$(date +%s)"
    --snapshot "$source_snapshot"
    --site "$dir/site.toml"
    --dead-models "$dir/dead-models.json"
    --importer "$dir/bin/llmux-import"
)
if [[ -f "$dir/import.env" ]]; then
    hold_args+=(--import-env "$dir/import.env")
fi
"$dir/bin/llmux2-deploy" "${hold_args[@]}"

# A short canary window keeps the old slot sharing the port while the new
# slot proves stable; a bad regenerated config never takes the port alone.
"$dir/bin/llmux2-deploy" deploy --binary "$dir/bin/llmux-server" --config "$dir/llmux-next.toml" --canary 300
