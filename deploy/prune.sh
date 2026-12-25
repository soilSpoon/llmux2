#!/usr/bin/env bash
# llmux2-prune.service: regenerate the gateway config without swept dead
# routes and deploy it through the normal slot-swap path.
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
set -euo pipefail

dir="$HOME/llmux2"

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
    fi
}

trap shred_legacy_export EXIT
IMPORT_FLAGS=()
# shellcheck source=/dev/null
[[ -f "$dir/import.env" ]] && source "$dir/import.env"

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

[[ -f "$dir/site.toml" ]] || { echo "llmux2-prune: no site overlay at $dir/site.toml" >&2; exit 1; }

# The deploy gate rejects a config whose listen differs from the installed
# one; read the deployed address back from active.json instead of hardcoding.
listen="$(grep -o '"listen": *"[^"]*"' "$dir/active.json" | head -1 | sed 's/.*"\([^"]*\)"$/\1/')"
[[ -n "$listen" ]] || { echo "llmux2-prune: no deployed listen in $dir/active.json" >&2; exit 1; }
slot="$(grep -o '"slot": *"[ab]"' "$dir/active.json" | head -1 | sed 's/.*"\([ab]\)"$/\1/')"
[[ -n "$slot" ]] || { echo "llmux2-prune: no deployed slot in $dir/active.json" >&2; exit 1; }
trusted="$dir/llmux-$slot.toml"
[[ -f "$trusted" ]] || { echo "llmux2-prune: no active slot config at $trusted" >&2; exit 1; }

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

# Hold the billing classes that drifted from the served slot where the served
# class cannot send a free-only request to a leg that now costs money, so the
# deploy gate needs no acknowledgement for those legs and a regenerated catalog
# is never admitted with a class nobody reviewed. A leg whose served class
# could carry a free-only request and whose candidate class spends money is
# left at the candidate class and recorded as unheld_needs_ack: the gate then
# demands --ack-billing-change for it and this run stops before the swap. The
# step also records the held plan and the build inputs it consumed; a failure
# stops the run before the swap.
source_snapshot="${LLMUX_IMPORT_SNAPSHOT:-$dir/export.snapshot.json}"
if use_legacy_export; then
    source_snapshot="$dir/export.json"
fi
if explicit_snapshot="$(flags_snapshot)"; then
    source_snapshot="$explicit_snapshot"
fi
[[ -f "$source_snapshot" ]] || { echo "llmux2-prune: no import snapshot at $source_snapshot" >&2; exit 1; }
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
