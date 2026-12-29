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
# producer did not state its observation and coverage. The input source is a
# retained snapshot plus its manifest (I3): no dump, filter or container runs
# here, so the snapshot must already be the export the importer accepts, the
# transformations the old filter applied included. With no producer, the run
# stops at the snapshot check and never invents one.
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
# ~/llmux2/site-patch.toml declares the site patch. It is applied by
# `llmux2-deploy site-patch`, which fails when the anchor model is missing
# instead of skipping or appending the block somewhere else. `schema_version =
# 2` is the full regeneration rule set the box's site-patch.py applied: the
# repository ships it as deploy/site-patch.toml, and a site installs that file
# here and edits it as site data. `schema_version = 1` still adds [[patch]]
# blocks; either version with no entries is a valid no-op, so this file is
# required even when the site adds no legs.
#
# ~/llmux2/bin/parked-legs.toml ships with the release tools, together with the
# hash of the exact bytes the release reviewed, and this wrapper refuses a
# copy that disagrees with it. It lists the legs the site keeps served but
# takes out of regeneration, one [[parked]] entry per deployment id with its
# model, credential, reason and evidence date; llmux-import drops them
# (--parked-legs) and the deploy inventory guard accepts their absence
# because the same file names them. A billing class that flipped, or a leg
# that stopped answering, is parked there instead of acknowledged run after
# run. Deleting an entry is the whole rollback: the next run carries that leg
# again. A file with only `schema_version = 1` parks nothing.
#
# ~/llmux2/producer.env is optional. When present it declares the snapshot
# producer's name and prerequisites; the wrapper proves them before it touches
# any input, so a missing container, image, DB or key is a named failure here
# rather than an opaque error from a systemd ExecStartPre step.
#
# No step here executes a container. check_producer only asks podman whether a
# declared container or image exists; it never runs one and never produces a
# snapshot. The installed fork called four untracked helpers; this wrapper
# calls none of them, so each helper's step would stop silently instead of
# failing. Their presence is a hard failure: filter-export.py (which rewrote a
# connection key from a secret file and is the site's snapshot producer),
# site-patch.py (which appended a block when its anchor was missing and exited
# 0), apply-runtime-state.sh (which skipped a credential the admin API did not
# know) and sync-ci2-models.sh (which re-derives allowed_models by running a
# command inside the live `omniroute` container and is the script a 15-minute
# systemd unit runs). Each behavior belongs in tracked data, a stopped unit,
# or the importer's own output.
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

# The parked-legs list decides which served legs a regeneration leaves out of
# the candidate and which of them the deploy guard lets go, so this process
# must run the released list and not a local edit of it.
verify_released_parked_legs() {
    local file="$dir/bin/parked-legs.toml" expected="$dir/bin/parked-legs.toml.sha256"
    [[ -f "$file" ]] || fail "no parked-legs list at $file; reinstall the release tools before running prune"
    [[ -f "$expected" ]] || fail "no released parked-legs hash at $expected; reinstall the release tools before running prune"
    local want actual
    want="$(tr -d '[:space:]' < "$expected")"
    [[ -n "$want" ]] || fail "released parked-legs hash at $expected is empty"
    actual="$(sha256_of "$file")"
    [[ "$want" == "$actual" ]] || fail "parked-legs list $file is not the released file (sha256 $actual, release $want); reinstall it from a release"
}

# The retire-credentials declaration decides which retiring supply a
# regeneration leaves out and which removal the deploy guard lets go, so a
# present copy must be the released one and not a local edit of it. A release
# that clears a completed entry installs no file at all: absence is no
# retirement, so this returns nothing and the run continues without it.
verify_retire_credentials() {
    local file="$dir/bin/retire-credentials.toml" expected="$dir/bin/retire-credentials.toml.sha256"
    [[ -f "$file" ]] || return 0
    [[ -f "$expected" ]] || fail "no released retire-credentials hash at $expected; reinstall the release tools before running prune"
    local want actual
    want="$(tr -d '[:space:]' < "$expected")"
    [[ -n "$want" ]] || fail "released retire-credentials hash at $expected is empty"
    actual="$(sha256_of "$file")"
    [[ "$want" == "$actual" ]] || fail "retire-credentials list $file is not the released file (sha256 $actual, release $want); reinstall it from a release"
    printf '%s\n' "$file"
}

# When producer.env declares how this site produces the snapshot, prove its
# prerequisites before the import can read a stale, absent or unfresh file.
# The declared names are the site's; the wrapper never chooses a source and
# never produces one.
# producer.env is a declaration, not code that may decide the run: it is
# sourced in a subshell, which prints a sentinel only after the file finishes.
# A file that redefined fail(), cleared `set -e` or exited 0 would otherwise
# end the wrapper or turn a failed precondition into a silent success.
check_producer() {
    local env_file="$dir/producer.env"
    [[ -f "$env_file" ]] || return 0
    local out line index=0 variable path
    out="$(
        set +u
        # shellcheck source=/dev/null
        source "$env_file" >/dev/null 2>&1 || { echo '!source-failed'; exit 3; }
        printf '!ok\n%s\n%s\n%s\n%s\n' "${PRODUCER_CONTAINER:-}" "${PRODUCER_IMAGE:-}" "${PRODUCER_DB:-}" "${PRODUCER_KEY:-}"
    )" || fail "producer.env at $env_file could not be read as a bash declaration"
    [[ "${out%%$'\n'*}" == '!ok' ]] || fail "producer.env at $env_file did not complete: a declaration may not exit the shell or swallow a failure"
    PRODUCER_CONTAINER=
    PRODUCER_IMAGE=
    PRODUCER_DB=
    PRODUCER_KEY=
    while IFS= read -r line; do
        case "$index" in
            0) PRODUCER_CONTAINER="$line" ;;
            1) PRODUCER_IMAGE="$line" ;;
            2) PRODUCER_DB="$line" ;;
            3) PRODUCER_KEY="$line" ;;
        esac
        index=$((index + 1))
    done <<< "${out#*$'\n'}"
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

# Both names are reserved transients: export.json is the legacy dump output,
# export.filtered.json is the old filter's result, which replaced the dump file
# and holds the same decrypted provider keys. A site may not declare either as
# its snapshot — under LLMUX_IMPORT_SNAPSHOT, the default name, or --input in
# IMPORT_FLAGS — and neither may outlive a run. The one exception is the
# implicit legacy lane below: when nothing is declared, an older drop-in's
# export.json is imported and shredded, never retained.
reserved_transient() {
    local candidate="$1"
    [[ -n "$candidate" ]] || return 1
    [[ "$(absolute_name "$candidate")" == "$(absolute_name "$dir/export.json")" ||
        "$candidate" -ef "$dir/export.json" ||
        "$(absolute_name "$candidate")" == "$(absolute_name "$dir/export.filtered.json")" ||
        "$candidate" -ef "$dir/export.filtered.json" ]]
}

# Every declaration source is checked on its own: the environment name, the
# default name, and the --input name in IMPORT_FLAGS. A valid value in one
# source must not stand in for the checks of another, or a reserved name in
# the environment would be hidden behind a valid --input and the run would
# succeed while leaving a key-bearing dump on disk.
snapshot_uses_legacy_export() {
    local declared
    if reserved_transient "${LLMUX_IMPORT_SNAPSHOT:-$dir/export.snapshot.json}"; then
        return 0
    fi
    if declared="$(flags_snapshot)"; then
        reserved_transient "$declared" && return 0
    fi
    return 1
}

# A key-bearing transient is shredded, not merely unlinked: rm -f leaves the
# bytes on disk. When shred is absent (BSD, a minimal image) the unlink is the
# best available.
# The file a path names, with its parent directory resolved: `./x`, `a/../x`
# and `$dir/x` are one name, while two hard links are two names that share
# bytes. A declared snapshot is kept by name.
absolute_name() {
    local path="$1" base parent
    base="$(basename -- "$path")"
    parent="$(cd -- "$(dirname -- "$path")" 2>/dev/null && pwd -P)" || parent="$(dirname -- "$path")"
    printf '%s/%s' "${parent%/}" "$base"
}

shred_transient() {
    local file="$1"
    [[ -e "$file" ]] || return 0
    if command -v shred >/dev/null 2>&1; then
        shred -u "$file" 2>/dev/null || rm -f "$file"
    else
        rm -f "$file"
    fi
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
    local declared="${LLMUX_IMPORT_SNAPSHOT:-}"
    # A file the site declared by name is left alone, even when the run that
    # declared it failed. A hard link under another name shares the bytes but
    # not the name, so only this name goes and the declared link keeps the
    # content.
    if [[ -z "$declared" || "$(absolute_name "$declared")" != "$(absolute_name "$dir/export.json")" ]]; then
        local links
        links="$(stat -c '%h' -- "$dir/export.json" 2>/dev/null || stat -f '%l' -- "$dir/export.json" 2>/dev/null || echo unknown)"
        # A shared inode means a declared snapshot reads these bytes: wiping
        # them would empty that file, so only the name goes.
        if [[ "$links" == 1 ]]; then
            shred_transient "$dir/export.json"
        else
            rm -f "$dir/export.json"
        fi
        # The statement about those bytes goes with them: a leftover manifest
        # would describe a file nobody produced.
        rm -f "$dir/export.json.manifest.json"
    fi
    # The old filter wrote its result here and the wrapper read it as the
    # snapshot. No step runs that filter now, but a box may still hold the file,
    # and it holds the same decrypted keys, so no exit path may leave it.
    shred_transient "$dir/export.filtered.json"
    rm -f "$dir/export.filtered.json.manifest.json"
}

# The box ran four helper scripts that are not in the release. The new wrapper
# calls none of them, and each turns a missing precondition into a silent
# success instead of a failure: apply-runtime-state.sh re-applied a
# credential's disabled state through the admin API and skipped when the id was
# absent (the two ids it named are in neither serving config, the admin listing
# nor the import sources, so that step is already a no-op), and
# sync-ci2-models.sh re-derives allowed_models by running a command inside the
# live `omniroute` container through the rootful store; it is also the script
# ~/.config/systemd/user/omniroute-keysync.service runs every 15 minutes.
# A step whose precondition can be absent must never reach exit 0, so their
# presence is a named failure here instead. Each hook's behavior belongs in
# tracked data, a stopped unit, or the importer's own output.
#
# The scan covers every known hook name at any depth (the live keysync unit
# runs bin/sync-ci2-models.sh) plus every top-level .py/.sh/.bash file, dotfiles
# included. A helper under another name in another subdirectory is outside this
# scan; the new wrapper calls nothing outside the release, so such a helper
# stops silently, and the README says so.
# dump-omniroute.js is not in this list: this wrapper runs no producer, and the
# input source is the retained snapshot (I3).
refuse_hook() {
    local display="$1"
    case "${display##*/}" in
        filter-export.py)
            fail "untracked input filter $dir/$display is still installed; it rewrote a connection key from a secret file and produced the export this prune imported. This wrapper runs no filter, so the snapshot it consumes must already be that filtered export. The filter's rules now ship as $dir/bin/export-filter.toml and run as `llmux2-deploy export-filter`: a site's producer step should call that before it writes the manifest, and then this file can go"
            ;;
        site-patch.py)
            fail "untracked site postprocessor $dir/$display is still installed; this wrapper runs no post-patch step, so its rules would stop silently. Install the repository's deploy/site-patch.toml at $dir/site-patch.toml (schema_version = 2 carries the whole rule set, including the vibe/* lane rule), edit it as site data, and remove the helper"
            ;;
        apply-runtime-state.sh)
            fail "untracked post-deploy hook $dir/$display is still installed; it re-applied a credential's disabled state through the admin API and skipped when the id was absent. Declare the credential in disable_credentials in $dir/site-patch.toml and remove the hook"
            ;;
        sync-ci2-models.sh)
            fail "untracked post-deploy hook $dir/$display is still installed; it re-derives allowed_models by running a command inside the live omniroute container and is the script ~/.config/systemd/user/omniroute-keysync.service runs every 15 minutes. This wrapper never calls it, so prune stops re-deriving allowed_models here. You must stop and disable that site-local unit first (an operational change the site owner approves), then remove the script: deleting it while the unit is enabled makes every keysync run fail"
            ;;
        lane-expiries.toml)
            fail "untracked lane expiry file $dir/$display is still installed; its [expiries] and [parked] data is now in $dir/site-patch.toml (schema_version = 2), which the tracked site-patch stage reads. Install the repository's deploy/site-patch.toml at that path, carry any site edits into it, then remove this file"
            ;;
        *)
            fail "untracked helper $dir/$display is installed; this wrapper runs no postprocessor outside the release, so a helper whose step the new wrapper stops calling cannot stay here"
            ;;
    esac
}

refuse_untracked_hooks() {
    local hook found
    for hook in filter-export.py site-patch.py apply-runtime-state.sh sync-ci2-models.sh lane-expiries.toml; do
        while IFS= read -r found; do
            refuse_hook "${found#"$dir"/}"
        done < <(find "$dir" \( -type f -o -type l \) -name "$hook" 2>/dev/null)
    done
    for hook in "$dir"/*.py "$dir"/*.sh "$dir"/*.bash "$dir"/.*.py "$dir"/.*.sh "$dir"/.*.bash; do
        [[ -e "$hook" || -L "$hook" ]] || continue
        refuse_hook "${hook#"$dir"/}"
    done
}

# import.env is a declaration too: source it in a subshell and carry only the
# array back, so a redefined fail(), `set +e` or an `exit 0` inside it cannot
# decide whether the prune continues.
load_import_flags() {
    local file="$dir/import.env"
    [[ -f "$file" ]] || return 0
    local out line index=0 status
    IMPORT_FLAGS=()
    set +e
    # The file runs in its own bash process, so it cannot redefine this shell's
    # fail(), clear its errexit or exit it. errexit is on there, and the EXIT
    # trap reports the declarations as they stood when the file stopped, so a
    # site that names its snapshot before a failing command keeps that name for
    # the cleanup instead of losing it.
    out="$(bash -c '
        set -euo pipefail
        report() {
            printf "!fail %s\n%s\n%s\n" "$?" "${LLMUX_IMPORT_SNAPSHOT:-}" "${LLMUX_SNAPSHOT_MAX_AGE_SECONDS:-}"
        }
        trap report EXIT
        # shellcheck source=/dev/null
        source "$1" >/dev/null 2>&1
        [[ -o errexit ]] || { echo "!noerrexit"; exit 3; }
        trap - EXIT
        printf "!ok\n%s\n%s\n!flags\n" "${LLMUX_IMPORT_SNAPSHOT:-}" "${LLMUX_SNAPSHOT_MAX_AGE_SECONDS:-}"
        if [[ "${#IMPORT_FLAGS[@]}" -gt 0 ]]; then
            printf "%s\n" "${IMPORT_FLAGS[@]}"
        fi
    ' _ "$file")"
    status=$?
    set -e
    case "${out%%$'\n'*}" in
        '!ok')
            while IFS= read -r line; do
                case "$index" in
                    0) LLMUX_IMPORT_SNAPSHOT="$line" ;;
                    1)
                        if [[ -n "$line" ]]; then
                            LLMUX_SNAPSHOT_MAX_AGE_SECONDS="$line"
                        fi
                        ;;
                    2) ;;
                    *) IMPORT_FLAGS+=("$line") ;;
                esac
                index=$((index + 1))
            done <<< "${out#*$'\n'}"
            [[ "$index" -ge 3 ]] || fail "import.env at $file did not complete: a declaration may not exit the shell or swallow a failure"
            ;;
        '!noerrexit')
            fail "import.env at $file cleared errexit: a declaration may not change how the shell reacts to a failing command"
            ;;
        '!fail'*)
            # Adopt the declarations the file had made, then stop: the cleanup
            # needs the name of any snapshot the site meant to keep.
            while IFS= read -r line; do
                case "$index" in
                    0) LLMUX_IMPORT_SNAPSHOT="$line" ;;
                    1)
                        if [[ -n "$line" ]]; then
                            LLMUX_SNAPSHOT_MAX_AGE_SECONDS="$line"
                        fi
                        ;;
                esac
                index=$((index + 1))
            done <<< "${out#*$'\n'}"
            if [[ "${out%%$'\n'*}" == '!fail 0' ]]; then
                fail "import.env at $file did not complete: a declaration may not exit the shell or swallow a failure"
            fi
            fail "import.env at $file failed on a command; a declaration file may not run commands that can fail"
            ;;
        *)
            fail "import.env at $file did not complete: a declaration may not exit the shell or swallow a failure"
            ;;
    esac
}

verify_released_wrapper
verify_released_parked_legs
RETIRE_CREDENTIALS="$(verify_retire_credentials)"

check_producer

trap shred_legacy_export EXIT
IMPORT_FLAGS=()
load_import_flags

refuse_untracked_hooks

if snapshot_uses_legacy_export; then
    echo "llmux2-prune: export.json and export.filtered.json are reserved for transient filter results; use a separate snapshot file" >&2
    # The declared file is left alone, but the old filter's own artifact is
    # not a declaration: it may hold decrypted keys and goes now.
    shred_transient "$dir/export.filtered.json"
    rm -f "$dir/export.filtered.json.manifest.json"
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
[[ -f "$dir/site-patch.toml" ]] || fail "no site patch at $dir/site-patch.toml; install the repository's deploy/site-patch.toml (schema_version = 2), or create the file with schema_version = 1 and no [[patch]] entries as a valid no-op"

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
# The snapshot holds the provider keys the dump decrypted, so it is a secret
# file. Refuse a copy another account can read instead of importing from it.
snapshot_mode="$(stat -c '%a' "$source_snapshot" 2>/dev/null || stat -f '%Lp' "$source_snapshot" 2>/dev/null || echo unknown)"
case "$snapshot_mode" in
    600 | 400) ;;
    *)
        fail "snapshot $source_snapshot is mode $snapshot_mode; it holds decrypted provider keys, so the producer must write it with mode 0600 (chmod 600 after producing it)"
        ;;
esac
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
    --parked-legs "$dir/bin/parked-legs.toml"
    --listen "$listen"
    --overlay "$dir/site.toml"
    --trusted-config "$trusted"
)
if [[ -n "$RETIRE_CREDENTIALS" ]]; then
    import_args+=(--retire-credentials "$RETIRE_CREDENTIALS")
fi
if ((${#IMPORT_FLAGS[@]})); then
    import_args+=("${IMPORT_FLAGS[@]}")
fi
"$dir/bin/llmux-import" "${import_args[@]}"

# Site blocks are applied by declared data. A rule whose anchor model the
# candidate no longer carries is a warning and changes nothing, as the helper
# did; a present anchor whose declared leg disappears stops the run.
"$dir/bin/llmux2-deploy" site-patch --config "$dir/llmux-next.toml" --patch "$dir/site-patch.toml"

# The trusted free-route guard runs on the patched candidate. Regeneration
# repairs the routes it lost, but a declared site rule owns the class,
# credential and address of a leg it names and rewrites them after the import:
# a served free route that still carries another supply after the patch is a
# regression, while the same difference before it is the rule's input. The
# check writes nothing and stops the run before the hold and the swap.
verify_args=(
    --verify-trusted "$dir/llmux-next.toml"
    --trusted-config "$trusted"
    --secrets-dir "$dir/secrets"
    --parked-legs "$dir/bin/parked-legs.toml"
    --exclude-models "$dir/dead-models.json"
)
if [[ -n "$RETIRE_CREDENTIALS" ]]; then
    verify_args+=(--retire-credentials "$RETIRE_CREDENTIALS")
fi
"$dir/bin/llmux-import" "${verify_args[@]}"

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
