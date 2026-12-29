# User-systemd deployment

Linux and a user systemd manager are required. The deployment and guard tools
are standalone Rust binaries; hosts do not need Python or Cargo.
Run these commands as the service user. Have an administrator enable lingering
(`loginctl enable-linger USER`) so the user manager survives logout.

## Install

Build `cargo build --locked --release -p llmux-server -p llmux2-ops`. From the repository
(or copy the resulting binaries to the host before installing):

```sh
mkdir -p "$HOME/llmux2/bin" "$HOME/.config/systemd/user"
chmod 700 "$HOME/llmux2" "$HOME/llmux2/bin"
install -m 700 target/release/llmux2-deploy target/release/llmux2-guard \
  target/release/llmux2-alert target/release/llmux2-autodeploy \
  target/release/llmux2-reload "$HOME/llmux2/bin/"
install -m 600 deploy/systemd/* "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
```

The server embeds its build commit from the git checkout; when building from a
source tarball without `.git`, set `LLMUX_BUILD_SHA=<full sha>` for the build
(otherwise it reports `unknown`). After a deploy,
`curl -sI http://127.0.0.1:8090/healthz | grep -i x-llmux-build` (or
`llmux-server --version`) names the running commit, so a merged change that is
not yet deployed is a mechanical check against `origin/main`.

The host administrator should persist `net.ipv4.tcp_migrate_req=1` in sysctl
configuration. With SO_REUSEPORT, connections queued on a closing listener
otherwise risk resets instead of migrating to the other slot. Use a Linux
kernel supporting this setting; verify with `sysctl net.ipv4.tcp_migrate_req`.

Use absolute `file:` secret references (files mode 600). Environment references
must exist in both the deploy command's environment and the systemd user
manager; an interactive shell's environment is not automatically inherited.
Relative paths resolve from `$HOME/llmux2`. OAuth refresh-token files are shared
by both slots: verify your issuer tolerates overlapping refreshes or use
separate credentials per slot. Slot binaries and TOML files must never be edited
while a slot is active or restarting.

## Migrate a single llmux2.service

The old single-instance binary may not use SO_REUSEPORT. For this one-time
migration, schedule a maintenance window: stop and disable `llmux2.service`,
then deploy below. Zero-downtime handoffs begin once both slots use this binary.
Do not leave the old unit enabled. Keep its files for rollback.

## Deploy and inspect

```sh
"$HOME/llmux2/bin/llmux2-deploy" deploy \
  --binary "$PWD/target/release/llmux-server" --config /absolute/path/llmux.toml
systemctl --user enable --now llmux2-guard.timer
"$HOME/llmux2/bin/llmux2-deploy" status
```

Without arguments, sources are `$HOME/llmux2/bin/llmux-server` and
`$HOME/llmux2/llmux.toml`. The tool validates and atomically copies sources to the
idle slot, validates the installed copies, waits for systemd READY, then observes
the new unit's ActiveState, NRestarts and MainPID for three seconds. It must
remain active with zero restarts and the same nonzero PID. On Linux, the tool
checks that this PID owns the accepted socket in procfs before sending each
probe; the old slot's reply cannot pass. Health must return `200 ok` without
closing the connection for drain. When replacing a live slot, the tool also
uses `$HOME/llmux2/client.key` to list the new slot's models and complete a
short, non-streaming chat. If that file is absent, it uses the first readable
`file:` or `env:` entry in the candidate's `server.client_keys`. Environment
references use the candidate process environment, not the deploy shell. By default,
both requests are free-only. Chat tries up to three canonical free models in
catalog order, skipping Claude, models with upgrade substitutions, and
models whose configured `allowed_keys` exclude the probe key. The
selected models must have nonoverlapping sets of configured free upstream
hostnames (ports and paths do not distinguish upstreams). A failed chat
tries the next selected model; the first HTTP 200 with nonempty assistant
content passes. Each attempt has its own 30-second deadline and logs its
model, possible hosts and outcome. For a refused chat reply it also logs
status, recognized usage keys and token counts, finish reason, and the
content type, byte length and presence of content, reasoning and refusal
fields for up to three choices, including the refusal byte length when
available. Unknown finish reasons and usage keys are summarized
without printing their text. Credentials and response text are not logged.
If no ordinary chat passes, one of the three attempts may use an official
Workers AI model with exactly one free-only leg and a shared credential token
cap that resets at 00:00 UTC. It sends `Hi` with `max_tokens: 1` and does not
try another Workers AI leg on failure. This probe also accepts an HTTP 200
chat choice with a message whose content is absent, null, empty or
whitespace-only if either `usage.completion_tokens` or `usage.output_tokens`
reports at least one token and there is no error. A nonempty message
refusal or a `content_filter`, `error`, or `failed` finish reason does not
pass, even with visible content.
Mixed models that could route to
Workers AI are not eligible. The helper adds today's reported input token
usage for sibling routes in both slot configurations, including removed
routes, from their configured server request logs (relative paths are under
the deploy root). It streams each entire log one row at a time because late
stream records may be written out of timestamp order. It skips Workers AI
if the estimate leaves less than 10% of the cap or cannot be established
(including a log over 256 MiB, a truncated or unreadable row, a row over
16 MiB, or a sibling send with missing or ambiguous usage). Plan log rotation
before the file reaches 256 MiB, retaining a complete UTC day in the active
log; readiness does not rotate logs or read rotated files. This is an estimate against
the llmux2 token cap, not Cloudflare's account-wide neuron balance or an exact
reconstruction of llmux2's admission counter. The log may miss in-flight,
dropped, rotated, or external traffic. A skipped probe does not pass readiness.
If the slot signals drain, the handoff aborts immediately. First install and
recovery use health only.

Repeat `--probe-free-model MODEL` up to three times to restrict the probe to
those canonical free models and set their preference order within the
ordinary and Workers AI selections. A pin cannot bypass the Workers AI
headroom or single-leg checks; the restriction does not change the live
routing configuration.

For a billed-only configuration, pass `--probe-billed-model MODEL` to
authorize one potentially billed chat request to that exact canonical model
per probe window. The model qualifies when the catalog labels it `billed` or
when a non-fallback leg of it spends money, including a leg whose prepaid
balance (`balance_consuming`) pays the meter while the catalog still says
`free`; the tool reads the candidate config inventory to decide that. The
probe key must have access. The tool refuses a selected model with an
upgrade substitution before starting the candidate. With a canary there are
two probe windows. No eligible model, or failure of all selected chats,
aborts the handoff.
When a slot is already serving and the probe is free-only, the tool first
reads the active slot's `/v1/models` with the same probe key and free-only
header and counts its canonical free models (an entry whose `root` is absent
or equals its id; a boolean `root` is read as `true` canonical, `false`
alias, so a build that spells the field either way is counted alike). If the
new slot lists fewer than half that count, the handoff is refused with `new
slot exposes far fewer free models than the active slot: N -> M`; the old
slot keeps serving. Half rather than a tenth: the 2026-12-08 regression cut
the free catalog from 167 models to 2, which either threshold refuses, but a
tenth would still pass a build keeping only 15 of 167, while a deliberate
config change removes a handful. The comparison is skipped on a first
install, for a billed probe, when the probe key is only an `env:` reference
(the candidate's environment it reads does not exist before the candidate
starts), and when the active slot cannot be read (an HTTP or transport
error, or a body without a model list), since those say nothing about the
new slot. To ship an intentionally smaller catalog, pass
`--allow-free-model-drop` once, by hand; the autodeploy timer never passes it.
The deploy user must be able to inspect the candidate's sockets in procfs.

Before staging either file, the tool compares the candidate with the running
slot's TOML by deployment ID. Changing the billing class of an existing leg
blocks deployment and lists the transitions. After reviewing them, rerun with
one `--ack-billing-change LEG:FROM:TO` per change (for example,
`--ack-billing-change workers-20b:free:billed`). The acknowledgments must
match the transitions in that run. Missing `billing` means `billed`;
`included` and `owned_subscription` are distinct classes. New and removed IDs do not count as
changes. An unreadable or invalid billing baseline blocks deployment even with
acknowledgments. With no running slot, first install and recovery have no live
baseline to compare.

`llmux2-deploy hold-drift` is the prune path's answer to that gate. Given the
regenerated candidate and the served slot it keeps the active class on a leg
whose class changed where that class cannot send a free-only request to a leg
that now costs money, so a deploy after it needs no acknowledgment for those
legs, and writes `~/llmux2/billing-provenance.json`, a slot-bound copy,
`~/llmux2/billing-drift/plan-<sha>.json` and its `ledger.jsonl` rows, plus
`~/llmux2/import-inputs.json` with the source snapshot, importer flags, overlay,
dead list and importer binary hashes. The class belongs to the supply, not to
the id: the importer renumbers legs on every run, so a matching id whose
address, upstream model or credential differs is a different leg. The step
never hands it the served class: that lane keeps the class the candidate wrote
and its own supply, is recorded as `unheld_needs_ack` with `reason_code`
`supply_changed`, and the rest of the hold continues, because one re-used id
must not discard the plan and ledger the other lanes need. The deploy gate
demands `--ack-billing-change` for it, so prune still stops before the swap.
Regeneration can drop supply even when the class does not change, and the
no-trusted-route case is the one to diagnose first: a site credential that is
neither declared in `site.toml` nor present in the dump is not rebuilt, and a
connection the dump marks `is_active=0` is not imported at all. The prune path
is not that case: it always passes `--trusted-config` with the active slot's
file, and `regen_guard::restore_free_routes` can put back a lane the
regeneration dropped. A trusted deployment of the same model is restored when
it is `free`, not a `fallback`, unexpired, not on a provider the guard refuses
to resurrect, names the same upstream model version, and, when it names a
credential, that credential is present and enabled in the trusted file and
not disabled in the final config; a lane that declares only a provider
qualifies without one. Its upstream model must not be on the approved-drop
list. Its credential, shared quota or credit pool are copied from the
trusted file when the regeneration dropped them, and a route that conflicts
with the regenerated identity stops the write. Every trusted deployment that
qualifies is restored, except a model the dead list removes, so a second
lane of the same model comes back too. A lane that disappeared from the
dump can therefore stay on its old credential, and the `is_active=0`
connection disappears only when no trusted free route covers it. A regenerated
route that conflicts with the served identity is not refused at import: a
declared site rule owns the class, credential and address of a leg it names
and rewrites them after the import, so the same difference before the rules
run may be the rule's input. The importer states what the regenerated row
lacks and leaves the rest alone, and `llmux-import --verify-trusted`, run
between the site patch and the hold, refuses the patched candidate instead:
a served free route still carrying another supply, another authentication
identity, another header value or narrower key restrictions, and a model left
without any eligible free same-version route. A route whose credential is
stopped or whose expiry has passed is not restored at all, and the same stop
in the patched config exempts it, so an intentional removal is not a
regression.
A surviving id whose class also changed is recorded as `unheld_needs_ack` and
the gate asks for the same acknowledgment; an id that comes back with the same
class needs none, because the gate compares classes by id.
A leg the active slot never carried that claims free capacity (`free` or
`included`) is recorded as `deferred_new_leg` with the class it claims and
left where the importer put it: this step neither admits nor removes an
unreviewed claim, and closing that gap is a later stage. A leg whose active
class could carry a free-only request (`free`, `included`, or
`owned_subscription` for a key that opted in) and whose candidate class spends
money (`billed`) is not put back at all: the configuration records no evidence
of why the class changed, so the step leaves the leg at the candidate class,
records it as `unheld_needs_ack`, and the deploy gate demands
`--ack-billing-change` for it. Where the candidate class costs nothing per
request, a `free` class is only held back when the leg still states the
allowance the gateway enforces — a token or priced cap on the leg, on its
credential, on its shared group or on the budget of its credit pool, with no
expiry already passed at the instant the run recorded; an expiry alone is not
an allowance — because the regeneration drops them; without one the step
refuses instead of installing an unbounded free leg.
The step never writes an acknowledgment, and a failure stops prune before the
swap.

Pass `--canary SECONDS` to hold the handoff: after the new slot is stable and
healthy, both slots keep running and the kernel splits new connections between
them over the shared SO_REUSEPORT listener (roughly half reach the new build).
For that window the new unit must keep the same PID with zero restarts; a
failure stops the new slot and leaves the old one serving, so a bad build never
takes the port alone. The candidate may still receive live requests while both
slots share the listener, including before the first probe. After the canary,
the tool repeats both probes. It rechecks the same active PID with zero restarts
immediately before stopping the old slot. `0` disables the window (the default).

Use the same listen address across deployments. A failed start, stability,
health or readiness check stops the new slot without stopping the old one.
If staging or the canary fails before handoff, the tool restores the inactive
slot's previous binary and config after stopping the candidate, or immediately
if it never attempted to start it. Any file absent before staging is removed.
If stopping the candidate fails, the tool leaves its launch files in place
and reports the stop error and any retained backup paths. It also reports any
failed restore with the original error and the retained backup path, when one
exists. Both slots active is an
ambiguous interrupted handoff: inspect logs and stop the unwanted slot before
retrying. Failures at/after old-slot stop leave the new slot running and require
checking boot enablement and `active.json`. Deployment and guard share a lock.

The guard starts the recorded slot only if neither slot is active (including
restarting/stopping) and health fails. Restart=always and the HTTP-gated
watchdog handle crashes and wedged processes. Slot logs are
`$HOME/llmux2/server-a.log` and `server-b.log`; arrange log rotation externally.
On SIGTERM the old slot immediately sends STOPPING=1 but keeps accepting and
serving for `server.drain_grace_ms` (default 2000 ms, range 0–10000; 0 disables
the grace). Its health check stays healthy while it accepts connections, so
a proxy monitoring the shared port does not mark it down on drain. The first
handoff from a server build without this change can still exhibit that gap;
plan that upgrade accordingly. The draining slot's HTTP/1 responses carry
`Connection: close`, giving keep-alive clients time to migrate before the old
listener closes. Only then does the bounded in-flight/SSE drain start.
Keep `server.drain_grace_ms + server.shutdown_timeout_ms` below the service's
90-second stop timeout. The grace mitigates the close/send race; it does not
guarantee error-free handoffs for clients stalled beyond the grace interval.

## Trusted-main autodeploy

`llmux2-autodeploy` is an optional pull-based deployment agent. It needs no
GitHub credential, no inbound network path, and no SSH key. The repository is
public, so the host polls GitHub outward over HTTPS. Fork and pull-request
code cannot publish a trusted candidate: the publisher workflow only runs for
`push` events on the canonical repository's `main` branch, and the host again
verifies the commit, workflow path, event, branch and successful run before
using the asset.

For each main push, `.github/workflows/deploy-release.yml` waits for the
required `check`, `coverage`, `advisories` and `tlc` runs on that exact commit,
builds `llmux-server`, `llmux-import` and all `llmux2-ops` binaries on a
GitHub ARM64 runner through the pinned zigbuild/glibc-2.34 link path, requires
ELF64 AArch64 output whose maximum referenced glibc version is no newer than 2.34, and requires `llmux-server --version` to
embed the full commit. The workflow publishes one rolling tarball plus a small
`latest.json` pointer in the rolling `main-autodeploy` prerelease. The
pointer is uploaded only after that commit's assets exist and only while the
commit is still current main.

The timer runs the agent every five minutes. One service run never overlaps
itself, and the actual transition is always performed by the existing
`llmux2-deploy`, so manual deployment, guard recovery, prune deployment and
autodeploy continue to serialize through the normal deployment lock. The
agent:

- reads the recorded active slot and reuses that slot's exact current TOML;
  it never regenerates config or activates deferred routing, pricing, key,
  OAuth, advertising or payment changes;
- checks current `main`, compares it with the serving/state baseline through
  GitHub's ordering API, and refuses a behind or diverged candidate;
- independently requires the four main checks to be successful;
- validates the manifest, workflow-run provenance, tarball size and SHA-256,
  every extracted binary hash, and the embedded server commit;
- hard-links or copies the active binary/config pair into `rollback/` before
  touching a slot;
- runs the staged `llmux2-deploy deploy --canary 30` with the staged binary
  and unchanged active config (the deploy tool's normal free-only probes still
  apply; no billed probe is enabled). The agent passes the active slot plus
  SHA-256 of the active binary/config as expected-generation arguments and
  propagates its root through `LLMUX2_OPS_ROOT`; `llmux2-deploy` revalidates
  that generation after acquiring `deploy.lock` and before any file or slot
  mutation, so an intervening manual or prune deployment is not overwritten;
- after handoff requires `/healthz` to be HTTP 200 with `x-llmux-build`
  exactly equal to the candidate commit before installing the release tools
  or recording success; incomplete release-tool installation is recorded as
  `installation_incomplete` and retried with backoff without repeating the slot
  transition, and success is not recorded before every release tool is installed.
  If a later poll already serves current `main` but a tool is missing because
  the prior agent's compiled-in list predated it, the replacement agent verifies
  and stages that same candidate, completes installation, and still does not
  repeat the slot transition;
- writes `autodeploy-state.json` with the last success, last failure, rollback
  result, and a sha-scoped retry backoff;
- emits an `ALERT` line and exits nonzero on deployment failure so the unit's
  journal failure surface is the notification hook. Wire that unit into the
  same journal watcher or `OnFailure` notification path used for other ops
  units; no external notification credential is stored by this tool.

If deployment fails while the previous build is still healthy, no rollback is
needed. Otherwise the agent redeploys the preserved binary/config pair and
verifies health and the previous build header when that build was known. The
rollback deployment also revalidates the expected active generation inside the
deployment lock before mutation. It accepts only the original pre-transition
generation or autodeploy's exact own-candidate generation, never a re-baseline
on current state read after recovery began; an intervening manual/prune
transition blocks rollback. A rollback failure is recorded and reported
as an alert rather than hidden. Retrying an uncertain recovery retains the
original known-good rollback pair; it is not recaptured from an unverified
active slot. A retry whose prior failure left a verified healthy service
(`not_needed`) or whose rollback was verified (`recovered`) recaptures the
current active pair, so an intervening atomic operator config replacement is
preserved.

Extraction directories are deleted after staging, `releases/` keeps at most
two SHA-scoped verified releases, and the fixed `rollback/` pair is not
accumulated. The rolling tarball download uses one bounded name.

Every push queues its own trusted workflow run. GitHub serializes the release
workflow in the `deploy-release-main` concurrency group, while the host only
promotes a candidate equal to current main. This intentionally coalesces a
burst to the newest green commit without allowing an older artifact to replace
a newer serving build.

Bootstrap is deliberately manual and outside this repository automation: an
OCI operator installs `llmux2-autodeploy` with the other binaries and enables
the timer once, after inspecting the first trusted artifact. The tarball also
carries the two unit files under `systemd/` for that bootstrap:

```sh
install -m 700 target/release/llmux2-autodeploy "$HOME/llmux2/bin/"
systemctl --user daemon-reload
systemctl --user enable --now llmux2-autodeploy.timer
journalctl --user -u llmux2-autodeploy.service
```

The host needs only the existing user-systemd deployment plus `curl`, `tar`
and `sha256sum`; it does not need Python, Cargo, a GitHub token, a self-hosted
runner, or an opened SSH path. `--root` is propagated to the ops deploy tool
through `LLMUX2_OPS_ROOT` so test and nonstandard roots cannot silently target
`$HOME/llmux2`; production uses the default root and no override. Disabling
the timer returns the host to manual deployment without changing slot state.

## Alert thresholds

`llmux2-alert` probes the live gateway and prints one `ALERT` line per breach
on stderr, exiting 1; it exits 0 with `ok` when nothing breaches and 2 on a
malformed thresholds file. Run it on a timer so breaches land in the journal:

```sh
install -m 700 target/release/llmux2-alert "$HOME/llmux2/bin/"
systemctl --user enable --now llmux2-alert.timer
```

Thresholds live in `$HOME/llmux2/alerts.toml` (`--config` overrides). A missing
file means only reachability checks; every threshold is optional and unset
checks are skipped.

```toml
listen = "127.0.0.1:8090"          # default: recorded active.json listen
key_file = "/home/opc/llmux2/dashboard.key"  # bearer for /admin stats
failure_ratio = 0.2                # new failures / new attempts per deployment
min_attempts = 10                  # window floor for failure_ratio (default 10; 0 disables it)
max_cooldowns = 2                  # more than this many cooling deployments
max_disabled = 0                   # any unexpected disabled deployment alerts
```

The dashboard key is sent over plain HTTP only to loopback or to an IP address
currently assigned to the same host. The second form keeps authenticated alerts
working when the gateway binds an explicit LAN address such as
`192.168.1.20:8090`: because the alert timer is co-located, the operating
system keeps that connection on the host. An IPv4-mapped IPv6 spelling such as
`[::ffff:192.168.1.20]:8090` is treated as the same IPv4 address for this
locality check. When an IPv6 target carries an interface scope, that scope must
be the interface that owns the target address; an unknown or mismatched scope is
not accepted as proof of locality. A target not assigned to the host is refused
before connecting. Monitor that deployment from its own host, or run the check
behind a loopback forward such as
`ssh -N -L 127.0.0.1:18090:192.168.1.20:8090 opc@host` with
`listen = "127.0.0.1:18090"`; do not expose the key to plaintext network
traffic.

`max_disabled` counts unexpected disabled deployments and every
`not_provisioned` deployment. A deployment disabled only as an intentional
config park is excluded when `/admin/deployments` explicitly reports its
nonempty credential, `credential_disabled_in_config: true`, and
`credential_admin_enabled: false`; missing or unclear lifecycle fields keep
the existing conservative count.

`failure_ratio` compares new `failed_attempts + stream_errors` against new
attempts (`routed + failed_attempts` — `routed` already counts requests that
later error mid-stream) since the previous run's counters, persisted atomically
in `$HOME/llmux2/alert-state.json`. Values outside `0..=1` (including `nan`)
are rejected as config errors. The
first run (or any run after counters reset, e.g. a reload or restart) records
a baseline and cannot breach the ratio. Wire notifications with
`OnFailure=` on `llmux2-alert.service` or a journal watcher; the tool itself
only reports.

## Rollback and deliberate stop

Redeploy a known-good binary/config using the same command; the currently live
slot drains only after the rollback slot is ready. Retain release artifacts
outside the two slots (a subsequent deploy can overwrite the inactive slot).
The same helper can roll back to older builds with free-only chat probes and
model billing markers; no new health header is required.
For a deliberate outage, first stop `llmux2-guard.timer`, then stop both slot
units. To undo migration, stop the timer and both slots before re-enabling the
old single-instance unit; that transition requires a maintenance window.

## Synthetic route probes

`llmux2-probe` exercises the running gateway like a client would. Every run
checks `GET /healthz` and `GET /v1/models`, then sends a one-token
`POST /v1/chat/completions` to `--per-run` canonical models (default 1),
walking the sorted model list across runs via a cursor in
`--state-file` (`$HOME/llmux2/probe-state.json`). Rotation keeps provider
quota cost bounded: one synthetic request per interval instead of one per
model. `--all-formats` additionally probes `/v1/responses` and `/v1/messages`
once each with the first model, covering the other inbound wire formats.
`--models a,b` pins an explicit set instead of rotating.

The state file also accumulates each lane's consecutive failure streak, and
each probe publishes its latest observation to the shared budget ledger so a
unit whose budget skips a lane still follows recoveries and 404s the other
unit saw. A lane whose last `--dead-after` probes (default 2) all returned
404 — a deterministic "the upstream cannot serve this" — is listed by its
canonical name under `dead` in the report, and `--dead-file PATH` writes
`{"schema_version": 1, "run_id": …, "observed_at_unix": …, "models": […]}`,
which `llmux-import --exclude-models` consumes and the deploy guard reads as
evidence, so the next import drops them instead of advertising them. The guard
refuses a nonempty list without its run id and a past observation time: a
copied or hand-edited list is not evidence that a lane was probed dead. An
empty list explains no removal and needs no evidence. Transient failures (429 cooldowns, 502
upstream errors) never count toward dead.

`--listen` defaults to the gateway's default `127.0.0.1:8080`; the shipped
unit passes `127.0.0.1:8090` for the OCI slots.

A separate low-rate sweep covers the whole catalog: `llmux2-sweep.timer`
(`OnCalendar=daily` with `RandomizedDelaySec=86400`, so enabling it never
fires a sweep immediately) runs `llmux2-probe --sweep`, which probes every
listed model once in a single run without moving the rotation cursor,
using its own state file (`probe-sweep-state.json`) and writing the dead
list, with the run that observed it, to `dead-models.json`. The sweep only probes models `/v1/models`
marks `billing = "free"` — models with any paid or quota-capped leg
(Morph, xAI, Anthropic, Workers AI, and other billed providers) are
skipped, derived from each emitted deployment's `billing` marker rather
than a hand-kept list, so it can never spend on billed routes. Custom
provider legs bill by default; `--free-providers` marks a provider id or
host free when the file records evidence for it; a free plan on a builtin
provider key (Gemini API free tier) needs a `"kind": "connection"` entry with
that key's export connection id, and Workers AI legs need a
`"kind": "workers-account"` entry with the Cloudflare account id (Workers Free
account); kinds never match each other's identities. OmniRoute
fallback legs are billed (they forward to billed upstreams) but exempt
from a model's `free` flag; sweep probes send `x-llmux-free-only`, under
which billed legs are never candidates. Only an upstream's own
model-not-found counts as dead evidence — a free-only request with no
usable free leg answers 429, so cooling or rate-limited free legs and
OmniRoute-only models are never pruned by the skip alone. Two 404s only
confirm death when they are `--dead-min-gap-hours` apart (the shipped sweep
passes 6, the binary default is 0 for the legacy pinned list) and no buyer
attempt reached that lane from the first 404 on — the lookback opens at that
404, not at the shorter `--recent-success-minutes` skip window, because a
sweep run may be a week after the 404 it is confirming. Two answers seconds
apart may describe one outage. A buyer served after a window opened
describes the route before a later 404, not after it, so that later 404
restarts the window instead of being blocked by the older serve. One sweep sends one token-bearing request per free
advertised model, so keep its cadence low; the curated `--models` pin on
`llmux2-probe.service` never builds streaks for the long tail — the sweep is
what feeds `--dead-file` for the full catalog.

The sweep's target set is the free lanes it can see *declared*, never the
lanes that happen to be servable right now: the catalog's `billing = "free"`
entries plus the free ids it remembers in `--targets-file`
(`probe-sweep-targets.json`, rewritten each run — a lane the catalog marks
billed leaves the set, a lane the catalog does not list at all stays).
That is why a lane a 404 park or a PR #398 quarantine hid from `/v1/models`
still gets its evidence collected instead of waiting for a buyer who will
never come. `--sweep-max` (25) bounds one run: the lanes that have waited
longest for a turn go first, then the coldest buyer traffic, then name, and
the rest report `skipped = "over_cap"`, so widening the set never widens the
spend. Each probe stamps the lane's turn in the sweep state file, so a set
wider than the cap rotates across runs whatever the interval between them
(the shipped timer is weekly) and live buyer traffic cannot reshuffle a
rotation into starving the tail. A confirmed exclusion stays in
`--dead-file` through the gateway's own `Unknown model` answer that follows
a prune: that answer is not death evidence, but it cannot revive a lane
either. Only a provider success lifts it, including one another unit
recorded in the shared ledger while this run was spaced out or over its cap.

`llmux2-prune.timer` (weekly) then re-runs the import with
`--exclude-models dead-models.json` and deploys through `llmux2-deploy`, so
dead routes stop being advertised without manual pruning. The service runs
`llmux2-prune.sh`, which the release installs at
`~/llmux2/bin/llmux2-prune.sh` beside
`~/llmux2/bin/llmux2-prune.sh.sha256`, the hash of those installed bytes.
The wrapper's first step compares its own bytes with that hash and refuses to
run on a mismatch, so a box cannot keep an older contract or a local fork of
the script after a release install. That hash proves the installed bytes and
nothing about where they came from: a release that ships a bad wrapper hashes
it consistently, so review of the release, not this check, is the provenance
gate.

**Input source (I3, decided 2026-12-28).** The regeneration input is a
retained snapshot plus `<snapshot>.manifest.json`, not a live dump. Prune
resolves the file in this order: `LLMUX_IMPORT_SNAPSHOT` from `import.env`;
the default `~/llmux2/export.snapshot.json`; `--input PATH` in `IMPORT_FLAGS`
(the hold records that same path); or, only when none of those is configured
and `export.snapshot.json` is absent, the legacy transient
`~/llmux2/export.json` that an older drop-in still produces. A declared
snapshot may be neither reserved transient nor a hard link to one, and each
of those declarations is checked on its own: a reserved name in the
environment or in `--input` is refused even when the other one names a valid
file. Before the
candidate is removed or the import starts, the wrapper refuses an absent file,
a mode other than `0600`/`0400`, and a manifest that is absent, stale,
future-dated, back-dated, or short of the serving inventory. A
retained snapshot is read only after those checks pass; the legacy transient
is shredded on exit, so no path reuses it silently.

**The producer is tracked and released, but nothing starts it.** The box's
dump step — open the OmniRoute database read-only, decrypt the `enc:v1:`
fields with `STORAGE_ENCRYPTION_KEY`, print the rows — is the only thing that
produces the snapshot prune reads. `deploy/producer/dump-omniroute.js`
(sha256 `76efc7f4…`) is the box's, copied verbatim; the drop-in
`deploy/producer/refresh-export.conf` extends that dump step with the two
tracked stages below, so it is not byte-identical to the box's old drop-in.
A release installs them at `~/llmux2/bin/` beside the tools; neither is in the
release's systemd set, so an install starts nothing. A site opts in by
copying the drop-in to
`~/.config/systemd/user/llmux2-prune.service.d/refresh-export.conf` and the
dump to the path the drop-in names (`~/llmux2/dump-omniroute.js` on the box;
edit both paths when the site root differs), then running
`systemctl --user daemon-reload`. The drop-in runs the whole sequence under
`umask 077`: dump to a private temporary, `export-filter` to a second
private temporary, atomic `mv` over `export.snapshot.json`, then
`snapshot-record` writes `export.snapshot.json.manifest.json`. No raw dump
is retained and no temporary survives the step. The wrapper refuses a
snapshot with a looser mode. Whether the dump can run stays site-local: it
needs that container, that database and that key, and this repository
neither starts nor reads them.

**A site whose container cannot be asked uses the host producer instead.**
`deploy/producer/dump-omniroute.py` reads the same database on the host
through a vendored APSW wheel and decrypts the same `enc:v1:` fields, and
`deploy/producer/refresh-export-host.conf` is the drop-in that runs it and
then the same two tracked stages, recording `--source host-sqlite-dump`.
The wheel is site data: its exact file name, version and sha256, the install
step, the cutover and the rollback are in `deploy/producer/HOST.md`. The
container pair stays released until a site cuts over, and the host pair
starts nothing either. The dump runs as root because the database's directory
is not traversable by the deploy account, so the drop-in names one root-owned
executable and nothing else, and the script, the vendored wheel and the
wrapper live outside every directory that account can write; `HOST.md` carries
the paths and the single sudoers rule. A table with zero rows is `[]`, as in
the container dump, so an empty table never stops prune.

Everything after the dump is tracked and shipped too: `llmux2-deploy
export-filter` applies `export-filter.toml` to the dump (drop the self-bridge
node and connection, copy the approved Dahl key from the site's secret file,
drop the ling-3 combo and its prefix mappings); with no `--rules` it reads
`<root>/bin/export-filter.toml`, the copy a release installs beside the
tools. `llmux2-deploy snapshot-record` writes `<snapshot>.manifest.json`.
The tracked drop-in performs the sequence in order, with no operator command
between the steps: `llmux2-deploy export-filter` reads the dump's private
temporary, writes a second private temporary, and the step then replaces
`~/llmux2/export.snapshot.json` atomically. The drop-in reads `"slot"` from
`~/llmux2/active.json`, the same pointer the wrapper reads, and calls
`llmux2-deploy snapshot-record --export ~/llmux2/export.snapshot.json
--active ~/llmux2/llmux-$slot.toml --source omniroute-sqlite-dump` on the
slot config the gateway loads (not the pointer JSON, which is not a
configuration). It refuses before the dump when the slot is unreadable or
that file is missing. A site that installs the drop-in
therefore needs no manual filter or manifest step before the weekly prune.
The filter's output must not be a reserved transient (`export.json` or
`export.filtered.json`): it is the retained snapshot, and the manifest must
describe bytes the site's own producer made, not a renamed dump.
`export-filter.toml` is data: an id, a column or a secret path that moves is
a data edit. Nothing here restores OmniRoute, runs a container, or derives
input from the gateway. `producer.env`, when present, only declares a
site-local
producer's prerequisites (`PRODUCER_CONTAINER`, `PRODUCER_IMAGE`,
`PRODUCER_DB`, `PRODUCER_KEY`); the wrapper checks those declarations and
produces nothing. A raw dump is not a substitute for a snapshot: the importer
needs the filtered export plus the manifest, so a site that has neither stops
at the snapshot check or the manifest check and the unit's `OnFailure`
alerts: that stop is the correct state, not a bypass.

The wrapper then:

- proves the producer's declared prerequisites from `~/llmux2/producer.env`
  (`PRODUCER_CONTAINER`, `PRODUCER_IMAGE`, `PRODUCER_DB`, `PRODUCER_KEY`)
  before it reads any input, so a missing container, image, DB or key is a
  named failure here instead of an opaque systemd `ExecStartPre` error. The
  wrapper never chooses how the snapshot is produced, never produces one, and
  never assumes one: with no `producer.env` it proves nothing and only the
  snapshot and its manifest decide. When one is declared, `podman container exists` and
  `podman image exists` are queries about that declaration — the wrapper
  never starts, execs into or reads a container. Note the repository: the
  live path is the drop-in's rootful call
  (`sudo -n podman exec -i omniroute node - < dump-omniroute.js`, `refresh-
  export.conf`), and a plain `podman container exists` without sudo answers
  for the user's own store, where the container is not. A site whose producer
  lives in the rootful store must declare it in a way its wrapper can prove,
  or declare no container and lean on the snapshot contract. `producer.env`
  is read as a declaration only: it is sourced in a subshell that must finish
  and print its sentinel, so a file that redefines `fail()`, clears `set -e`
  or calls `exit 0` stops the run instead of deciding it;
- refuses to run while an untracked helper is still installed, because the
  new wrapper stops calling its step and each turns a missing precondition
  into a silent success instead of a failure: `filter-export.py` (it rewrote
  a connection key from a secret file), `site-patch.py` (it appended a block
  when its anchor was missing and exited 0), `apply-runtime-state.sh` (it
  re-applied a credential's disabled state through the admin API and skipped
  when the id was absent) and `sync-ci2-models.sh` (it re-derives
  `allowed_models` with `podman exec` against the live `omniroute` container,
  and it is the script the live 15-minute `omniroute-keysync.service`
  timer runs — stop and disable that site-local unit first, an operational
  change the site owner approves, or every keysync run fails if the script is
  removed while the unit is enabled). Any other top-level `.py`, `.sh` or
  `.bash` file in `~/llmux2`, dotfiles included, is refused the same way.
  Their behavior belongs in tracked data: `import.env` flags,
  `site-patch.toml` blocks, or `disabled = true` on the credential in
  `site.toml`; the catalog is the importer's own output. Two limits are
  stated rather than fixed. The scan knows the four hook names at any depth
  plus every top-level script, so a helper under another name in another
  subdirectory passes this check; the new wrapper still stops calling it, and
  that limit stays stated. The filter's three rules do have a tracked
  equivalent — `export-filter.toml`, applied by `llmux2-deploy export-filter`
  — but this wrapper does not call it: the snapshot it consumes must already
  be the filter's output plus a manifest, so a site with only a raw dump still
  stops at the snapshot check by design. Because prune never invokes the
  filter, no filter artifact exists to print a value; the filter's own
  no-echo tests cover what it does run. The released wrapper executes no
  container step;
- requires `<snapshot>.manifest.json` beside the snapshot it will import and
  checks the statement before the import starts: `schema_version = 1`,
  `observed_at_unix`, `source`, and the models, deployments and credentials
  the producer says it covers. A missing, stale (older than
  `LLMUX_SNAPSHOT_MAX_AGE_SECONDS`, default 86400), back-dated, or
  serving-inconsistent manifest stops the run. The check reads the snapshot
  bytes only to prove they existed before the statement was made; it never
  parses the snapshot, so a producer that over-states its coverage is caught
  by the inventory guard at deploy time instead;
- treats the snapshot as a secret file, because it is one: the dump, wherever
  the site's producer runs it, opens the producer's database read-only,
  decrypts the `enc:v1:` fields with the producer's
  `STORAGE_ENCRYPTION_KEY` and writes the result, `api_keys` rows included,
  to stdout. The wrapper refuses a snapshot whose mode is not `0600`
  (or `0400`) before the freshness check, and nothing here prints a value
  from it: every failure names the path, the mode, the age, or the missing
  coverage, and the manifest carries the producer's coverage plus the
  observation time, never key material. The candidate the importer writes is
  created `0600` too. A site whose producer writes a looser mode must
  `chmod 600` the file after producing it, or prune fails closed;
- shreds the old filter's artifact, `~/llmux2/export.filtered.json`, on every
  exit path, success or failure. The installed wrapper's `EXIT` trap removed
  only `export.json` and left the filtered file — the file the filter wrote
  after reading the secret file and the one the wrapper then imported — on
  disk. It may not outlive a run, and it may not be declared as a snapshot.
  The box still held 14 files with decrypted keys when this was written, 10 of
  them mode `0644`; their owner is narrowing the modes to `0600` first, and
  deleting them is the owner's decision. A file already left behind is
  outside this wrapper's reach until the next run;
- regenerates `llmux-next.toml` with the site's supplemental importer flags
  sourced from `~/llmux2/import.env` as a bash array (`IMPORT_FLAGS=(--omniroute-fallback
  … --nous-state …)` — the same arguments the original import used, so a
  prune never shrinks the catalog);
- merges the site's overlay (`~/llmux2/site.toml`: extra `[server]`/`[routing]`
  settings and site-added credentials/models) via `--overlay` — required, so
  a prune never drops local settings; an empty file is a valid no-op;
- applies the site's declared deployments from `~/llmux2/site-patch.toml`
  with `llmux2-deploy site-patch`: a rule whose anchor model the candidate no
  longer carries is a warning and changes nothing, as the helper did,
  each inserted block is re-read to prove it sits where its anchor declared,
  a rerun of the same input produces the same bytes, and an existing leg may
  not be rewritten or moved. A declaration may not carry key material either:
  a secret-shaped field at any depth (`api_key`, `key`, `token`, `secret`,
  `password`, … inside a subtable as well as at the top), a `headers` value
  that is not a table, a secret-carrying header, or userinfo in `base_url`
  (`https://user:pass@host`) is refused without echoing the value, because a
  deployment names a credential id and the key stays in `~/llmux2/secrets/`.
  The header names refused are a denylist (`authorization`,
  `proxy-authorization`, `x-api-key`, `api-key`, `x-goog-api-key`, `cookie`,
  `set-cookie`, `x-auth-token`, `x-access-token`), not an allowlist of every
  HTTP header, so an unlisted name can still carry a token. The contract is a
  declaration file, not a general HTTP surface: a deployment that needs
  per-request headers is outside what this check can promise.
  `schema_version = 2` is the regeneration rule set the box's `site-patch.py`
  really applied: the tracked `site-patch.toml` declares every model,
  provider, id and URL, and `llmux2-deploy site-patch` runs the rules in the
  order the helper ran them — model shells, the per-model drops and
  corrections, the document-level inserts, the deny and catch-all rules, then
  lane expiries and the vibe restore plus its second lane. A declaration's
  anchor model is reported and skipped, exactly as the helper skipped it with
  `exit 0`; a present anchor whose declared leg disappears altogether still
  fails the run. `schema_version = 1` with no
  `[[patch]]` entries is still a valid no-op, but the file itself is required.
  The `[expiries]` and `[parked]` tables are the box's separate
  `lane-expiries.toml` carried verbatim: the same 9 deployment ids, the same
  RFC3339 dates and the same 3 parked ids. The rule is unchanged — a date that
  has passed, or a parked id, is stamped `1970-01-01T00:00:00Z`; a future date
  is written as itself; an id the candidate no longer serves is a warning.
  That file therefore has no reader in the tracked flow: a site installs this
  `site-patch.toml` and deletes `lane-expiries.toml`.
  Parity with the helper is compared on parsed TOML, not bytes: the helper
  edited text, this stage re-emits the parsed document, so comments and
  layout change while every field does not. The differences are named in
  `REPORT.md`; one value the helper wrote is worth knowing here: its
  vibe-clone rewrite passes an inline `(?m)`, so the `priority` line did
  match and the inserted clone got priority 1, not the primary's 0. That
  value is data here (`[vibe.lane2] clone_priority = 1`), not a code
  default;
- passes the deployed slot's own `--listen` address read back from
  `active.json` (deploy rejects a regenerated config on a different port);
- removes only the stale candidate config — the shared `~/llmux2/secrets/`
  directory is never deleted: the importer reuses identical secret files
  and aborts on any that differ, so both slots always resolve the same
  `file:` references;
- verifies the patched candidate with `llmux-import --verify-trusted` before
  the hold: the trusted free-route guard compares the bytes the declared rules
  produced with the serving slot, so a rule that restores a served leg's class,
  credential or address passes and a leg still carrying another supply stops
  the run. It writes nothing, so a refusal leaves the candidate and both slots
  untouched;
- holds every billing class that drifted from the served slot through
  `llmux2-deploy hold-drift` (no acknowledgment is ever supplied), records
  the held plan and the build inputs it consumed, and fails the run before
  any swap when the hold refuses the candidate;
- deploys only after the inventory guard compares the candidate with the
  serving slot using the gateway's own parser. A candidate that drops a served
  model, deployment or credential fails the deploy. Three reviewed files
  explain a removal: a model named in `dead-models.json`, and only when that
  file carries the sweep's `run_id` and `observed_at_unix`; a leg named in
  `bin/parked-legs.toml`; and every leg, the models left with no leg, and the
  own row of a credential named in `bin/retire-credentials.toml`. Both site
  lists are read only when the installed bytes match the hash the release
  wrote. A credential no entry retired is still never explainable, additions
  are always allowed, and a changed billing class is the billing gate's call,
  not this guard's;
- deploys the installed release binary with `--canary 300` so a bad
  regenerated config never takes the port alone;
- reads a retained export snapshot (by default `~/llmux2/export.snapshot.json`;
  set `LLMUX_IMPORT_SNAPSHOT=/absolute/private/path` in `import.env` to override it,
  or name the file in `IMPORT_FLAGS` as `--input PATH` — the hold then records
  the same file the import read, not the environment default);
- cleans up the legacy transient `~/llmux2/export.json` when selected as
  a fallback, including on an early failure before a snapshot is configured.
  If the file has multiple hard links, prune removes only the transient
  name without overwriting the shared data, and its manifest goes with it;
- skips the run entirely when no sweep output exists yet.

**Retiring a credential's whole supply.** `deploy/retire-credentials.toml`
ships with the release at `~/llmux2/bin/retire-credentials.toml` beside its
`sha256` sidecar. One entry names a credential, a reason and an evidence date,
and the guard accepts the removal of every leg that draws on that credential,
the models that lose their last leg with it, and the credential's own row. The
credential axis is what matches, not an id prefix, so a leg whose id does not
carry the credential's name leaves with the same entry. A missing file explains
nothing, and a present file is read only when its bytes match the released
hash, so the box cannot widen what a deploy may remove without a new release.
A declaration whose supply the candidate still carries is a no-op: the
declaration is a permission to explain a removal, never an instruction to make
one. Once the retirement is done the declared credential is no longer served,
so that entry is inert and reported: it never blocks a later deploy, a rollback
that re-adds the credential, or a release that clears it, and a mistyped entry
still leaves its intended removal refused. `deploy/prune.sh` proves the installed
file against its released hash and passes it to both readers, and the
regeneration guard does not restore a free route, or the credential row under
it, that the input no longer carries under a retired credential. Undoing it
means deleting the entry and shipping a release.

The weekly timer last fired at 2026-12-25 12:43:58 UTC and failed after two
seconds. `/var/log/messages` shows where: `filter-export.py` succeeded at
12:43:58 (`connections 36->35 dahl_secret_override=1`), the import produced
338 models at 12:43:59, site-patch finished at 12:44:00, and `llmux2-deploy`
exited 1 at 12:44:00 with `billing classes differ from active slot a;
acknowledge exactly these changes:` plus 127 `--ack-billing-change` entries.
The run stopped at the billing class gate — not at a missing container, a dead
producer, or the filter. That gate is deliberately left to a human: this
wrapper never supplies an acknowledgement, so a regenerated catalog whose
billing classes drift from the served slot stops here for a person to
acknowledge, and a weekly unit that finds 127 drifts keeps failing until
someone does. This repository ships the producer itself — the dump and the
drop-in — but nothing runs it: if the snapshot or its manifest is absent or
stale, the run fails closed, and a site that has not installed the drop-in
stays stopped.

**Deployment prerequisite.** The wrapper's hash, the manifest contract and
`site-patch.toml` are all mandatory, so the weekly prune fails closed until
(a) a release has installed `llmux2-prune.sh`, its `.sha256` sidecar, and the
tracked copies `bin/site-patch.toml`, `bin/export-filter.toml`,
`bin/retire-credentials.toml`, `bin/dump-omniroute.js` and
`bin/refresh-export.conf` via autodeploy, and
(b) the operator has copied `bin/site-patch.toml` to
`~/llmux2/site-patch.toml` (prune reads the root file, so a release never
overwrites the site's edits there), installed the producer drop-in on the
site's prune unit, and removed the five untracked helpers, declaring what
replaces them:
`site-patch.py`'s blocks are the shipped
`site-patch.toml` (`schema_version = 2`, including its `(v)`/`(v2)` rule that
keeps the `vibe/*` models free — the 13 `upstream-mistral-vibe` legs stay free
because `[[vibe]]` and `[vibe.lane2]` carry that rule, not because of the old
script), `filter-export.py`'s three rules are the shipped
`export-filter.toml` applied by `llmux2-deploy export-filter`, the disabled
credentials from `apply-runtime-state.sh` are `disabled = true` entries in
`site.toml`, and `sync-ci2-models.sh` is removed after its unit is stopped.
`lane-expiries.toml` (installed 2026-12-27) is not a helper but loses its
reader once `site-patch.toml` schema 2 is installed: its `[expiries]` and
`[parked]` data is carried there verbatim, so the file goes after that install.

On 2026-12-28 both halves were still missing on the box: there was no
`~/llmux2/site-patch.toml`, so the next run stops at the wrapper's site-patch
check before it ever looks at a snapshot; and there was no
`export.snapshot.json.manifest.json`, so the retained `export.snapshot.json`
(a copy of the legacy dump) stops at the manifest check once the patch file
exists. Copy the release's `bin/site-patch.toml` to
`~/llmux2/site-patch.toml` with the site's edits, produce the filtered
snapshot and its manifest with the tracked producer above, and only then
remove the helpers. Do not rename
`export.json` to `export.snapshot.json`: the replacement is the filter's
output, not a renamed dump. A hard link to `export.json` is refused as a
reserved transient, and a raw copy has no manifest to describe it.

The four helper scripts are refused by name whatever their content, so they
must actually go. `lane-expiries.toml` is data and goes with the schema-2
install above. Removing them, and stopping the keysync unit, changes nothing
today, in this order:

- `apply-runtime-state.sh` re-applied `disabled` on
  `upstream-2dde6243-21b6-42a1-8d53-459cb5025603` and
  `upstream-19ae7740-1f1b-4828-81ed-7f5053941f8e`. Those ids appear in neither
  serving config (44 credentials each), nor the admin API listing, nor the
  three import sources, so the step is already a no-op and losing it re-applies
  nothing;
- `sync-ci2-models.sh` is the `ExecStart` of
  `~/.config/systemd/user/omniroute-keysync.service`, a live 15-minute timer
  job whose last run exited 0 and whose journal shows no failures. It works
  through the rootful store; the `omniroute` container is healthy there. So
  the unit must be stopped and disabled **before** the script is removed, or
  every keysync run fails if the script is removed while the unit is enabled. That unit is site-local:
  no code here owns it, stopping it is an operational change for the site
  owner, and `allowed_models` has to come from the importer's tracked
  catalog rather than from that script.

That is deliberate: the previous box ran a local fork of the wrapper with
untracked postprocessors, and both failures are exactly what the contract
refuses.

**Billing classes on the box are not evidence.** `~/llmux2/billing-provenance.json`
records all 1,041 serving legs as `reason_code=unknown` with
`reason_source=config_only`: the served classes are the values the config
kept, not observations of what the supply costs. The box's installed wrapper
predates #240, so it passes no `--trusted-config`, and the candidate recomputes
every class from the importer's evidence: legs whose free class has no evidence
come out `billed` — the 67 metered `mistral` legs and the 3 `100milionseek`
legs today — and the deploy gate then demands an acknowledgment for each of
them. This wrapper adds no such flag and keeps no unproven free class:
preserving a class without evidence is the site owner's decision, recorded as
one acknowledgment per leg, never a default of the prune path. The
`--trusted-config` line in this wrapper comes from #240, whose scope is a lane
the regeneration dropped, not a class that survived. The class a leg lands at
after the declared rules is what the post-patch verification compares with the
served slot, so a rule that reclassifies a served free leg is the rule's
decision and any other change of that class is still a regression the run
refuses.

`llmux2-prune.service` carries `OnFailure=llmux2-alert.service`: a failed
weekly run starts the alert evaluator, so the failure is evaluated against the
shipped thresholds and lands in the alert journal, and a site that pushes
notifications wires its own notifier to that trigger. The unit stores no
notification credential.

Before any change to the export path, save a final export using the same site filters
as before (such as removing self-references); that saved and filtered file is
the snapshot, because prune does not filter it. Keep the snapshot outside
version control in an owner-only location (file mode `0600`). It contains
plaintext credentials. The name `~/llmux2/export.json` is reserved for
transient exports; prune rejects a snapshot at that path or a link to
the same file without deleting it. Remove the site-specific
`llmux2-prune.service` drop-in that dumps from the container and any
site-local `sync-ci2-models.sh` call
in the installed prune wrapper when installing the updated wrapper. Stop
`omniroute-keysync.service` and its timer before deleting the
`sync-ci2-models.sh` they run, or every keysync run fails. For a
manual regeneration, pass the snapshot as `--input` or set
`LLMUX_IMPORT_SNAPSHOT` when invoking `llmux-import`.

If neither a snapshot override nor a default snapshot is present, prune
can still use a legacy transient export supplied by an older drop-in.
If its input is unavailable the import fails and prune does not deploy.
Deploy follows the normal slot-swap rules; rollback is a redeploy of the
known-good config.

## Runtime leg state and how each change reaches the running server

The running server holds two things apart from its binary: the TOML config
it was built from, and the **runtime leg state file** (`server.leg_state_path`,
default `llmux-leg-state.toml` next to the config). The state file is the
server's own state, is not part of any TOML, and survives a redeploy: a
`[[leg]]` row parks or releases a leg, and a `[[ledger]]` row meters a free
quota. When a leg is both in the config and in the state file, the state file
wins for park and recovery; the config wins for `disabled = true`, a closed
credential and `expires_at`, which the file can never reopen.

| Change | Where it is written | How it reaches the running server |
|---|---|---|
| Park a leg (quota spent, gone, 402) | `[[leg]] state = "parked"` in the state file | **State-file poll**: `server.leg_state_poll_interval_secs` (default 60 seconds; set it to 0 to disable). No reload, no redeploy. |
| Recover a leg (reset, row dropped or `state = "active"`) | the state file | the same poll |
| Billing correction (`CorrectionToFree`), free_until, adoption candidate | a `[[leg]]` row in the state file | the same poll (a candidate is not a park; it only records the observation) |
| Free-quota ledger: cap, reset, 90% park | `[[ledger]]` in the state file | read at start and on `/admin/reload`; the poll does not rebuild ledgers, so a ledger row added later needs a reload |
| New credential, new model, `[server]`/`[routing]` setting, `site.toml` overlay | the slot TOML (`llmux-next.toml` + `--overlay`) | `llmux2-deploy` slot swap, or `POST /admin/reload` when the file on disk changed |
| `disabled = true` for one credential | the config, or `POST /admin/credentials/{id}` | `/admin/reload`, or the admin call |

`server.leg_state_poll_interval_secs` defaults to 60 seconds, matching the
shipped discovery deployment. Set it to 0 to turn the poll off; then the file
is read at start and on `/admin/reload` only. A malformed file changes nothing
on a poll (the previous parks stay and the error is logged), and the poll
clears only the park the file installed, so a budget-guard or spent-balance
park on the same leg stays.

`/admin/reload` needs `dashboard_key`; how operations calls it is left to
the operations wiring (this change does not call it).

### `llmux2-discovery.timer`

`deploy/systemd/llmux2-discovery.{service,timer}` is the discovery loop that
writes the state file: every 5 minutes it resolves the recorded active slot's
TOML from `active.json` and runs `llmux-import --scan-free PROVIDER
--scan-config <active-slot-toml>` once per provider. The Experiential run
adds `--scan-metadata-only`: it reads account and plan metadata for the exact
`deepseek-v4.1-flash` entitlement and never probes chat completions. The
verdict applies structurally to every deployment on that account and host
that still sends exact upstream `deepseek-v4.1-flash`, whatever
customer-facing model name it has; exact `deepseek-v4.1-flash-1017` and
other services stay outside. If the scan cannot establish the entitlement,
it writes the same in-scope legs `paid_now` before failing visibly, so an
outage does not leave paid upstream dispatch open. The
scan uses that config's effective state path (`server.leg_state_path`, defaulting to
`llmux-leg-state.toml` beside the config). The timer is short so a park is
reflected in minutes, but each connected provider's `/models` is read at most
once per `--scan-min-interval` seconds (900 in the unit): the read time per
provider is kept in `--scan-last-read scan-read.toml`, and a run inside the
interval ends without contacting the provider. Only a completed scan inside
that interval backs coverage; a 429 or otherwise uncompleted attempt is a
throttled noncoverage skip. A missing or malformed read-time file reads
rather than starves a provider. Install it with the
other `llmux2-*` user units (`UMask=0077`, `%h/llmux2`). The trusted
autodeploy bundle carries the unit files and their hashes; after a verified
transition, and on an already-current repair pass, `llmux2-autodeploy`
installs the exact discovery service/timer bytes under
`$HOME/.config/systemd/user`. It enables the timer when those bytes change or
when a previous activation did not complete, then records a local activation
receipt. A later poll with unchanged, already activated units does not repeat
the enable or the slot transition. The shipped unit is user-level and names
`%h/llmux2`, so autodeploy installs and activates these units only for the
default `$HOME/llmux2` root. A nondefault `--root` skips their installation
and logs that limitation instead of scanning the wrong deployment.

### `site.toml` changes that have not reached the running config

`site.toml` is merged only when `llmux2-prune.sh` regenerates the config with
`--overlay`, so a `site.toml` edit after the last prune is not in the running
config until the next prune or a manual regenerate. Two ways to make such a
change apply without a redeploy, and the one chosen:

- **(i) Move it into the runtime leg state file** — chosen for everything
  the state file can carry: a park, a recovery, a billing correction,
  `free_until`, an adoption candidate. Write the `[[leg]]` row and the poll
  applies it in minutes; nothing else has to change.
- **(ii) Have the server re-read `site.toml` on a timer** — not chosen. A
  `site.toml` edit that adds a credential or a model is a config change: it
  needs validation, OAuth and key sources started, bindings built. The
  server already has exactly one path that does that safely, `/admin/reload`
  (re-read, validate, then swap; a bad file is rejected and the running
  config stays). A timer that re-read the overlay would re-run that path
  unattended on every tick, so a half-saved `site.toml` or a bad credential
  would be applied the moment it was saved. The config stays read on start
  and on an explicit reload; `site.toml` is read by the prune or a manual
  regenerate, and what it carries that is runtime state moves to (i).

Which applies to a given `site.toml` edit is for the operator who made it:
a park or a free-end date becomes a `[[leg]]` row; a new credential or model
waits for the next prune or a manual regenerate plus `/admin/reload`.

```sh
# llmux2-autodeploy installs the released wrapper and writes its sidecar hash
# from the installed bytes. A manual install has to write the sidecar too,
# otherwise the wrapper refuses to run:
install -m 700 deploy/prune.sh "$HOME/llmux2/bin/llmux2-prune.sh"
sha256sum "$HOME/llmux2/bin/llmux2-prune.sh" \
  | awk '{print $1}' > "$HOME/llmux2/bin/llmux2-prune.sh.sha256"
install -m 700 target/release/llmux-import "$HOME/llmux2/bin/"
systemctl --user enable --now llmux2-sweep.timer llmux2-prune.timer
```

## Free-model discovery

`llmux2-discovery.timer` (fires 120s after boot, then every 5 minutes)
runs `llmux2-discovery.service`, which loops every catalogue provider
in the importer's provider table (OpenRouter, Kilo, Kenari,
100milionseek and the rest) plus the special Experiential entitlement scan,
and runs `llmux-import --scan-free
<provider>` once per provider, passing the active slot config as
`--scan-config`. Providers with no deployment in that config are skipped
before any network read. Catalogue scans and the metadata-only Experiential
scan are metadata GETs only:
**zero model calls**, so a run cannot spend quota or bill an account.
Each run merges only its own provider's legs into the config's effective
runtime leg state file. The scan takes the same writer lock as gateway park
updates, reads the latest file inside that lock, and atomically writes the
merged state before releasing it; the catalog request stays outside the lock.
It honours
`--scan-min-interval 900` with `--scan-last-read
$HOME/llmux2/scan-read.toml`, so a provider is read at most once per
15 minutes however often the timer fires. That file keeps attempts apart
from successful coverage: a 429, an unreadable catalogue, or a failed state
write throttles the retry but does not count as coverage, while only a
completed scan whose state write finished can make the next no-op
`skipped-interval` coverage. A throttled no-op without that completion is
`skipped-interval-unverified` and stays noncoverage. The running server applies
the fresh state by polling the leg state file
(`server.leg_state_poll_interval_secs`), so parks, billing corrections
and new free variants apply without a redeploy and without a reload
step. That polling defaults to 60 seconds. Set
`leg_state_poll_interval_secs` under `[server]` in the site TOML only to
choose a different cadence, or set it to 0 to read the leg state file only
at startup and on `POST /admin/reload`; in that disabled case a discovery
write applies no earlier than the next restart. `server.leg_state_path` may be omitted: its default is
`llmux-leg-state.toml` beside the config file, which is where the unit
writes. A provider whose enabled scan fails fails the unit after the
remaining providers ran, so the failure is visible in the journal instead of
silently serving stale state. A connected non-public catalogue uses the
`api_key` credential already configured for one of that service's
deployments. An optional `$HOME/llmux2/scan-keys/<provider>` file overrides
that key for only the provider named by its filename.

```sh
systemctl --user enable --now llmux2-discovery.timer
```

Free, mutable and promotional aliases change daily or more often
(MODEL-IDENTITY-RULES §7); the 5-minute cadence with a 15-minute
per-provider floor keeps provider reads modest while parks and
corrections land promptly.

The probe reads the gateway client key from `--key-file`
(`$HOME/llmux2/client.key`), prints a JSON report naming each check's status,
latency and serving deployment, and exits 0 only when every probe passes;
a failed probe exits 1 and lands in the journal where the unit shows failed.
Install with the other binaries and enable the timer:

```sh
install -m 700 target/release/llmux2-probe "$HOME/llmux2/bin/"
systemctl --user daemon-reload
systemctl --user enable --now llmux2-probe.timer
journalctl --user -u llmux2-probe.service
```

Tune cadence with a timer drop-in and breadth with `--per-run`/`--models` in a
service drop-in. Probes send real provider traffic (one token per model), so
keep the total request rate well under the lowest provider RPM limit.
Each chat probe is budgeted so it does not spend free quota buyers need: a
lane with a routed buyer request in `logs/requests.jsonl` within the last
`--recent-success-minutes` (60) is skipped as `recent_success`, a lane the
gateway answered with 429 + `Retry-After` is skipped as `parked` until that
reset, and `--daily-cap` (4) limits each lane to that many probes per rolling
24 hours, spaced 24h/cap apart (`daily_cap`). Lanes are the catalog's
canonical `root`, so aliases share one allowance, and the ledger
(`probe-budget.json` beside the state file) is shared under a lock by the
hourly probe and the sweep. Skips report `ok` with their
reason in the JSON. Pass `--daily-cap 0` or `--recent-success-minutes 0` to
turn a gate off for a deliberate verification run.
Claude-family models are scarce by policy and are catalog-only by default: the
probe records catalog-present `scarce_claude` evidence without inference; a
pinned Claude model absent from the authenticated catalog fails instead of
looking healthy. Use `--probe-scarce`
only for a deliberate one-off verification, never in the scheduled unit. For
separate accounting, authenticate the probe with a dedicated client key whose
`[[server.key_policies]]` entry sets `traffic_class = "synthetic_probe"`.
