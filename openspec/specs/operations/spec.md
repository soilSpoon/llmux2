# operations

## Purpose

Operability and the engineering standards the project holds itself to.

## Requirements

### Requirement: Deployment attribution

The gateway SHALL count failures and skips per deployment in its authenticated
deployment stats using fixed class and reason names, without provider error
bodies, account identifiers, or request data. A failed attempt that moves the
request to a different deployment SHALL also increment the departing
deployment's `handoffs` counter; a retry on the same deployment is not a
handoff. An expired deployment gets the `expired` skip reason, not a failed
attempt. A deployment the provider does not provision gets the
`not_provisioned` skip reason and failure class, and a cooldown shared by the
credential reports `cooldown_scope: "credential"` rather than `"deployment"`.

#### Scenario: A routed request fails

WHEN a request fails after at least one deployment was attempted
THEN the gateway reports the final attempted deployment and total attempts
on the error response only when routing headers are enabled. A request that
fails before any deployment is attempted does not receive routing headers.

### Requirement: Standalone slot deployment tools

The non-default `llmux2-ops` workspace package SHALL build standalone
`llmux2-deploy`, `llmux2-guard`, `llmux2-autodeploy` and `llmux2-reload`
binaries installed under `$HOME/llmux2/bin`.
Production hosts SHALL NOT require Python or Cargo for deployment or recovery.
The tools SHALL serialize through the same deployment lock, use private atomic
file replacement, preserve the source and installed configuration checks,
observe seven stable unit samples at half-second intervals, and try health up
to sixty times per health window. Before sending any deployment probe, the
tool SHALL verify through Linux procfs that the observed MainPID owns the
server-side accepted socket. It SHALL NOT require a version-specific response
header. A healthy response SHALL be HTTP 200 with body `ok` and SHALL NOT
indicate HTTP/1 drain by closing the connection.
When replacing a live slot, the tool SHALL authenticate model discovery and
a non-streaming chat with the local probe key or, if its file is absent, the
first usable candidate `server.client_keys` reference. The tool SHALL resolve
environment key references from the candidate process, not the deploy shell.
The default probe
SHALL only send free-only requests and SHALL try up to three canonical free
models in catalog order, excluding Claude, models with upgrade substitutions,
and models whose configured `allowed_keys` exclude the probe key. A candidate
model SHALL have a free-only probe route only when its leg passes the
free-only eligibility gate: billing `free` or `included`, and no
`balance_consuming` marker, so a `free` leg whose meter draws a prepaid
balance SHALL receive zero free-only probe chats.
Selected models SHALL have disjoint sets of configured free
upstream hostnames. Repeated `--probe-free-model MODEL` arguments SHALL
restrict eligibility and set preference within ordinary and Workers AI selections, without bypassing the
free-only, Workers AI, or upstream checks. The tool SHALL log each attempted model,
its possible free upstream hosts and outcome, without credentials or
response bodies. A refused chat reply SHALL also log the HTTP status,
recognized usage keys and counts, a safe finish-reason label, and content
type, byte length, and content, reasoning and refusal field presence for up
to three choices, including refusal byte length when available, without
logging arbitrary keys or text. An unsuccessful attempt
SHALL advance to the next selected model unless the candidate indicates it
is draining. An explicit
`--probe-billed-model MODEL` SHALL instead allow one potentially billed chat
request per window to the selected canonical model when its catalog entry is
labelled `billed`, or when a non-fallback leg of it spends money: a leg
labelled `billed`, or any leg whose meter draws a prepaid balance
(`balance_consuming`), whatever its billing label. The tool SHALL read the
candidate config inventory to decide that second condition, so a
balance-backed model the catalog still labels `free` is accepted, and a
fallback leg SHALL NOT count as spending supply. A leg marked
`balance_consuming` SHALL count as spending whatever its billing label,
including `included` or `owned_subscription`; such a configuration SHALL
stay loadable and `doctor` SHALL report it as a billing disagreement
instead of refusing the config. The billed chat SHALL NOT carry the
free-only header, so the gateway may route it to a metered or
balance-backed leg. The tool SHALL refuse to stage a candidate if its
selected billed probe model has an upgrade substitution. The tool SHALL
require HTTP 200 with nonempty chat message content except for the Workers
AI probe described below.
When an active slot is being replaced and the probe is free-only, the tool
SHALL read the active slot's `/v1/models` with the same probe key and
free-only header before the candidate's readiness chat and count the
canonical `billing = "free"` entries on both slots. An entry is canonical
when its `root` is absent or equals its id, and an alias when `root` names
another model; a boolean `root` SHALL be read as that same distinction
(`true` canonical, `false` alias) so the two slots are counted alike
whichever way they spell the field. The tool SHALL refuse the handoff when
the candidate's count is below half the active slot's: `new slot exposes far
fewer free models than the active slot: N -> M`. The old slot SHALL keep
serving and the failed candidate SHALL be stopped like any other failed
readiness check. The comparison SHALL be skipped on a first install (no
active slot), for a billed probe, when the probe key is only an `env:`
reference (the candidate environment it reads does not exist yet), and when
the active slot cannot be read (HTTP error, transport error or a body
without a `data` list), since none of those is evidence about the candidate. The threshold is half rather than a
tenth: the regression it guards against (a readiness fix that let a build
through after it cut the free-only catalog from 167 models to 2) fails
either threshold, but a tenth would still pass a build that keeps only 15 of
167 models, while a deliberate configuration change removes a handful. The
operator-only `--allow-free-model-drop` flag SHALL skip this comparison; the
autodeploy timer SHALL NOT pass it.
If no ordinary chat passes, the tool MAY use one of its three free-only
attempts on a model with exactly one free-only leg at the official Workers
AI API and a credential-level token cap that resets at 00:00 UTC. The tool
SHALL use `Hi`, `max_tokens: 1`, and no second Workers AI leg in that probe
window. This probe MAY also pass on HTTP 200 with no chat error and a
choice with a message whose content is absent, null, empty, or
whitespace-only, provided `usage.completion_tokens` or
`usage.output_tokens` reports at least one token and the finish reason is
absent, null, or a string other than `content_filter`, `error`, or `failed`.
A Workers choice with any of those explicit failure reasons or a nonempty
message refusal SHALL NOT pass.
It SHALL sum today's reported input usage from the configured
request logs across outgoing and candidate sibling routes, including removed
routes, and skip the Workers AI attempt if that estimate leaves less than 10%
of the shared cap or cannot be established. The tool SHALL stream each
entire log in bounded memory because streams may be logged out of order.
It SHALL fail closed for logs over 256 MiB, rows over 16 MiB, truncated or
unreadable rows, and missing or ambiguous sibling usage. Operators SHALL
plan rotation before logs reach 256 MiB, retaining a complete UTC day in
the active log. Readiness SHALL NOT rotate or read rotated logs.
The estimate is against llmux2's token cap, not an exact reconstruction of
admitted tokens or Cloudflare's account-wide neuron balance. A skipped chat
SHALL NOT count as a readiness pass. The free-only allowance rule is unchanged.
For an optional `--canary SECONDS` window, both slots SHALL keep running
on the SO_REUSEPORT listener while the tool checks the new unit's PID and
restarts. Both probes SHALL pass before and after the window.
After the last probe and before stopping the old slot, the new unit SHALL
still be active, with the same MainPID and zero restarts. Health shall have
two-second connect and HTTP deadlines. Model discovery and each chat attempt
SHALL have a separate 30-second deadline. Systemctl and
configuration checks SHALL have 130- and 120-second deadlines respectively.

#### Scenario: An existing deployment changes billing class

WHEN exactly one slot is active and an existing deployment ID changes billing
class between that slot's TOML and the candidate
THEN the tool SHALL report the ID and both classes and refuse to stage or start
the new slot unless every transition is explicitly acknowledged with a matching
`--ack-billing-change LEG:FROM:TO` and no stale acknowledgments are supplied.
An omitted billing class SHALL mean `billed`, `owned_subscription` SHALL be
distinct, and additions and removals SHALL not count as flips. If the tool
cannot read the active slot's billing classes, it SHALL refuse to stage the
candidate. With no active slot, deployment SHALL not require a billing baseline.

#### Scenario: Prune holds a billing drift before staging

WHEN prune regenerates the candidate and an existing deployment's billing
class differs from the class the active slot serves
THEN `llmux2-deploy hold-drift` SHALL keep the active class for that
deployment where the active class cannot send a free-only request to a leg
that now costs money, so the following deploy needs no
`--ack-billing-change` for those legs, and SHALL record the plan, the classes
it read on both sides and the build inputs it consumed under the ops root
before the slot is staged. The class SHALL move only to the same supply: the
importer renumbers legs on every run, so a leg whose base URL, upstream model
or credential (or keyless provider) differs from the active slot's leg with
that id SHALL keep the class the candidate wrote, SHALL be recorded as
`unheld_needs_ack` with `reason_code` `supply_changed`, and SHALL NOT stop the
step: the deploy gate demands `--ack-billing-change` for it, so prune still
stops before the swap there. A leg whose active class may serve a
free-only request (`free`, `included`, or `owned_subscription` for a key that
opted in) and whose candidate class spends money (`billed`) SHALL NOT be put
back: the configuration records no evidence of why the class changed, so the
step SHALL leave the leg at the candidate class, record it as
`unheld_needs_ack`, and let the deploy gate demand `--ack-billing-change` for
it. Where the candidate class costs nothing per request, holding a `free`
class SHALL require the candidate leg to state the allowance the gateway
enforces — a token or priced cap on the leg, on its credential, on its shared
group or on the budget of the credit pool it draws on, with no expiry already
passed at the instant the run recorded; an expiry alone is not an allowance —
and the step SHALL stop rather than restore a free leg whose regeneration
dropped it. A leg absent from the active slot that claims free capacity (`free` or
`included`) SHALL be recorded as `deferred_new_leg` with the class it claims
and SHALL be left in the candidate rather than admitted or removed unreviewed,
and a deployment the candidate no longer carries SHALL be left to the deploy
gate, which compares only legs present on both sides. The step SHALL NOT
synthesise an acknowledgement, and prune SHALL NOT stage a candidate whose
hold step failed.

#### Scenario: Failed handoff before old-slot stop

WHEN the new slot fails to start, remain stable, return healthy, or serve
the authenticated chat probe
THEN deployment SHALL attempt to stop the new slot and leave the old slot
unchanged. If staging or any pre-handoff check fails, deployment SHALL restore
each replaced inactive-slot file to its previous contents and permissions, or
remove it if it did not exist before staging, only if no start was attempted or
the candidate stops successfully. If stopping fails, deployment SHALL leave the
candidate's launch files in place, retain any backups, and report their paths.
Deployment SHALL report stop and restoration failures alongside the original
error.

#### Scenario: A free upstream fails the readiness chat

WHEN a readiness chat fails and another selected model has disjoint configured
free upstreams
THEN the tool SHALL log the failure and try that model before refusing to
promote the slot, without exceeding three attempts per probe window.

#### Scenario: Candidate exposes far fewer free models than the active slot

WHEN the active slot lists 167 canonical free models for the probe key and the
candidate lists 2
THEN the tool SHALL refuse the handoff with `new slot exposes far fewer free
models than the active slot: 167 -> 2`, stop the candidate, and leave the old
slot serving.

#### Scenario: Candidate keeps most of the active slot's free models

WHEN the candidate lists 160 of the active slot's 167 canonical free models,
or the active slot lists none, or no slot is active
THEN the tool SHALL continue to the readiness chat without refusing.

#### Scenario: The two slots spell the base-model field differently

WHEN one slot's `/v1/models` names the base model in each entry's `root` and
the other's writes `root` as a boolean
THEN the tool SHALL count the canonical free models of both with the same
result, so a spelling difference alone cannot refuse or pass a handoff.

#### Scenario: Operator allows a smaller free catalog

WHEN the operator passes `--allow-free-model-drop`
THEN the tool SHALL skip the free-model comparison and keep every other
readiness check.

#### Scenario: Roll back to an older build

WHEN a candidate supports model billing markers and free-only chat probes
but serves only plain `200 ok` on `/healthz`
THEN deployment SHALL use the same socket ownership, inference and stability
checks before promoting it; no PID header or alternate helper is needed.

#### Scenario: Grace on the shared listener

WHEN the outgoing slot receives SIGTERM but still accepts connections during
its configured drain grace
THEN it SHALL keep serving `/healthz` with HTTP 200 and body `ok`, while closing
HTTP/1 keep-alive connections after each response.

#### Scenario: Canary window aborts before handoff

WHEN deployment runs with `--canary SECONDS` and the new slot restarts, stops,
or changes PID during that window
THEN the old slot SHALL remain active and recorded, and deployment SHALL stop
the new slot and restore its previous binary and config subject to the
failed-handoff cleanup rules above.

#### Scenario: Recovery and late handoff errors

WHEN neither slot is active and the recorded listen address is unhealthy
THEN the guard SHALL start the recorded slot.
WHEN deployment reaches old-slot stop and a subsequent operation fails
THEN it SHALL leave the new slot running and report that handoff stage.

#### Scenario: Deployment test ownership

WHEN CI runs deployment tests
THEN it SHALL run the Rust tests once in the coverage job, using fake waits,
and merge-gate Rust tests SHALL also run there rather than in the check job.

### Requirement: Trusted-main autodeploy

The repository SHALL publish a deployment candidate only from a trusted
`main` push workflow after the exact commit's required `check`, `coverage`,
`advisories` and `tlc` check-runs succeed. The workflow SHALL build the server,
importer and ops binaries on a GitHub-hosted ARM64 Linux runner through a
pinned zigbuild/glibc-2.34 link path, verify ELF64
AArch64 output, reject any glibc symbol requirement newer than 2.34, verify
that `llmux-server --version` embeds the full commit, and publish a rolling
tarball plus a machine-readable `latest.json` manifest. The mutable
manifest pointer SHALL be uploaded only after the commit's assets exist and
only while that commit remains current `main`. Pull-request and fork runs
SHALL NOT publish trusted candidates.

Production autodeployment SHALL be pull-based: `llmux2-autodeploy` polls public
GitHub metadata outward from the host without a GitHub credential, inbound
network path, SSH key, Python, or Cargo. It SHALL independently verify current
`main`, the required check-runs, workflow-run event/branch/path/success and
exact head SHA, manifest schema, tarball size and SHA-256, extracted file
hashes, and the embedded server commit before deployment. The trusted
tarball and manifest SHALL carry the autodeploy and discovery user-systemd
units as hashed operational inputs. For the default production root, tool
installation SHALL install the discovery service/timer from those verified
bytes into the user-systemd directory, atomically and privately. It SHALL
enable the timer when the installed bytes change or when a previous
activation did not complete. A local activation receipt separate from the
unit bytes SHALL make that retry converge without repeating the systemd
enablement of an unchanged, already activated installation. An
already-current gateway with missing, stale or unactivated discovery units
SHALL repair them through the same verified download path without repeating
the slot transition. Because the shipped user-level unit names
`$HOME/llmux2`, automatic installation and activation SHALL apply only when
the selected autodeploy root is that default root. A nondefault root SHALL
skip discovery installation and activation visibly rather than scan the
wrong deployment. It SHALL compare
the candidate with the serving or recorded baseline and refuse a behind or
diverged commit.

The agent SHALL reuse the active slot's exact current TOML rather than
regenerating configuration, preserve the active binary/config pair before a
transition, and invoke the existing `llmux2-deploy` path for the slot change.
It SHALL propagate its selected root to that deploy path and pass the active
slot plus SHA-256 of the active binary/config as an expected generation. The
deploy path SHALL revalidate that generation after acquiring `deploy.lock`
and before any file or slot mutation. Manual deployment, guard recovery,
prune deployment and autodeploy SHALL NOT overlap the actual transition, and
an intervening transition SHALL cause the stale automated deployment to stop
before mutation rather than overwrite it. After the transition, the agent
SHALL require HTTP 200 health with `x-llmux-build` exactly equal to the
candidate commit before recording success or installing the new ops tools. It
SHALL NOT record success until new ops tool installation completes. An
incomplete-installation failure SHALL be recorded as `installation_incomplete`
with retry backoff, preserve the staged release, and on a later poll retry
installation before allowing the already-current shortcut without repeating the
slot transition. It SHALL record success, failure, retry backoff and rollback
outcome in private
host state, and SHALL emit an alerting nonzero systemd unit failure on
deployment failure. If a failure leaves the previous build unhealthy or
ambiguous, the agent SHALL attempt to redeploy the preserved binary/config
pair and verify its health; that rollback SHALL use the same in-lock expected
generation validation. Rollback SHALL supply the original pre-transition
generation and, distinguishing autodeploy's own slot mutation, the exact
own-candidate generation; it SHALL NOT re-baseline on an active generation read
after rollback has begun, and any other intervening transition SHALL block
mutation. A retry after an uncertain recovery SHALL retain the original
known-good rollback pair rather than recapturing it from an unverified active
slot. A retry whose prior failure recovery is `not_needed` or `recovered`
SHALL recapture the current active binary/config pair so an intervening
operator transition is preserved. Extraction directories SHALL be removed after staging,
and SHA-scoped verified release directories SHALL be bounded instead of
accumulating without limit.

#### Scenario: A newer merge is built while an older candidate waits

WHEN several commits reach `main` before the host polls
THEN each push has its own trusted build workflow, the host considers only a
manifest for current `main`, and an older candidate is not deployed over the
newer serving build.

#### Scenario: A manual transition wins while autodeploy is downloading

WHEN manual or prune deployment changes the active slot, binary, or config
after autodeploy captured its candidate inputs
THEN the automated deploy command revalidates the expected generation inside
`deploy.lock` and stops before overwriting the newer operator transition.

#### Scenario: Configuration is operationally deferred

WHEN a code-only main commit is deployed automatically
THEN the agent uses the active slot's existing TOML unchanged and does not
activate deferred provider, pricing, key, OAuth, advertising, payment or
routing configuration.

#### Scenario: Serving verification fails after a transition

WHEN the deploy command returns but `/healthz` is unhealthy or its
`x-llmux-build` does not equal the candidate
THEN the agent records the failure, restores the preserved binary/config pair
when the previous build is not healthy, reports the rollback result, and exits
nonzero for the journal/notification path.

#### Scenario: An already-current first upgrade completes a new tool

WHEN the serving build already equals current `main` but a release tool is
missing because the prior agent's compiled-in tool list predated it
THEN the replacement agent verifies and stages that current candidate, installs
the complete tool set, records success, and does not repeat the slot transition.

### Requirement: Alert thresholds over gateway stats

`llmux2-ops` SHALL build a standalone `llmux2-alert` binary that probes the
running gateway and reports threshold breaches as `ALERT` lines with a nonzero
exit, so a systemd timer plus journal or an `OnFailure` hook surfaces them.
Each pass SHALL check `/healthz` and `GET /admin/deployments`, authenticating
with a bearer token read from a configured `key_file`. Unreachable health or
admin endpoints SHALL themselves be breaches.

`alerts.toml` (default `$HOME/llmux2/alerts.toml`, overridable with `--config`)
SHALL support `listen`, `key_file`, `failure_ratio`, `min_attempts`,
`max_cooldowns` and `max_disabled`; a missing file uses defaults (only
reachability checks). An unset threshold disables its check. `max_disabled`
SHALL count unexpected disabled deployments, and deployments the provider left
unprovisioned count alongside them since a parked leg can serve no traffic
until a reload. A disabled deployment MAY be excluded as an intentional
config park only when the admin snapshot explicitly reports a nonempty
`credential`, `credential_disabled_in_config: true`,
`credential_admin_enabled: false`, and no `not_provisioned` state. Missing or
unclear lifecycle fields SHALL keep the deployment in the disabled count, and
`not_provisioned` SHALL always count.
`failure_ratio`
SHALL compare against the previous counter snapshot persisted atomically in
`alert-state.json`, counting `failed_attempts` plus `stream_errors` over new
attempts per deployment, and SHALL apply only when new attempts reach
`min_attempts` (default 10; `0` disables the floor). A counter decrease in
`routed`, `failed_attempts`, or `stream_errors` SHALL skip the ratio and
re-base the snapshot. A 200 response without a `deployments` array SHALL alert
and leave the snapshot untouched. `llmux2-alert` SHALL NOT take the deployment lock.

The authenticated admin request SHALL use plain HTTP only when its target is
loopback or an IP address currently assigned to the same host. In either case
the operating system keeps the connection host-local, so a gateway bound to an
explicit LAN address can still be monitored by its co-located alert timer. For
this locality decision, an IPv4-mapped IPv6 address SHALL be compared as its
embedded IPv4 address while the original socket address remains the connection
target. A scoped IPv6 target SHALL be host-local only when its scope resolves
to the interface that owns the target address; an unknown or mismatched scope
SHALL NOT be accepted as proof of locality. A target outside the host SHALL be
refused before connecting, the refusal SHALL NOT repeat the key, and remote
monitoring SHALL use a loopback forward rather than sending the key over
plaintext network traffic.

#### Scenario: Breach reports and exits

WHEN a configured threshold is exceeded or a probe fails
THEN `llmux2-alert` prints one `ALERT` line per breach and exits 1.

#### Scenario: First run and counter reset

WHEN there is no snapshot, or a deployment's counters decreased
THEN the run records a fresh baseline and reports no failure-ratio breach.

#### Scenario: Quiet window

WHEN new attempts are below `min_attempts`
THEN no failure-ratio breach fires regardless of the ratio.

#### Scenario: Co-located explicit LAN listener stays monitored

WHEN the gateway listens on a non-loopback address assigned to the same host
and `llmux2-alert` has a dashboard key file
THEN the authenticated deployment check reaches the gateway and thresholds are evaluated.

#### Scenario: Remote plaintext alert key refused

WHEN `llmux2-alert` is given a dashboard key and a target address not assigned to the host
THEN it refuses before connecting, and the reported alert does not repeat the key.

#### Scenario: Mapped IPv4 listener stays monitored

WHEN the gateway listens on an IPv4-mapped IPv6 spelling of an address assigned to the same host
THEN `llmux2-alert` evaluates the locality rule as the embedded IPv4 address and reaches the co-located gateway.

#### Scenario: Scoped address must match its owning interface

WHEN a scoped IPv6 alert target names a different interface than the interface that owns the target address
THEN `llmux2-alert` refuses to send the dashboard key before connecting.

### Requirement: Bounded fallback traffic visibility
The gateway SHALL expose reporting-only deployment `fallback` flags, defaulting
to false and always true for catch-all deployments. The importer SHALL mark
generated OmniRoute fallback deployments without changing no-flag output.
The authenticated dashboard SHALL expose fallback routed requests, all routed
requests and their ratio (zero for no traffic), using upstream responses ready
including first stream events, not failed attempts or completed transfers.
It SHALL retain at most 256 case-sensitive catch-all requested model IDs of at
most 256 UTF-8 bytes each, counting overflow separately. Dashboard UI SHALL show
fallback share, top retained IDs and fallback deployment labels.

#### Scenario: Known fallback and unknown traffic
- WHEN a known model uses a flagged deployment and an unknown ID uses catch-all
- THEN both count toward fallback share, but only the unknown ID enters the breakdown.

#### Scenario: Bounded tracking and errors
- WHEN retained IDs reach the cap or an ID exceeds the length bound
- THEN new IDs count in the other bucket while retained IDs continue accumulating.
- WHEN an upstream attempt fails before a response is ready
- THEN it does not increment served counts or the catch-all breakdown.
### Requirement: Durable per-request routing records
When `server.request_log` names a path, the gateway SHALL append one JSON
object per routed request as a JSONL line. Each record SHALL carry the
timestamp, request ID, requested model, last-attempted deployment ID and
provider, attempt count, total latency, the outcome (`routed` or `error`),
the failure kind on errors, and the remaining RPM/concurrency headroom of
the last-attempted deployment. A failed request that reached an upstream
SHALL also carry `last_upstream_error_kind` with the last upstream failure
kind, even when the terminal routing failure is an aggregate kind such as
`all_candidates_exhausted`. Once a model enters candidate selection, each
record SHALL also carry `candidate_selection` with the configured candidate
count, the count considered before selection stopped, the attempt budget,
whether the request was free-only, the retry delay in milliseconds when one
is known, and per-request counts of candidate skip reasons. A refusal before
routing SHALL also carry `candidate_selection` when the config knows the
requested name, with zero considered, the request's attempt budget and
free-only flag, and each configured candidate counted once under the reason
it could not serve (`free_only_billed`, `free_only_balance_consuming`,
`fallback_leg`, `disabled`, `expired`, `free_account_unqualified`, or
`not_offered` for a leg the config holds but does not offer), so a
structural refusal is not read as an unknown name; a name the
config does not know SHALL carry no `candidate_selection`. Skip reason keys
SHALL distinguish pre-send policy skips (`free_only_billed`,
`free_only_balance_consuming`, and
`terminal_quota_billed`), eligibility skips (`disabled`, `not_provisioned`,
`unsupported_format`, `expired`, `context_length`, `unsupported_conversion`,
`output_token_limit`, and `upstream_unavailable`), cooldowns (`cooldown`),
and the exact admission
limit when one is known (`rpm_limited`, `rph_limited`, `rpd_limited`, `tpm_limited`,
`tpd_limited`, `fixed_request_quota`, `fixed_token_quota`,
`observed_quota`, `concurrency_limited`, or `limit_probe`). Each record SHALL also carry a `legs` list
with one entry per upstream send, in send order — including each body
repaired and resent to the same deployment — naming that leg's
deployment ID and provider and its outcome — `routed` when the leg served
the response, otherwise the failure kind — so failover legs that the
last-attempted fields hide stay visible. Each send SHALL also name the exact
provider-native `upstream_model` it used, and the record SHALL carry the final
attempt's `upstream_model` beside the client-requested canonical `model`; the
two differ only through explicit routing configuration such as an approved
same-line upgrade. When the leg received an upstream
HTTP response, the leg SHALL carry the exact numeric `status`. A leg whose
broad outcome is `bad_request` because the upstream reported that the model
is absent SHALL also carry `error_detail: "model_not_found"`; the broad
outcome remains unchanged for backward compatibility. Local provider
invocations and sends that never receive a response SHALL omit `status`. An
attempt whose request could not be built SHALL leave no leg and the record
SHALL carry `build_error` naming the build failure kind — `invalid_auth`,
`invalid_uri`, `invalid_request`, `unsupported_conversion`,
`unsupported_format`, `invalid_body`, or `provider_contract_violation` — so a
credential or conversion failure is not indistinguishable from a gateway bug
under the `internal` failure kind the response surface keeps. Each record
SHALL also carry a fingerprint of
the gateway client key used (a `key_<16 hex>` hash keyed by the configured
key set, never the key itself), the server-assigned `traffic_class` for that
authenticated key (`ci_buyer_shaped`, `synthetic_probe`, `internal`, or
`unknown`; unclassified authenticated keys are `unknown`), the count of image inputs in the inbound
request, and — when the upstream supplies one — the provider-side request ID
(such as an Anthropic `msg_`/`req_` ID) so a provider flag can be matched by
ID rather than timestamp alone. When the selected upstream response supplies
token accounting, the record SHALL carry a `usage` object with the counters
that are actually present: `input_tokens`, `output_tokens`,
`cached_input_tokens`, and `cache_creation_input_tokens`. OpenAI-compatible
`prompt_tokens`/`completion_tokens` and `prompt_tokens_details.cached_tokens`
SHALL normalize onto those names, as SHALL Anthropic `input_tokens`,
`output_tokens`, `cache_read_input_tokens`, and
`cache_creation_input_tokens`. `input_tokens` SHALL mean total input,
cache reads and cache writes included (the OpenAI `prompt_tokens` meaning), so
an Anthropic usage object's `input_tokens` SHALL have its cache counters added
and the same upstream usage logs the same counters whichever client format
the response was converted to. Missing counters SHALL be omitted rather than
invented as zero. Known gap: the counters are read from the response as the
client receives it. Where a provider wire-format conversion withholds usage
(a Chat Completions stream without `stream_options.include_usage`), drops cache
details (OpenAI-compatible usage served as Messages or Responses), or fills in
compatibility zeros (Messages envelopes), the record shows that converted
usage. Closing the gap needs provider-reported usage carried as adapter
metadata before conversion. For a streaming response, usage is only knowable after the
upstream stream is consumed, so the gateway SHALL defer that request record
until end-of-stream, the first upstream stream error, or cancellation, while
leaving the response bytes unchanged. Optional fields SHALL be omitted rather than
written as null, and the file SHALL be
created on startup, failing startup when it cannot be opened. Records SHALL
contain no credentials, request bodies, prompts, or response bodies. When
`server.request_log` is unset, no file is written.

#### Scenario: Failed request still recorded
- WHEN a request exhausts every candidate
- THEN the record names the last-attempted deployment, the attempt count and `all_candidates_exhausted`.

#### Scenario: Failover legs recorded
- WHEN a request fails over from one deployment to another
- THEN `legs` lists both sends in order — the failed leg's deployment, provider, upstream model and failure kind, then the serving leg's with `routed`.

#### Scenario: Build failure attributed without a leg
- WHEN a send fails because the adapter cannot build the upstream request (for example an `invalid_auth` credential failure)
- THEN the record keeps `error_kind: "internal"`, carries `build_error` with the build failure kind (such as `"invalid_auth"`), and lists no leg.

#### Scenario: Provider flag traced by upstream ID
- WHEN an upstream response carries `anthropic-request-id`, `x-request-id` or `request-id`, or a provider-owned body carries `id` or `request_id` (including in an error body)
- THEN the record includes it as `upstream_request_id`, on success and on failure, preferring the header id when both differ.

#### Scenario: Completion usage recorded without response content
- WHEN a successful non-streaming response carries OpenAI-compatible usage with cached-token details
- THEN the record includes normalized numeric token counters and no prompt or response content.

#### Scenario: Anthropic input counted the same for every client format
- WHEN one Anthropic upstream usage reaches the record as a native Messages usage object and as its Chat Completions conversion
- THEN both records carry the same `input_tokens` (input plus cache reads and writes), `cached_input_tokens`, and `cache_creation_input_tokens`.

#### Scenario: Stream usage recorded after consumption
- WHEN a successful stream emits usage in a final usage event and the client consumes or drops the stream
- THEN the record is written when the stream ends, errors, or is dropped, merging partial Anthropic usage events and omitting counters the upstream never supplied.

#### Scenario: No attempts made
- WHEN every candidate is cooling or limited before any attempt
- THEN the record omits `deployment`, `provider` and `quota_remaining`.

#### Scenario: Caller class is authenticated identity
- WHEN a key policy assigns `synthetic_probe` to one client key and another key sends a probe-like header
- THEN the first key's record is `synthetic_probe`, while the second key keeps its configured class or `unknown`; headers never change either class.

### Requirement: Korean dashboard

The gateway SHALL offer an at-a-glance dashboard in Korean, light theme by
default with a dark-mode switch.

#### Scenario: Theme toggle

WHEN the user toggles dark mode
THEN the dashboard switches theme and remembers the choice.

### Requirement: Enforced quality gates

TDD, reliability, and code-quality standards SHALL be enforced by CI gates and
tooling, not only by written rules.

#### Scenario: PR without tests fails policy

WHEN a PR changes `crates/*/src` without a test change or exemption
THEN the `pr-policy` check fails.

### Requirement: Autonomous merge gate

Devin bots SHALL merge only after the merge gate verifies an open, non-draft,
conflict-free PR targeting the default branch, successful required head checks,
no failed head checks or unresolved review threads, a genuine head-specific
review-gate pass, no blocking latest reviews, and a passing head-specific
independent session attestation.
Verification comments SHALL come from a policy-allowlisted account.
Review evidence SHALL come from at least one configured `review_gates` entry:
a head-specific review from the gate's creator containing a configured
real-review body marker, a successful latest head commit status for the
gate's context created by that creator, or a successful latest head check-run
for the gate's context run by that creator's app. A success whose status
description or check-run output contains a configured skip marker SHALL NOT
count — the reviewer ran nothing. All gates absent or all-skipped SHALL fail.
A latest pending, failed, or errored status SHALL block even if a marked
review exists. Author thread replies SHALL NOT satisfy that evidence.
Statuses from other creators SHALL be ignored before selecting a gate's
latest status. The configured commit status context SHALL be matched
case-insensitively, as SHALL the check-run name.
Empty-body COMMENTED reviews SHALL NOT supersede a reviewer's blocking review.
Only the latest run of each head check name SHALL determine its outcome.
Every latest head check SHALL be completed before merging.
Required checks SHALL come from the checked-in ruleset and review gates from
the merge policy. Fetch failures SHALL block merging.

#### Scenario: Rust merge preflight

WHEN a bot evaluates whether PR N can merge
THEN it SHALL run `cargo xtask merge-gate N` from a trusted, up-to-date main
checkout, using authenticated `gh api` with REST and review-thread pagination.
AND it SHALL exit 0 only on pass, report the evaluated SHA, reject a head change
during fetching, and perform no mutations. Bootstrap gate changes SHALL require
independent review before using the changed gate.

#### Scenario: New commit invalidates verification

WHEN a PR head changes after review or independent verification
THEN the gate rejects stale evidence and merging requires fresh evidence.

#### Scenario: Repository policy tools

WHEN CI checks PR policy or the coverage ratchet
THEN it SHALL run `cargo xtask pr-policy` or
`cargo xtask coverage-ratchet <coverage.json>` respectively, preserving the
existing environment inputs and success/failure exit codes.
AND the non-default `xtask` workspace member SHALL expose one binary with a
module per tool, independent of gateway crates.

### Requirement: Management over one shared core

Operators SHALL be able to inspect and control the running gateway through an
authenticated HTTP admin API, a CLI, and an MCP server. The CLI and MCP server
SHALL be thin clients of the same admin API and contain no routing or config
logic of their own. Admin endpoints SHALL exist only when
`server.dashboard_key` is configured and SHALL authenticate with that key as a
Bearer token using the same constant-time check as the dashboard. Secret
material SHALL never appear in any management response.

#### Scenario: Same answer everywhere

WHEN an operator asks for deployment state via the API, the CLI, or an MCP
tool call
THEN all three report the same data because the latter two call the same API.

#### Scenario: No key, no admin surface

WHEN `server.dashboard_key` is not configured
THEN `/admin` routes do not exist.

### Requirement: Runtime management operations

The admin API SHALL expose gateway status (uptime, version, counters),
deployment state (provider, priority, limits, disabled, cooldown and its
scope, in-flight, counters, whether the provider left it unprovisioned, the
credential id, whether that credential is disabled in config, and whether the
admin API re-enabled it since load), credential state (id, kind, provider —
never secrets), and the canonical model map. It SHALL allow enabling or
disabling a credential's routing state, which affects every deployment drawing
on it.

#### Scenario: Disable a provider's key

WHEN an operator disables a credential
THEN new requests skip every deployment that uses it until it is re-enabled.

### Requirement: Validated hot config reload

The admin API SHALL offer `POST /admin/reload` that re-reads the config file,
validates and rebuilds the executor, and swaps it in atomically. A failed
reload SHALL leave the running config untouched and report the error. The
request path SHALL stay overhead-free: one atomic read per request, no locks.
The `llmux2-reload` command uses plain loopback HTTP only: when its target
address is not loopback, it SHALL refuse before connecting rather than send
the dashboard key across a network, and the refusal SHALL NOT include the key
value. For this locality decision, an IPv4-mapped IPv6 address SHALL compare
as its embedded IPv4 address while the original socket address remains the
connection target. A remote reload SHALL go through a loopback forward
instead.

#### Scenario: Bad config rejected safely

WHEN the new config fails validation
THEN the reload reports the error and the old config keeps serving.

#### Scenario: Remote plaintext key refused

WHEN `llmux2-reload` is given a non-loopback target and a key file
THEN it refuses before connecting, and its error does not repeat the key.

#### Scenario: IPv4-mapped loopback remains loopback

WHEN `llmux2-reload` is given an IPv4-mapped IPv6 loopback target and a key file
THEN the locality decision treats it as loopback and the command connects to the original socket address.

#### Scenario: IPv4-mapped remote plaintext key refused

WHEN `llmux2-reload` is given an IPv4-mapped IPv6 non-loopback target and a key file
THEN it refuses before connecting, and its error does not repeat the key.

### Requirement: The runtime leg state file is re-read while running

The server SHALL re-read the runtime leg state file (`server.leg_state_path`)
on a timer and SHALL NOT rebuild the executor on that re-read.
`server.leg_state_poll_interval_secs` SHALL default to 60 seconds so the
shipped discovery loop does not depend on a hand-edited config key; setting it
to 0 SHALL disable polling, while a positive value SHALL choose that cadence.
A `[[leg]]` row that is `parked`, a row
dropped or turned `active`, SHALL change routing within one poll. The poll
SHALL apply only what the file may set without a rebuild: a park, its
recovery, and a free leg's row `free_until` as an input to the expiry gate.
A `[[ledger]]` row SHALL be read at start and on `POST /admin/reload`
only. A malformed or unreadable file SHALL change nothing on a poll and SHALL
be reported on stderr; a missing file SHALL be an empty state. With polling
disabled the server SHALL read the file at start and on reload only, and a
park the gateway writes SHALL still close the leg when it is written: the
writer applies the merged end to the running auth park instead of leaving
the last re-check window there. A clear SHALL keep the admin re-enable in
force from the instant it is decided, not from the instant its removal
commits: a refusal decided before the clear SHALL NOT write its row or
publish its park, even while that removal waits in the writer.
The poll SHALL apply the state the file holds, not a snapshot the file has
since replaced. A write commits under the file's writer lock, so an apply
SHALL re-read the file under that lock and apply only the state confirmed
there. The wait for that lock SHALL be bounded; a poll SHALL NOT wait for a
writer without bound. When the lock cannot be acquired within the bound,
lock acquisition fails, or the locked re-read is malformed or unreadable,
the apply SHALL change nothing, SHALL NOT apply the earlier snapshot, and
SHALL report the lock or re-read failure on stderr. Writes in flight in
this process count as pending so an uncommitted removal of an auth row does
not read as a recovery. A poll that read before a commit therefore SHALL
NOT reinstall a park the commit cleared, and SHALL NOT erase a park the
commit wrote. A `[[auth]]` row SHALL set that leg's auth park and its
removal SHALL release it, so a row with no `parked_until` keeps the leg
closed across polls until the row is removed; a credentialless row keeps
the leg closed whatever credential it now runs; an admin re-enable SHALL
clear that credential's auth park in memory before its file write runs.

#### Scenario: A park with no end holds with polling disabled

WHEN polling is disabled and a credential is refused in the windows that
reach the limit, so its `[[auth]]` row has no `parked_until`
THEN the leg stays closed after the last re-check window would have ended,
and only the row's removal (an admin re-enable) reopens it.

#### Scenario: A park applies without a reload

WHEN the state file gains a `parked` row for a leg and one poll interval passes
THEN requests no longer route to that leg, and no `/admin/reload` was called.

#### Scenario: A dropped row is a recovery

WHEN a leg is parked by the state file and the row is removed from the file
THEN the next poll releases that leg from the file's park, and a park the
budget guard or a spent balance installed on the same leg stays.

#### Scenario: A reloaded free end changes expiry

WHEN a free leg's state row keeps the same park state but its `free_until`
is extended or moved into the past
THEN the next poll uses the new instant in the expiry gate without a rebuild.

#### Scenario: A half-written file changes nothing

WHEN a poll reads a state file that is not valid TOML or not a valid leg state file
THEN routing is unchanged and the error is written to stderr.

#### Scenario: A poll that read before a commit does not undo it

WHEN a poll reads an empty state file and a refusal commits an `[[auth]]` row
before the poll applies its read
THEN the poll does not release that leg, and the leg stays closed until the
row is removed.

#### Scenario: A poll that read before a clear does not reinstall the park

WHEN a poll reads an `[[auth]]` row and the operator re-enables the
credential, whose clear commits, before the poll applies its read
THEN the leg stays open, and the poll does not put the park back.

### Requirement: Discovered-leg names are remembered beside the leg state file

The gateway SHALL remember the model name each discovered free leg's answers
report in a file beside the leg state file: `leg-state.toml` SHALL become
`leg-state.observed-models.toml`. The file SHALL be kept apart from the leg
state file, because a `[[leg]]` row with `state = "active"` means "no park" to
every reader. Writers SHALL use the leg state writers' lock convention
(`<path>.lock`, bounded wait) and an atomic replace. A missing file SHALL
remember nothing. A file that does not parse SHALL remember nothing, SHALL be
reported on stderr, and SHALL never be replaced. An operator reviewing a
`canonical_drift` park of a discovered leg releases it by removing that leg's
row from the leg state file and that leg's entry from the observed-model file,
so the next successful answer pins the name now served.

#### Scenario: A restart keeps the remembered name

WHEN the gateway starts with an observed-model file that names a leg's model
THEN the leg's first answer after the restart is judged against that name
instead of being pinned again.

#### Scenario: A discovered leg's name is not written into the leg state file

WHEN a discovered leg's first successful answer pins its name
THEN the leg state file gains no `[[leg]]` row for that leg.

#### Scenario: A poll that cannot confirm the file applies nothing

WHEN an outside writer holds the state file lock beyond the apply's bounded wait
THEN the poll does not apply the snapshot it read before the wait, and routing is unchanged.

### Requirement: Fast feedback loops

CI/CD and tests SHALL stay fast: only needed steps, no unnecessary work, since
a long loop slows management, improvement, and implementation.

#### Scenario: New CI step justified

WHEN a workflow step is proposed
THEN it is kept only if it gates a real failure mode; anything else is
dropped.

#### Scenario: Policy cache and test ownership

WHEN PR policy and coverage build xtask
THEN PR policy SHALL use a separate small dependency cache rather than restoring
the coverage job's workspace artifacts, and coverage SHALL keep its default Rust
cache. xtask tests SHALL run in the coverage job rather than again in check.

### Requirement: Rust benchmark tools

The non-default `llmux-bench` workspace member SHALL provide `mock-upstream`,
`copy-census`, `compare-gateways`, and `live-reliability` subcommands.
`cargo xtask bench` SHALL delegate to the release benchmark binary without
depending on benchmark or gateway crates. Benchmark tests SHALL use local fake
upstreams, not providers.

#### Scenario: Copy allocation census

WHEN running `copy-census`
THEN the harness SHALL use in-process loopback servers and a process-wide
benchmark allocator, reject any option, and report gross allocator requests and
bytes for paired direct and via-gateway batches plus isolated admission-parse
and provider-build cases. Allocator bytes SHALL NOT be reported as memcpy
counts.

#### Scenario: Optional PSS measurement

WHEN `mock-upstream` runs where `/proc/self/smaps_rollup` is unavailable
THEN it SHALL still run the latency measurements and report the incremental
PSS row as `n/a` instead of failing; on Linux it SHALL measure PSS.

#### Scenario: Comparable fixed-rate measurements

WHEN measuring 1,000 RPS gateway overhead
THEN the harness SHALL discard one direct/gateway warm-up pair, alternate timed
route order, and compare the median paired p99 delta to the strict 1 ms target.

#### Scenario: Safe comparison and reliability reports

WHEN comparing two gateways or injecting reliability faults
THEN the Rust tools SHALL preserve request caps, secret-reference inputs,
redaction, offline mode, and JSON/HTML/Markdown report contracts.

### Requirement: Synthetic route probes

The `llmux2-ops` package SHALL provide a standalone `llmux2-probe` binary that
verifies the running gateway as a client sees it: `GET /healthz` and
`GET /v1/models` on every run, then a `POST /v1/chat/completions`
for `--per-run` canonical models (default 1) chosen by a rotation cursor in
`--state-file`, so each timer interval costs one synthetic provider request
per run rather than one per model. `--models` SHALL pin an explicit set and
`--all-formats` SHALL add one `/v1/responses` and one `/v1/messages` probe.
All three inference formats SHALL use an output token limit of 16 so providers
that reject smaller limits can be probed without request-shape failures.
The probe SHALL authenticate with the gateway client key from `--key-file`,
bound each request by `--timeout`, bound response bodies, print a JSON report
naming each check's status and latency, never print the key, and exit 0 only
when every probe passes (1 on failure, 2 on usage errors). A
`llmux2-probe.service`/`llmux2-probe.timer` pair under `deploy/systemd` SHALL
run it periodically as a oneshot user unit. Claude-family model ids are scarce by policy: rotation, sweeps, pinned model lists, and extra-format probes SHALL NOT send them inference unless `--probe-scarce` is explicitly present. Without that flag a Claude-family candidate present in the authenticated catalog SHALL be reported as `skipped = "scarce_claude"` with `evidence = "catalog_only"`, using the authenticated catalog/admission view rather than consuming upstream inference. A pinned Claude-family candidate absent from that catalog SHALL fail with `evidence = "catalog_absent"` rather than reporting healthy catalog-only evidence. `--probe-scarce` is the deliberate one-off adoption/verification escape hatch, not a scheduled mode.

#### Scenario: Pinned scarce model absent from the catalog

WHEN `--models` names a Claude-family model absent from the authenticated catalog and `--probe-scarce` is absent
THEN the probe sends no inference for that model and fails its check with `evidence = "catalog_absent"` rather than reporting healthy catalog-only evidence.

#### Scenario: Rotating coverage bounds provider cost

WHEN the timer fires repeatedly
THEN each run probes `--per-run` models in sorted rotation, persisting the
cursor atomically so every canonical model is covered over successive runs.

#### Scenario: Provider minimum token limit is respected

WHEN a route rejects output token limits below 16
THEN chat, responses, and messages probes send a limit of 16 rather than
failing because the probe requested too few tokens.

#### Scenario: Failure is observable

WHEN healthz, the models route, or a probed model returns a non-2xx answer
THEN the run exits 1 and the JSON report names the failing check with its
status, so the failed unit is visible in the journal.

Each unit's state file SHALL also accumulate a consecutive-failure streak
per lane (canonical `root`); a success or recent buyer success clears it, and
a key-restricted model leaves no evidence either way. Every probe also
publishes the lane's latest observation (time and resulting 404 count) to the
shared budget ledger (below), and a unit SHALL adopt an observation newer than
the last one it folded in, so evidence another unit gathered — a recovery or
a 404 — reaches a unit whose budget skipped the lane. A streak kept under a
name the current catalog routes to a different root SHALL be dropped, not
moved to that root, because it described a route that no longer exists. A lane whose streak
reaches `--dead-after` (default 2) of status 404 — a deterministic upstream
refusal — and that buyers have not just used SHALL be listed by its canonical
name under `dead` in the report, and `--dead-file PATH` SHALL write those names as a JSON array for
`llmux-import --exclude-models`. Transient statuses such as 429 cooldowns or
502 upstream errors SHALL never count toward dead.

#### Scenario: A persistently dead route is dropped at the source

WHEN a model's last `--dead-after` probes all returned 404
THEN it appears in the report's `dead` list and in `--dead-file`, so the next
import drops it rather than advertising it in `/v1/models`.

Synthetic inference SHALL be the last resort for liveness evidence, because
each probe spends the same scarce free quota buyers use. Before each chat
probe the run SHALL consult, in order: (1) passive buyer evidence — a
`routed` record for that model in the gateway request log (`--request-log`,
default `$HOME/llmux2/logs/requests.jsonl`, tail only) within
`--recent-success-minutes` (default 60; 0 disables), excluding records that
fall inside the probe's own recorded request windows; (2) a park the gateway
announced — a 429 with `Retry-After` recorded as `parked_until_ms` in the
state file; (3) a per-lane budget of `--daily-cap` probes (default 4; 0
disables) in any rolling 24 hours, spaced 24h/cap apart with five minutes of
timer slack. A lane is the catalog's canonical `root` (the advertised id when
`root` is absent), so aliases of one route share its budget and buyer
evidence. Budgets SHALL live in one ledger (`--budget-file`, default
`probe-budget.json` beside `--state-file`) held under an exclusive lock for
the run, so the hourly probe and the sweep share one allowance and neither
counts the other's requests as buyer evidence. A skipped lane SHALL be reported `ok` with `skipped` set to
`recent_success`, `parked`, or `daily_cap` and the evidence that decided it
(`last_success_ms`, `parked_until_ms`, or `probes_24h`/`next_allowed_ms`),
and SHALL send no request. Recent buyer success SHALL also clear the lane's
404 streak. The defaults apply without unit changes, so a deployed binary
honours the budget under the existing timer.

#### Scenario: A lane buyers just used is not probed

WHEN the request log holds a routed buyer request for a pinned model from
ten minutes ago
THEN the run sends no chat probe for it and reports
`skipped = "recent_success"` with that request's timestamp.

#### Scenario: The hourly timer spends at most the daily cap

WHEN the hourly unit probes an idle lane under the default cap of 4
THEN the next run within six hours reports `skipped = "daily_cap"` instead of
probing, and the lane is probed at most four times in any 24 hours.

#### Scenario: The sweep cannot spend what the hourly probe already spent

WHEN the hourly probe spent a lane's slot and the sweep runs with its own
state file in the same directory
THEN the sweep reports `skipped = "daily_cap"` for that lane and does not
treat the hourly probe's logged request as buyer evidence.

#### Scenario: A dead alias marks its canonical route dead

WHEN an alias that sorts before its canonical id returns 404 on two sweeps
and the canonical id is skipped by the shared budget each time
THEN the dead list names the canonical id, so the importer drops the route
and its aliases.

#### Scenario: A parked lane waits for its reset

WHEN a probe receives 429 with `Retry-After: 3600`
THEN later runs report `skipped = "parked"` with the reset time and send no
request until that time has passed.

A dedicated low-rate sweep SHALL cover the whole catalog: `--sweep` SHALL
probe every listed model once in a single run without moving the rotation
cursor, and SHALL be rejected in combination with `--models`. The sweep
SHALL never call a deployment that can bill or consume a shared quota: the
importer SHALL mark each emitted deployment `billing = "free"`,
`"included"`, or `"billed"` — free is no-cost for everyone, included is
flat-rate capacity already paid for (a plan, a subscription, or a benefit
allowance: one more request adds no cost, and the plan's own limits and
expiry still apply), billed is metered spend; a free-only request may use
free and included legs, never a billed one, and never a leg whose meter
draws a prepaid balance (`balance_consuming`) even when its label says
`free`, and `/v1/models` SHALL list a
model to a free-only key only when it has at least one open free or included
leg (verified-free legs are free; custom provider legs bill unless
`--free-providers` lists the provider id or host with recorded evidence — an
entry may also name one upstream `model` id, marking only that leg free on a
mixed node; a builtin commercial provider's legs are free only when a
`kind = "connection"` entry names that key's export connection id (a free
plan is account state, so provider ids and hosts never vouch for it), and
Workers AI legs only when a `kind = "workers-account"` entry names the
Cloudflare account id in the leg's endpoint, since only that account's
Workers Free plan rules out paid overage; entries without `kind` name
provider-node ids or hosts, each kind matches only its own identity type, and
an unknown kind aborts the import — and commercial,
quota-capped, and OmniRoute fallback legs are otherwise billed —
OmniRoute forwards to billed upstreams), `llmux-config` SHALL accept the
marker defaulting to billed, and `/v1/models` SHALL report each model as
`free` only when every non-fallback leg is free or included. Each `/v1/models` entry
SHALL also carry `root`, the canonical model name its id (canonical or alias)
routes to. Within each emitted model
the importer SHALL order `billing = "free"` and `"included"` legs ahead of
billed legs, preserving each group's relative order; reviewed placement passes (Morph
logprobs order, XPLabs free-route placement, Devin paid-last, and reviewed
secondaries) still decide the positions of the legs they manage. Sweep requests carry
`x-llmux-free-only`; under it the gateway SHALL never route to a billed
leg. Only an upstream's own model-not-found SHALL count as dead evidence:
a free-only request with no usable free leg (all billed, cooling, or
rate limited) SHALL answer with exhaustion, so live models are never
pruned by the skip alone. A 404 whose body is the gateway's own
`invalid_request_error` / `model_not_found` / "Unknown model" answer
SHALL NOT count: that answer says the name is no longer declared, not that
the provider dropped it. Two qualifying 404s SHALL confirm death only when
they are `--dead-min-gap-hours` apart (default 0, the shipped sweep passes
6) and no routed buyer request reached that lane inside the same window; a
routed buyer request between them SHALL restart the window at that request,
because it describes the route before the later 404s rather than after them,
and SHALL NOT veto the pair that follows. The window SHALL travel with the
streak: the shared budget ledger SHALL publish the first and last 404 of a
lane's streak beside its count, a unit that skipped the lane for spacing
SHALL fold both in and apply the same gap and buyer rules to it, and a
folded streak with no recorded window SHALL never confirm death from its
count alone. A confirmation SHALL be released only when a provider answered
that lane after it and no newer streak on the lane still meets these rules;
the gateway's own 404, a 429, a 5xx and an exhaustion answer SHALL NOT
release it. The
sweep's target set SHALL come from declaration, not availability: the
catalog entries marked `billing = "free"` plus the free ids remembered in
`--targets-file`, rewritten so a lane the catalog marks billed leaves and a
lane the catalog omits stays — a parked or quarantined free lane SHALL
still be probed. `--sweep-max` (default 25, 0 disables) SHALL cap the
inference calls one sweep run makes, probing the lanes that have waited
longest for a sweep turn first — a lane no run has probed counts as the
oldest, then the oldest buyer traffic, then name order — and reporting the
rest as `skipped = "over_cap"`. `--sweep` SHALL
skip any listed model not marked `free` — a missing
or unrecognized marker counts as billed — and record it as `skipped`. A lane
skipped that way SHALL NOT be confirmed dead from a streak another unit
published: the sweep made no call there and holds no probe of its own to keep
that claim in date, so a paid model SHALL never enter the prune list on foreign
evidence, while a free lane it skipped for budget or spacing still confirms.
The shipped
`llmux2-sweep.timer` SHALL run it on its own state file on a calendar
schedule with randomized delay (enabling it SHALL never fire a sweep
immediately), feeding
`--dead-file`; `llmux2-prune.timer` SHALL re-run the import with
`--exclude-models` on a schedule and deploy the regenerated config so dead
routes are dropped without manual pruning. The scheduled import SHALL carry
the site's supplemental importer options, the deployed slot's listen
address, and the site's overlay (`--overlay`, merging `[server]`/`[routing]`
settings and site-added credentials/models; a `[[credentials]]` overlay row
whose `id` matches an emitted credential SHALL merge its fields into that
row — this is how a site marks an emitted credential `disabled`), and SHALL
never delete secrets
the deployed config still references. Prune SHALL accept a retained export
snapshot without refreshing it from OmniRoute. The import CLI SHALL use
`LLMUX_IMPORT_SNAPSHOT` as its input path when `--input` is omitted. When the
site's supplemental importer options name the input with `--input`, prune SHALL
record that file as the snapshot the hold step consumed instead of the
environment default. Prune
SHALL reserve `export.json` for the legacy transient export and reject a
snapshot resolving to that file without deleting it. Prune SHALL clean up
the transient export on every exit — success, failure, or abort — when
selected as a fallback. Cleanup SHALL unlink a multiply linked transient
file without overwriting its contents. Prune SHALL deploy the installed
release binary only after a successful import.

#### Scenario: OmniRoute is stopped

WHEN the sweep output and a saved export snapshot are available but OmniRoute
is stopped
THEN prune regenerates and deploys without contacting the container or syncing
its API key models, and leaves the snapshot intact for the next run.

#### Scenario: A full sweep finds the long tail

WHEN `--sweep` runs against a catalog of N models
THEN every listed non-scarce model marked `free` is probed exactly once, billed
models are skipped without an upstream call, scarce Claude-family models are catalog-only unless `--probe-scarce` is present, and the rotation cursor is
unchanged, so recurring probes keep their place.

### Requirement: Trusted-config regeneration guard

The scheduled import SHALL pass the recorded active slot's config as
`--trusted-config`. A catalog combo can remain present in the export while
all of its imported legs collapse (for example because their only connection
is parked or billed-only); without a guard the model shell then disappears
before overlay-supplied free legs can attach. When the export plus overlay
lose a model whose trusted config carries an eligible non-fallback
`billing = "free"` deployment for the same model version, the importer SHALL
reconstruct the trusted model shell and aliases first, then attach the
trusted free deployments plus the credential rows and shared-quota rows
needed by those deployments before validation. Eligibility is config-structural: the trusted
deployment is unexpired and its credential is not config-disabled. The
importer SHALL NOT mix model versions, resurrect Antigravity or direct
Anthropic-provider routes, reactivate user-approved interruptions or names in
`--exclude-models`, or copy credential values (secret references only). The
direct-Anthropic host check SHALL parse the URL host and compare the exact
canonical host case-insensitively, with a trailing root dot treated as the
same host; lookalike suffix hosts SHALL NOT be blocked merely for containing
the Anthropic host as a substring. An
agent credential whose environment contains literal values SHALL fail closed
rather than copy those values; disabled completion SHALL copy only fields
structurally required for the credential kind, not optional policy,
allowlist, quota, or agent-environment fields. A regenerated credential
naming the same id SHALL retain the trusted authentication identity unless it
is explicitly disabled. For an ACP agent that identity includes the command,
args, environment, working directory, home directory, and authentication
method: `home` selects the CLI config/credential directory, `env` can carry
credential references, and `args`, `cwd`, and `auth_method` affect what
authenticates and how. Identity comparison SHALL use runtime defaults:
omitted empty `args`/`env` equal explicit empty collections, and omitted `cwd`
uses the row's `home`. A disable-only overlay row MAY be completed from the
trusted credential without clearing that stop. Trusted model key restrictions
SHALL be stated on a regenerated model that states none, and SHALL be compared
with the served model on the patched candidate whenever the regenerated config
contains the model, even when every trusted free route is explicitly stopped;
empty restrictions or a set that is not a subset of the served model's SHALL
fail the run. Restored free routes SHALL be ordered ahead of billed
routes for ordinary failover while preserving their existing priority ties and relative rank. Literal deployment header values SHALL NOT be
copied because they may be credential material; operators must use
`env:`/`file:` references. When the export contains no importable models,
the empty-catalog failure SHALL be evaluated only after overlay and trusted
restoration.

Regeneration SHALL repair first and judge the patched candidate second. The
importer SHALL state a served header, key restriction or credential row that a
regenerated leg or model lacks, and SHALL clone a trusted free route the
candidate dropped; a leg the candidate already carries SHALL be left as
regeneration wrote it, because a declared site rule owns the class, credential
and address of a leg it names and rewrites them after the import, so the same
difference before the rules run may be the rule's input. `llmux-import
--verify-trusted` SHALL then read the candidate the patch stage produced and
apply the refusals to those bytes: a trusted free route whose upstream identity,
billing class, base address, credential or header value differs from the served
copy, and a model left without any eligible same-version free route, SHALL fail
the run, and the verification SHALL write nothing. The scheduled prune SHALL
run that verification between the site patch and the hold, so a declared rule
that restores the served class or identity passes and one that leaves another
supply in place does not. A
credential disabled in the patched config or a deployment expiry in the
patched config is an explicit stop and SHALL NOT be reactivated. Such a
stopped trusted deployment SHALL NOT be reinserted or header-reconciled; the
regenerated route state, including an intentionally changed or removed
header, remains authoritative. Names in the dead-route exclusion list SHALL
NOT count as same-version evidence through trusted aliases. A declared expiry
or a parked supply SHALL NOT count as a lost route. Repeated
regeneration using the previous output as the next trusted config SHALL be
byte-for-byte idempotent.

Model names and aliases share one global spelling space. A trusted model name or
alias that another model in the candidate already answers to SHALL NOT be
written: the export owns that spelling, so the importer SHALL leave the alias
out, or leave the whole model out when the clash is its name, and warn with the
model, the spelling and the owning model. Ownership SHALL be judged against the
models the identity cleanup leaves plus the models the restore gives an eligible
free route, not the candidate before that cleanup: a model whose every leg
conflicts with its own name leaves with its aliases, so a spelling it no longer
answers to SHALL NOT block a restore, and a model the restore recovers keeps the
spellings it answers to. A route SHALL count as recovery only when the merge
appends it and the identity cleanup keeps it: a route whose id the candidate row
already carries is not appended, so a conflicting leg that reused that id SHALL
NOT make its model a survivor. A model whose own name another model already
answers to SHALL NOT count as recovered, because the restore leaves it out and
its aliases leave with it.

A spelling the output transfers to another model SHALL keep the served key
restriction: when the served model states `allowed_keys` and its new owner states
none or a set that is not a subset of them, the import SHALL fail and write
nothing. The served restrictions SHALL be stated on every candidate row that
answers to a served name before any transfer is judged, so the verdict SHALL NOT
depend on the order the served models are listed. The check SHALL cover every
served alias of a model that is left out because its name is taken.

A restored model whose free route is proved same-version only by an alias
the export owns SHALL be refused rather than written, because the next scheduled
run reads that output as its trusted copy and would no longer recognize the
route; a route the model name or an alias that stays still matches SHALL be
restored and keep the free lane across that round trip. A route the candidate or
the site overlay already supplies on every run SHALL NOT depend on the alias and
SHALL NOT trigger that refusal, but only the same eligible direct free route
SHALL count as supplied: a fallback row with the same identity is not a candidate
on the next run and SHALL NOT waive the evidence.

#### Scenario: A colliding spelling stays with the export

WHEN an exported model name or alias already answers to a trusted model name or
alias
THEN the importer leaves that alias out, or the whole model out when its name
clashes, warns with the model, spelling and owner, and restores the remaining
served aliases and free routes.

#### Scenario: A discarded owner does not block the restore

WHEN the model that answered to a trusted spelling loses its only
identity-conflicting leg, so the cleanup removes it and its alias
THEN the spelling it no longer answers to does not block restoration, and the
trusted model, its aliases and its free route come back.

#### Scenario: A recovered model keeps its spelling

WHEN the candidate model that answers to a trusted spelling as an alias has only
identity-conflicting legs, and the restore gives that same model an eligible
served free route
THEN the model survives the cleanup with its export aliases, no other model is
written with a spelling it keeps, and the output loads with exactly one owner.

#### Scenario: A recovered model needs a route the merge appends

WHEN a conflicting candidate leg reuses the id of the trusted free route that
would repair the model
THEN the route is not appended, the cleanup removes the model, and the spelling
its discarded alias claimed does not block the restore of the model that owns it.

#### Scenario: Key restriction follows a transferred spelling

WHEN a trusted model name or alias moves to a model whose `allowed_keys` are
absent or wider than the served copy
THEN the import fails with the spelling and the new owner named and writes no
serving configuration; an equal or narrower set passes.

#### Scenario: The key restriction verdict does not depend on model order

WHEN two served models state the same `allowed_keys`, one served alias moves to
the other model, and neither candidate row states the restriction
THEN both orders of the served model list pass and the new owner keeps the
served restriction, while a final owner that is unrestricted or wider still
fails.

#### Scenario: Aliases of a taken model name keep their restriction

WHEN another model already answers to the served model name, so the restore
leaves the whole model out, and the export transfers one of its served aliases
to a model with no restriction or a wider one
THEN the import fails with the alias and the new owner named and writes no
serving configuration.

#### Scenario: The only same-version evidence is not left behind

WHEN the only same-version match of a restored free route is an alias the export
owns
THEN the import fails instead of writing an output whose next regeneration would
stop recognizing the route, and a route whose match is the model name or an alias
that stays survives a second regeneration with the same export.

#### Scenario: A supplied route needs no alias evidence

WHEN the site overlay already supplies the same eligible free route for the
model on every run
THEN the import does not refuse it for an alias the export owns, and a second
regeneration with the same overlay keeps the free lane.

#### Scenario: A fallback does not waive alias evidence

WHEN the overlay supplies a fallback row whose identity tuple matches the
restored direct free route but whose id differs
THEN the fallback does not count as the supplied route, and the import refuses to
write the direct route whose only alias evidence the export owns.

#### Scenario: Lost approved free route survives regeneration

WHEN the running config serves `claude-haiku-5.5` through an unexpired free
same-version deployment and a later export plus overlay omit that model
THEN regeneration restores the model, its aliases, free deployment,
credential reference, key restriction, and shared-quota dependency before
validation, with free capacity ordered ahead of billed capacity.

#### Scenario: Unsafe regeneration fails closed

WHEN regeneration would drop such a model, a regenerated deployment id
conflicts with the trusted free route's upstream identity, or a declared rule
leaves the patched candidate with a route carrying another supply
THEN the post-patch verification fails the run before the hold and the swap,
and writes no serving configuration.

#### Scenario: Intentional stop stays stopped

WHEN the trusted route is expired, its credential is disabled, the model is
in the dead-route exclusion list, or the regenerated config explicitly
disables or expires every restored path
THEN regeneration proceeds without making that model available again.

### Requirement: Deploy inventory guard supply comparison

The deploy inventory guard SHALL refuse a candidate that drops a model,
deployment or credential the active slot serves, except a model the sweep named
dead, a leg the site parked, a leg on a credential the site retired, a leg past
its effective expiry, a leg on a credential the active slot starts disabled, or
a leg the candidate still carries under another deployment id or another model
name.

A served leg the candidate no longer carries under its own id SHALL count as a
removal only when no leg anywhere in the candidate states the same supply the
candidate can serve: the same base URL, upstream model, credential, adapter,
billing class and custom header values, compared byte for byte and never
printed into a message. A copy past its effective expiry or on a credential the
candidate starts disabled SHALL NOT explain the missing leg, because routing
skips it. A leg whose supply survives under a new id or model name SHALL NOT be
a lost deployment, and SHALL count as explained for the model it left, so a
regeneration that renumbers ids or refiles a supply under another model name is
not a removal. A different billing class, header value, upstream model,
credential or adapter SHALL be a different supply, so the missing leg stays
refused and the identity the served copy stated is never hidden. The guard
SHALL NOT compare the billing class of a leg whose id the candidate keeps: a
class change there is the billing gate's to judge.

A leg that draws on a credential the active slot starts disabled SHALL NOT
count as supply the slot serves, because routing skips every leg of a disabled
credential; the guard SHALL report how many legs it left out that way, as it
does for expired legs. A disabled credential's own row SHALL still be refused
when the candidate drops it unless a retirement declaration explains it. The
count of legs that still serve a credential under a model, which a parked entry
without `upstream_model` must narrow, SHALL keep counting expired legs out and
SHALL keep counting a disabled leg in: this rule changes what the guard treats
as served supply, not what a parked entry may take.

#### Scenario: A renumbered supply is not a removal

WHEN the candidate drops a served leg's id but carries a leg with the same
base URL, upstream model, credential, adapter, billing class and headers under
another id, or under another model name, and that copy has not expired and is
not on a credential the candidate disables
THEN the guard accepts the candidate, counts that leg as explained for its model,
and reports no lost deployment.

#### Scenario: A changed supply identity is still a removal

WHEN the candidate carries a leg under another id but states a different billing
class, header value, upstream model, credential or adapter
THEN the guard refuses the candidate and names the missing leg.

#### Scenario: An unusable replacement is still a removal

WHEN the only candidate leg stating the served supply is past its effective
expiry, or draws on a credential the candidate starts disabled
THEN the guard refuses the candidate and names the missing leg.

#### Scenario: A disabled credential's legs are not serving

WHEN the active slot starts a credential disabled and the candidate leaves out
its legs
THEN the guard accepts that absence and reports the legs it left out, and still
refuses the candidate when that credential's row is gone with no declaration
naming it.

### Requirement: An upgrade pair's request name is inventory

The candidate SHALL keep a request name the active slot serves only through a
`[[model_upgrades]]` pair, not leave it out: regeneration SHALL keep that request
row in place as the zero-leg model shell the loader allows beside an explicit
pair, with its aliases, whenever the pair's supply model and the supply legs it
names survive in the candidate, and SHALL keep the pair that opens it. When the
export and the site overlay both carry no row for that name, the import SHALL
add the shell instead of leaving the name out. The shell SHALL be added after the
trusted free-route restore and after every stage that can drop a leg:
`merge_routes` refuses a row it finds without a deployments array, and a pair the
identity cleanup emptied cannot answer the shell's name either. The added row
SHALL state the settings the pair validation reads, not the loader's defaults:
the served copy's aliases and capabilities when the trusted configuration states
that row, and otherwise the streaming support and key restrictions of the supply
models the pair opens. That row SHALL carry only the alias ownership the result
allows (never an alias an operator excluded, never its own name, never a spelling
another row answers to), and SHALL carry the key restriction of the row whose
spelling the pair takes when that row restricted `allowed_keys`. That
restriction SHALL be compared by the gateway key each reference resolves to,
because the loader compares resolved values, and SHALL be the set the copied row
and the rows that held the spelling both allow. When no key is allowed by both,
the import SHALL stop instead of stating either set, because stating one grants a
key the other denied or denies a key the other allowed. The stop SHALL report the
model and the reason, and SHALL NOT print any stated reference or the key it
names, because a reference may be the key itself and the message reaches the
importer's log. When a stated `env:`/`file:` reference cannot be read on the
importing host and the two sets therefore cannot be compared, the stop SHALL say
that no shared key could be proven on this host rather than report a confirmed
mismatch, and two rows naming the same reference name the same key. A request row
that still carries legs SHALL NOT be
rewritten by this rule. When the supply model, or a leg the pair names, does not
survive, the import SHALL drop the pair and the name together and report both.

The deploy inventory guard SHALL read the active slot's `model_upgrades` and
SHALL refuse a candidate that loses a request name such a pair opens. It SHALL
accept that absence only when the candidate carries the same request and supply
pair and the pair still opens the name there, compared against the legs the
active slot actually serves: a named supply leg keeps its id, states the same
base URL, upstream model, credential, adapter, billing class and header values
as the served leg, is not past its effective expiry and is not on a credential
the candidate starts disabled. A leg the slot no longer serves, because it
expired, sits on a credential it starts disabled or on a retired credential,
SHALL NOT be compared: regeneration leaves it out, so it can neither explain nor
refuse the deploy. When the pair names several such legs, one that survives and
keeps the served supply SHALL explain the name, and when the slot serves no leg
through the pair, the pair SHALL NOT be read as that name's supply. A pair that
names no leg opens its supply model's whole list and needs one candidate leg
there whose supply is the same base URL, upstream model, credential, adapter,
billing class and header values as a leg the slot serves through that model; any
routable leg SHALL NOT be enough. A named supply leg whose only change is its
base address SHALL NOT open the name, so that loss stays refused. This rule
explains a name and SHALL NOT explain away the legs or credentials the existing
supply comparison already judges.

#### Scenario: A request name an upgrade pair opens is kept

WHEN regeneration would leave a request name the active slot serves only
through an explicit pair without a leg of its own, and the pair's supply model
and the supply legs it names survive the candidate
THEN the candidate keeps the request row as a zero-leg model shell with its
aliases and keeps the pair, and the imported result names the shell and the pair
that opens it, so the request name still routes to the pair's supply leg.

#### Scenario: The shell's key stop prints no key

WHEN the shell of a pair-opened request name would state no key in common
because the row it copies and the row that held the spelling allow disjoint sets,
or because this host cannot read the references either side states,
THEN the import stops with the model and the reason, states that a shared key
could not be proven when a reference could not be read, and prints neither a
stated reference nor the key any reference names.

#### Scenario: A pair-opened request name absent from both inputs is added

WHEN neither the export nor the site overlay carries a row for the request name
a declared pair opens, and the pair's supply model and the leg it names survive
THEN the import adds the request row as a zero-leg model shell, keeps the pair,
and warns with the name and the leg the pair opens.

#### Scenario: A served row's settings survive into the added shell

WHEN the served copy states the pair-opened request row's aliases and a
nonstreaming capability, and neither the export nor the site overlay carries the
row
THEN the import keeps the aliases and the nonstreaming capability on the added
shell, so the nonstreaming supply the pair opens still validates, and a free
route the served copy had for the name is restored into the row instead of the
import refusing the row.

#### Scenario: An added shell takes the capability its supply allows

WHEN no served copy states the pair-opened request row and the supply model the
pair opens does not stream
THEN the added shell does not stream either, and the pair validates.

#### Scenario: A restored alias yields a spelling a declared pair opens

WHEN the trusted configuration states the pair-opened request name as another
model's alias and the pair declares it as the request
THEN the import drops that alias from the owner, keeps the owner's row and its
free routes, adds the request row as the legless shell the pair opens, and keeps
the pair, because the loader refuses a pair whose request is an alias and the
site's declared pair is the name's only statement.

#### Scenario: An added shell keeps only the alias ownership the result allows

WHEN the shell copies the served row's aliases
THEN the import drops an alias the operator excluded, the row's own name, and any
spelling another row already answers to, so a synthesized row cannot reintroduce
an excluded or duplicate spelling.

#### Scenario: An added shell keeps the key restriction of the spelling it takes

WHEN a pair claims a spelling whose owner row restricts `allowed_keys`, and the
pair's supply allows a wider key set
THEN the added row states the intersection of the two sets, so a gateway key the
spelling was denied stays denied, and the pair is refused rather than served wider
when the sets do not overlap.

#### Scenario: A pair-opened request name that disappears is refused

WHEN the candidate drops the request row and the pair that opens it
THEN the deploy inventory guard refuses the candidate and names the model whose
only supply was that pair.

#### Scenario: A supply leg that changed its base address no longer opens the request name

WHEN the candidate carries the pair's named supply leg under the same id but
states a different base URL
THEN the pair no longer opens the request name and the deploy inventory guard
refuses the candidate and names it.

#### Scenario: A leg the slot stopped serving is not compared

WHEN the pair names several supply legs and one of them is past its effective
expiry in the active slot
THEN a candidate identical to the active slot is accepted, and the expiry is
reported rather than weighed against the pair.

#### Scenario: One surviving served leg still explains the name

WHEN the candidate drops the pair and one of the supply legs it named, and the
other named leg the slot served survives under the same supply
THEN the guard refuses the candidate and names the request name the pair opened
and the removed pair.

#### Scenario: A pair that names no leg needs the supply, not just a leg

WHEN the pair names no supply leg and the candidate keeps the pair while the only
leg on its supply model states another base URL
THEN the pair no longer opens the request name and the guard refuses the
candidate and names it.

#### Scenario: A shell whose pair lost its supply leg leaves with the pair

WHEN parking takes a request name's last leg and the identity cleanup then drops
the pair's supply leg
THEN the candidate drops the pair and the request row together, reports the
skipped pair, and passes validation instead of leaving a row with no leg and no
pair.

### Requirement: Site-patch alias additions share the model spelling space

The tracked regeneration rules SHALL apply the declared alias additions
(`[alias_add]` and `[alias_any]`) only after every model drop, leg filter and
alias collapse the run performs. The stage SHALL then judge each declared
spelling against the names and aliases of every model the run keeps and SHALL
visit the declared targets in model-name order, so document order never decides
the result. A declared spelling another surviving model already answers to
SHALL NOT be written: the target model keeps its other aliases, the stage
warns with the spelling, the target model and the owning model, and the run
SHALL NOT fail. A spelling freed because its owner was dropped by
`remove_models` or lost its last leg SHALL be available to the declared target.
A declared spelling the alias filter or `remove_aliases` rejects SHALL still be
collapsed away after the addition, so the filter keeps deciding which aliases
survive. The runtime's global name-and-alias uniqueness check SHALL stay in
force: the stage removes the collision instead of relaxing the check.

#### Scenario: A declared alias another model owns is skipped

WHEN a site-patch `[alias_add]` or `[alias_any]` entry names a spelling that
another model the run keeps answers to as its name or alias
THEN the target model keeps its existing aliases without that spelling, the
stage warns with the spelling, the target and the owner, and the run succeeds
with a configuration whose names and aliases are still globally unique.

#### Scenario: A spelling the run frees is available

WHEN the model that owned a declared spelling is dropped by `remove_models` or
loses its last leg
THEN the declared target receives the spelling, and the same result is
produced when the candidate lists the surviving models in the opposite order.

### Requirement: Parked legs

A leg the site keeps served but takes out of regeneration SHALL be declared as
reviewed data, not code: `deploy/parked-legs.toml` lists one `[[parked]]` entry
per supply, each naming the `model` the leg is filed under, the `credential` it
draws on, an optional `upstream_model` that narrows the entry when one
credential serves more than one leg under that model, a `reason`, and an
`evidence_date`. The `deployment` field records the run the decision came
from; `base_url` is an optional record and a list may omit it. Neither is the
match key, because the ids regeneration writes are per-run positions.
`schema_version = 1` is the only format the
importer reads; a newer schema, an empty required field, a wildcard, a repeated
entry, or two entries that would park one supply SHALL fail the read instead of
being treated as an empty list.

The release SHALL ship the file beside the tools and install it at
`~/llmux2/bin/parked-legs.toml`. The package manifest SHALL declare its sha256
beside the tool hashes, the stage step SHALL verify the extracted bytes against
that hash before installing, the install SHALL write the sha256 of the bytes it
installed, and `llmux2-prune.sh` SHALL refuse to run when the installed copy
does not match that hash. A box therefore cannot run a hand-edited list.

The scheduled import SHALL read the installed file as `--parked-legs` and
SHALL drop each named supply from the candidate, including one the site overlay
re-adds. A supply the export no longer carries under that model and credential
SHALL be reported and left parked, dropping nothing, so a typo cannot remove
supply silently. An entry that cannot name one supply — no `upstream_model`
while that credential serves more than one leg under that model, or two entries
covering one supply — SHALL fail the import rather than take unreviewed supply
with it.

The trusted-config regeneration guard SHALL NOT restore a parked route and
SHALL NOT count its absence as a lost route. The deploy inventory guard SHALL
read the installed list only when its bytes match the sha256 the install wrote
beside it, and SHALL accept the removal of a parked leg and of a model whose
every leg is parked or expired. A leg past its effective expiry (the earlier of
`expires_at` and `free_until`) is no longer supply the slot serves: it SHALL
NOT count as a sibling an entry must narrow, its absence SHALL NOT count as a
lost deployment, and the guard SHALL report how many legs it left out that
way. The guard SHALL still refuse every other removal, including any
credential that no retirement declaration names (see *Retired credentials*).
Because the candidate no longer carries the parked supply, the billing gate
has no class to compare for it and SHALL demand no acknowledgement for it.

Rollback SHALL be the deletion of that entry in the reviewed file: the next
regeneration carries the leg again at whatever class the supply then
announces, with no acknowledgement and no other change.

#### Scenario: A parked leg leaves the candidate and needs no acknowledgement

WHEN the regenerated candidate would carry a listed supply at a billing class
different from the served slot
THEN the import drops that supply, the deploy inventory guard accepts its
absence, and the billing gate writes the catalog without an acknowledgement.

#### Scenario: A parked entry that names nothing served drops nothing

WHEN an entry names a model and credential the export does not serve
THEN the import reports the entry and drops no leg.

#### Scenario: Deleting the entry carries the leg again

WHEN the entry is deleted from the reviewed file and a release installs the
file again
THEN the next regeneration carries the leg at the class the supply announces.

#### Scenario: A leg past its expiry is not a sibling the entry must narrow

WHEN one credential serves two legs under one model and one of them is past
its effective expiry
THEN the wide entry parks the leg that still serves, the expired leg's
absence is not counted as a lost deployment, and the guard reports how many
expired legs it left out.

### Requirement: Retired credentials

A credential the site is retiring as a whole SHALL be declared as reviewed data,
not code: `deploy/retire-credentials.toml` lists one `[[retire]]` entry per
credential, naming the `credential`, a `reason`, and an `evidence_date`.
`schema_version = 1` SHALL be the only format read; another schema, an unknown
field, an empty required field, a wildcard, or a repeated credential SHALL fail
the read instead of being read as an empty list.

The release SHALL ship the file beside the tools and install it at
`~/llmux2/bin/retire-credentials.toml` with the sha256 of the installed bytes
beside it, and the scheduled prune SHALL refuse to run when the installed copy
does not match that hash. An absent file SHALL mean no retirement, so a release
that clears a completed entry installs normally.

One entry SHALL explain the removal of every leg that draws on that credential,
whatever its deployment id spelling, of every model that loses its last leg
with it, and of the credential's own row. The import SHALL read the installed
file as `--retire-credentials` and the trusted-config regeneration guard SHALL
NOT restore a free route or credential row that the input no longer carries
under a retired credential, and SHALL NOT count that absence as a lost route; a
route the input still carries SHALL stay. `--verify-trusted` SHALL accept that
absence and SHALL still refuse the absence of any undeclared route.

The deploy inventory guard SHALL read the installed file only when its bytes
match the sha256 the install wrote beside it, and SHALL accept only removals a
declared credential the active slot serves today explains. A declaration naming
a credential the active slot no longer serves SHALL be inert and reported: it
SHALL NOT block a later deploy, a rollback that re-adds the credential, or a
release that clears it, and SHALL explain no removal. Every other removal,
including any credential no declaration names, SHALL still be refused, so a
typo in the declaration SHALL leave the intended removal refused.

Rollback SHALL be the deletion of the entry in the reviewed file and a release
that installs it; the next regeneration carries the supply again at whatever
class it then announces, and the remaining declaration is inert.

#### Scenario: One declaration removes the credential's whole supply

WHEN a released declaration names a credential the active slot serves and the
candidate no longer carries the legs that draw on it, the models that lost their
last leg with them, or the credential's own row
THEN the deploy inventory guard accepts exactly those removals and refuses any
supply the declaration does not name.

#### Scenario: A completed retirement carries the next deploy

WHEN the retirement is done and the active slot no longer serves the declared
credential, with a later deploy whose candidate removes nothing
THEN the guard reports the completed entry as inert and the deploy proceeds.

#### Scenario: A rollback that re-adds the credential is accepted

WHEN a reviewed candidate carries the retired credential again, either through
a slot that still served it or through a release that installs the reviewed
file without its entry
THEN the guard accepts the candidate, because additions are always allowed and
an entry that names nothing served explains no removal.

#### Scenario: A declaration that names nothing served is inert

WHEN the installed file declares a credential the active slot does not serve
and the candidate removes nothing
THEN the guard reports that entry and stops nothing.

#### Scenario: A typo leaves the intended removal refused

WHEN the declaration misspells the credential the candidate removes
THEN the guard still refuses the removal, naming the legs, models and credential
it would drop, because the entry explains only a credential the slot serves.

#### Scenario: Prune does not restore a retired free route

WHEN the input no longer carries a free route under a retired credential
THEN the regeneration guard leaves that route and its credential row out,
`--verify-trusted` accepts their absence, and a route the input still carries
stays.

#### Scenario: A release that clears the entry installs and deploys

WHEN a release ships no retire-credentials file and the prune finds none
installed
THEN the run proceeds without a declaration and the next regeneration carries
the supply again at the class it then announces.

### Requirement: Free-model discovery scan

`llmux-import --scan-free PROVIDER` SHALL list candidate free-model ids
discovered for a connected provider. The scan SHALL use a per-provider
adapter chosen from a provider table (data, not code paths): an unsupported
provider name SHALL fail with a nonzero exit whose error names every
provider that has an adapter. Each output row SHALL report the candidate
id, whether the id is already in the provider's reviewed free map
(`listed`), and a verdict, so an operator can tell a genuinely new free
model from one already deployed.

For a provider whose adapter reads a model catalog (`/models`, pricing or
plan metadata) the scan SHALL make exactly one metadata GET and no chat
completion. It SHALL decide free, billed or unknown from two sources: the
provider's own signal, and the balance evidence the operator gives with
`--leg-state` (below). The provider's signal is read first: the free id suffix (`:free`, `-free`), a boolean free flag
(`isFree`, `is_free`, `free_tier` with its allowance not paused,
`pricing.free`), input and output cost both zero, a `tier` of `free`, or
`allowFree` with both token rates zero and the row not a decision model.
For the Runcrate free-tier allowance adapter, a present marker remains
decisive. When the marker is absent, the scan SHALL read both price
spellings on the row: per-million `pricing.input` and `pricing.output` as
JSON numbers, and per-token `pricing.prompt` and `pricing.completion` as
JSON strings. All four prices present with that JSON type, finite,
nonnegative, and zero SHALL be `free`; all four present with that JSON
type, finite, and nonnegative with at least one positive price SHALL be
`billed`; any missing, wrong-typed, unparseable, negative, or non-finite
price SHALL be `unknown`.

For the `pricing.free` signal, the free flag is the free signal: a
positive scalar price field (`input`, `output`, `prompt`, `completion`,
`cache_read`, `cache_write`) SHALL make the row `billed` even when the free
flag is true. Missing or zero prices SHALL NOT create a `free` verdict
without that flag, and a negative or malformed price SHALL make the row
`unknown` unless the provider explicitly marks it billed. A syntactically
valid nonzero decimal price SHALL keep its mathematical sign even when
conversion to binary floating point underflows: positive tiny nonzero decimal
evidence is positive/billed evidence, negative tiny nonzero decimal evidence
is negative/unknown evidence, and a decimal mantissa of zero remains zero at
every exponent. Numeric catalog spellings SHALL have that sign preserved at
the scan boundary before binary floating-point conversion; quoted decimal
price spellings SHALL use the same decimal-sign rule. The shared permissive
zero reader used by other adapters SHALL use the same mantissa rule only to
decide whether an accepted decimal spelling is zero, without changing that
adapter's treatment of nonzero or invalid evidence.
That sign-preserving rewrite SHALL apply only to price evidence. The fields
are the leaf keys the adapters read: per-million `pricing.input` and
`pricing.output`, per-token `pricing.prompt` and `pricing.completion`,
`pricing.cache_read` and `pricing.cache_write`, the shared cost-zero
`pricing.input_cost` and `pricing.output_cost`, and the allow-free-zero-cost
`dollarsPer1M` and `outputDollarsPer1M`. A decimal spelling under any other
key SHALL keep its existing typed reading: a zero mantissa stays binary zero
(never integer `0` that a date reader would see as 1970), and a nonzero
overflow is not rewritten into a quoted string. A numeric token that does not
end at a JSON value delimiter (`,`, `}`, `]`, or whitespace) is malformed
JSON and SHALL NOT be rewritten into a valid spelling; a catalog whose
numbers are invalid is not evidence, and the scan SHALL fail rather than
revive or park a leg on a malformed price.
A JSON object key names the field it spells: an escape in the key spelling
(`\uXXXX`, `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`) SHALL be decoded
before the key is compared to the price-evidence field list, so an escaped
price key is the same price evidence as its plain spelling. A key whose escape
is truncated or invalid is not price evidence: its number SHALL keep its
spelling, the body SHALL stay for the JSON reader to reject, and the scan
SHALL fail without changing any leg state.
For Kenari, `pricing.free` and those six scalar summary fields are the
classification contract. Top-level `pricing_lines[]` entries and nested
`pricing.tiers` SHALL NOT be independent evidence for a `free` or `billed`
verdict in this scan. In the observed public catalog they duplicate the
scalar summary or describe metered tier detail. When scalar summary evidence
is absent or
inconsistent, the conservative scalar rules above decide the row.
A row whose signal is absent or not of the expected type SHALL be
`unknown`, never `free` or `billed`; a provider with no per-model free
signal (an account-level free quota, such as a quota multiplier) SHALL
report every row `unknown` and SHALL NOT be advertised as free from
metadata. A provider-stated free expiry (`expiration_date`, `retires_on`)
SHALL be reported with the row when present.

With `--leg-state PATH` the scan SHALL also read the runtime leg state file
(`llmux-leg-state.toml`) and apply its balance evidence. A leg row that is
`state = "parked"` and `reason = "balance_402"`, and whose park is still on
at the time of the scan, SHALL turn the `free` verdict of the catalog model
with that id into `billed`, reported as `park=balance_402` with the evidence
`leg state: parked balance_402`. A `parked_until` in the past ends the park,
the same rule as `park_until`: a row with a `parked_until` is evidence until
that instant, a row without one is evidence until its recovery signal. A
`parked` row with any other reason (`subscription_only`, `manual`, ...) and
an `active` or `candidate` row SHALL NOT be evidence. A row turned `billed`
this way SHALL NOT be an adoption candidate.

Park rows are keyed by deployment id. Even when `--scan-config` is present,
the scan SHALL NOT use that config to map a deployment id to a model id; a
`balance_402` park row whose id matches no catalog model id SHALL change no
verdict and SHALL be named in one stderr line telling the operator that park
rows are keyed by deployment id. A leg state file with no such row SHALL
change no catalog row.

The scan's leg-state path is explicit `--leg-state PATH` when present;
otherwise, with `--scan-config CONFIG`, it is the config's effective runtime
path (`server.leg_state_path`, defaulting to `llmux-leg-state.toml` beside
CONFIG). When that path names a file that is missing, unreadable or not a
valid leg state file, the scan SHALL write one warning line to stderr naming
the path and SHALL continue with the provider's signal alone. Without
`--leg-state` and without `--scan-config` the scan SHALL make no 402 evidence
change and SHALL end the evidence of every `free` row with
`no-402-evidence`. The same marker SHALL end the evidence of a `free` row
when the scan's leg-state file holds no `balance_402` park row at all, or
none for that row's id: the marker means this free verdict has no 402
evidence behind it. A row turned `billed` by balance evidence SHALL NOT
carry it.

With `--leg-state` alone the scan SHALL only read the file as evidence;
it SHALL NOT rewrite the file. With `--scan-config CONFIG` the scan SHALL
first identify the scanned service's configured deployments (matched by
base-url host, because config `provider` is the wire protocol rather than the
service). When none is configured, the scan SHALL succeed without reading the
catalog. Otherwise it SHALL reconcile one successful catalog read with those
deployments and atomically replace the scan's leg-state path with the next
runtime leg state. The replacement SHALL use the same writer lock as gateway
park updates: the scan reads the latest file after acquiring that lock and
writes before releasing it, while the catalog request stays outside the lock.
The scan SHALL never delete a leg row. A successful complete-catalog read
contains at least one usable model row whose id is a string with at least
one non-whitespace character. Whitespace-only ids are unusable. Identity
matching is exact and does not normalize whitespace. The scan preserves the
catalog string unchanged, and only an exactly equal upstream id matches it.
A known catalog envelope whose rows are empty, or whose rows yield no usable
id, is unreadable rather than evidence that the provider lists nothing. A
configured free upstream id absent from that successful complete-catalog
read SHALL be
written `parked` with `reason = "gone"`; a later catalog row for the same
exact upstream id SHALL recover it. A row differing only by the free
marker (`:free` or `-free`) is a different catalog row: it SHALL NOT keep
the configured exact id active, resurrect it, replace its upstream id, or
be treated as the paid/free twin of that leg. A partial scan, such as the
Experiential promotion page that lists only promoted ids, SHALL NOT park a
missing configured leg `gone`: absence from the selection is unknown, not
removal from the provider. A catalog envelope that says another page
exists (a continuation link or cursor, `has_more`, or a total beyond the
rows read) is likewise incomplete evidence: because the scan makes exactly
one metadata GET, it SHALL treat that response as unreadable rather than
parking ids missing from page one. A catalog the scan cannot read SHALL fail
a writing run rather than park every leg as `gone`; with `--leg-state` but
without `--scan-config` the same unreadable catalog SHALL be a warning and a
read-only result, not a write error. A scan row that states no free end
states no provider expiry fact: it SHALL NOT park a leg `expired` by
itself. Expiry precedence is the runtime's precedence: the operator's
configured `free_until` wins over the provider-stated scan end, so a
future configured end SHALL recover an `expired` park even when the
current scan states no end, and a lapsed configured end SHALL expire the
leg. Without a configured end, only a free end stated by the current scan
can park or recover `expired`. A free end SHALL NOT expire a leg the
operator routes as billed, and SHALL NOT replace a park only the operator
lifts.

A configured leg the operator routes as billed whose scan row is `free`
SHALL become `state = "candidate"` with `reason = "correction_to_free"`,
whether or not it already has a state row, unless an operator-only park is
already on the leg. It SHALL NOT become an automatic free leg.

A scan write SHALL not reassign a model identity. A free catalog id inside
the reviewed substitution range of a configured leg SHALL be reported as
an adoption diff for that leg and SHALL NOT be written as a state-row
candidate; an id outside the range SHALL be written as
`state = "candidate"` with `reason = "out_of_substitution_range"`. A
version difference is outside the range even inside one model family: a
retired `flint-v1.0` leg is parked `gone` while a listed `flint-v1.1` free
id remains a candidate, never an automatic replacement.

A row the provider reports `free` whose id is not in the operator's
configured ids (`--scan-configured`, one upstream id per line) SHALL be
reported as an `adoption candidate`: its output line SHALL contain those
words and the scan SHALL NOT report any model as adopted. Adding a model or
an upgrade pair stays an operator config change.

A 402 answer to a probe SHALL park the leg and SHALL be reported with one of
two reasons: `subscription_only` when the body mentions a subscription (any
letter case), otherwise `balance_402`. A `subscription_only` model SHALL NOT
be advertised or adopted. This classification SHALL NOT change routing.

A catalog of a shape the adapter does not know SHALL yield no candidates and
one log line naming the provider, the URL host and the top-level JSON keys;
it SHALL NOT log the response body or any part of the URL query. A public
catalog SHALL be read without the key; a key-only catalog SHALL refuse to
run without a key rather than send an anonymous request. With `--scan-config`,
an `api_key` credential already configured for a deployment of that service
MAY supply the catalog key, an explicit `--scan-key-file` SHALL win, and the
key value SHALL NOT appear in output.

With `--scan-min-interval SECS` and `--scan-last-read PATH` the scan SHALL
record read attempts separately from successful coverage. A catalog read
SHALL record its attempt once the provider read completes, including for an
unrecognized catalog shape or a later overlay/state-write failure, so the
timer SHALL NOT retry that provider on every tick. A read the provider
refuses with 429 SHALL likewise record an attempt. Neither record is
coverage by itself. A scan SHALL record coverage only after its usable rows
and every requested leg-state write complete, and coverage SHALL NOT move
that read's attempt timestamp, so the minimum interval starts when the read
finished rather than when the later state write finished. When a run is
inside the minimum interval, it SHALL write `skipped-interval` only if
fresh coverage was recorded inside that interval; otherwise it SHALL write
`skipped-interval-unverified`. A legacy scalar timestamp is an attempt only
and SHALL NOT become retroactive coverage.

With `--scan-outcome-file PATH` the scan SHALL write one machine-readable
outcome token before exiting in these cases: `completed` after a successful
scan, including any requested leg-state write; `skipped-interval` when the
minimum read interval makes the run a no-op backed by fresh completed
coverage; `skipped-interval-unverified` when the run is throttled without
such coverage; `skipped-unconfigured` when the active config has no
deployment for the service; and `catalog-unreadable` when the provider
evidence cannot be fetched, decoded as a known catalog, or treated as
complete. A usage error or an operational failure (for example a state-write
failure, a scan-time bookkeeping failure, or a required fail-closed write
failure) SHALL NOT be relabeled as a catalog outcome: the caller SHALL treat
a missing, unreadable, or process-inconsistent outcome as an operational
failure. The outcome file is control metadata only and SHALL NOT carry a
credential, response body, or model-row payload.

In its default promotion-scan mode the Experiential adapter keeps the
promotion-marker page and the probe below; no other provider SHALL be
probed. Without `--scan-key-file` that mode SHALL make no authenticated
upstream call and every verdict SHALL be `unverified`. With a key the
Experiential adapter SHALL probe each candidate with a minimal chat
completion and classify by the response's `usage.cost`: zero or less is
`free`, positive is `billed`, a model-not-found answer is `unavailable`.
A quota or rate-limit class answer — status 429 or a quota/rate-limit
code in any error field — SHALL be `unknown` (a parked leg), never
`billed` or `unavailable`, so temporary caps never remove a model.

`--scan-evidence-file PATH` SHALL be valid only with the probing Experiential
scan: the flag SHALL be rejected with any other provider, with
`--scan-metadata-only`, and without a key, because none of those measures a
candidate's cost. After the probes and before the completion outcome, the
scan SHALL write `PATH` from this run's answers only: one entry per `:free`
candidate the probe measured at `usage.cost` zero or less, naming the combo
(the upstream id without its `:free` suffix), the upstream id, `cost_basis`
`measured_zero` and this run's `measured_at`, and carrying no other key. A
positive, quota, unavailable or unprobed answer SHALL produce no entry, and
neither SHALL an id or combo the reviewed table already carries. The file
SHALL be rebuilt from this run, so an entry this run did not prove free
disappears; a run that fails its provider read SHALL leave the file
untouched, and a write failure SHALL fail the run before `completed` is
published. The file SHALL NOT carry a credential or any synthetic key value.

`--scan-metadata-only` is valid only with `--scan-free experlabs`. In
that mode the scan SHALL NOT read the promotion-marker page and SHALL
NOT make a probe or chat-completion call. It SHALL read the authenticated
`/api/v1/credits` account metadata and the public `/api/plan-discounts`
metadata. The account reader SHALL interpret the plan tier at
`data.plan.tier` and the free-core model slugs at
`data.plan.free_core.models[].slug`. A missing key, an unreadable
response, or an unrecognized shape SHALL fail the scan. When the scan has
the gateway config and the
effective leg-state path, it SHALL first close the in-scope bare-flash
targets as `paid_now`; an unestablished entitlement SHALL NOT leave those
legs dispatchable merely because their previous row was active or absent.
Without that config and path there is nowhere trustworthy to write, so
the original scan failure is unchanged. The scan SHALL emit exactly one
row, for the exact upstream id `deepseek-v4.1-flash`;
`deepseek-v4.1-flash-1017`, a `:free` spelling, and every other
near-match are different ids and SHALL NOT inherit the row. The row is
`free` only when that exact slug is one of the account's
`data.plan.free_core.models[].slug` values or when its exact
plan-discount row gives the account's `data.plan.tier` a 100% discount;
otherwise it is `billed`. A discount for another plan or another slug is
not evidence. The retired flat `plan_tier`/`free_core_models` fixture
shape is not a compatibility contract.

With `--scan-config`, the metadata-only row SHALL reconcile every
configured deployment that sends exact upstream id
`deepseek-v4.1-flash` on the scanned Experiential host, regardless of
the customer-facing model name. The target set is structural, so a
canonical name, an operational alias, or a later alias added to the
config is treated alike. The exact `deepseek-v4.1-flash-1017` leg,
every other upstream id, same-spelling deployments on another service,
and every other provider's rows SHALL remain outside the scan write.
When no such target deployment is configured, the scan SHALL succeed
without reading account metadata or writing an adoption candidate, and
with `--scan-outcome-file` it SHALL write `skipped-unconfigured` so the
timer reads a deliberate no-coverage run, not a missing outcome.
Entitlement belongs to one account: when the operator names a
`--scan-credential`, only target deployments using that credential
SHALL receive its verdict. When target deployments use more than one
credential and the operator did not name one, no account has positive
evidence from that run; the scan SHALL fail and close every structural
target rather than apply one account's verdict to another or leave the
legs dispatchable. A `billed` or fail-closed verdict parks those target
deployments `paid_now`; a later successful `free` verdict recovers the
same account's deployments through the ordinary overlay recovery rule.
The scan SHALL NOT rewrite an upstream id or substitute a `:free`
spelling.

The probe carries the key in the Authorization header; the probe base
SHALL be https or loopback http (any other scheme/host SHALL fail the
probe as `unknown`), probes SHALL obey a 20-second deadline, and probe
bodies SHALL be capped at 64 KiB. The page fetch SHALL be capped at 20
seconds and 1 MiB.

#### Scenario: Scan reports a new free model

WHEN a provider's page advertises `Free as <id>:free` for an id not in
the reviewed free map and the probe answers `usage.cost = 0`
THEN the row reports `listed=false` and `verdict=free`, so the id is a
candidate for a new free deployment.

#### Scenario: Quota exhaustion parks the candidate

WHEN a probe answers 429 or an error whose code is a quota class
THEN the verdict is `unknown`, never `billed`, so a temporarily capped
free model is parked rather than treated as billed or removed.

#### Scenario: No key, no probe

WHEN `--scan-free` runs without `--scan-key-file`
THEN candidates are reported with `verdict=unverified` and no upstream
request is made.

#### Scenario: Catalog provider is read without a chat call

WHEN `--scan-free` names a provider whose adapter reads a model catalog
THEN the scan sends one metadata GET, sends no chat completion, and
reports each model `free` or `billed` from the provider's own signal.

#### Scenario: Provider with no per-model signal is never free

WHEN the catalog of a provider whose free offer is an account-level quota
carries a `quota_multiplier` greater than zero
THEN every row is `unknown`; it is neither `free` nor `billed`.

#### Scenario: Free but not configured is an adoption candidate

WHEN a provider's catalog reports an id `free` and the id is not among the
operator's configured ids
THEN the output line contains `adoption candidate` and no line says the
model was adopted.

#### Scenario: A configured free end revives an expired leg

WHEN a leg is parked `expired` on a provider-stated end, the operator's
configured `free_until` is later, and a scan row states no end
THEN the scan recovers the leg while keeping the provider-stated end as
row evidence.

#### Scenario: A partial promotion scan is not absence

WHEN a writing scan reconciles an Experiential promotion page that lists
only promoted ids and a configured leg's id is absent from that page
THEN the leg is not written `gone` on that evidence alone.

#### Scenario: Bare-flash entitlement loss and return

WHEN a metadata-only Experiential scan first reads no exact
`deepseek-v4.1-flash` entitlement and a later scan reads the exact
entitlement restored
THEN every deployment that sends exact upstream `deepseek-v4.1-flash`
on that host, including same-upstream aliases under other customer-facing
names, is parked `paid_now` while it is absent and recovers when it
returns; the scan sends no chat completion, and exact
`deepseek-v4.1-flash-1017` stays unchanged.

#### Scenario: Bare-flash entitlement cannot be established

WHEN the account-metadata read or scan key is unavailable during a
metadata-only Experiential scan that has the gateway config and leg-state
path
THEN the scan fails for operator visibility, the structural bare-flash
targets in the scanned credential scope are written `paid_now` before the
failure returns, and a later successful free scan recovers them.

#### Scenario: Bare-flash entitlement does not cross an account boundary

WHEN two credentials serve exact upstream `deepseek-v4.1-flash` on the
scanned Experiential host and the operator names one credential
THEN the verdict changes only that credential's target deployments; when
the operator names none, the scan fails and closes every structural target
because none of the accounts has positive free evidence from the run.

#### Scenario: A retired model version is not reassigned

WHEN a writing scan reconciles a configured free leg for
`recursive/flint-v1.0` and the successful catalog lists only
`recursive/flint-v1.1:free` from that family
THEN the v1.0 leg is written `parked` with `reason = "gone"`, the v1.1 id
is written as a candidate with `reason = "out_of_substitution_range"`,
and no automatic adoption or replacement is written.

#### Scenario: A paid markerless twin is not the exact free id

WHEN a configured leg routes `vendor/model:free` and a successful complete
catalog lists only the paid row `vendor/model`
THEN the exact free leg is written `parked` with `reason = "gone"`, the
leg's upstream id is not rewritten, and the paid row is neither free
evidence nor an automatic replacement.

#### Scenario: A catalog page with a continuation is not removal evidence

WHEN a successful catalog response has a known model-list envelope but its
own pagination metadata says another page exists
THEN a writing scan fails as an unreadable or partial catalog and leaves
every prior leg row unchanged, even when the configured exact id is absent
from the first page.

#### Scenario: An empty catalog is not removal evidence

WHEN a successful catalog response has a known model-list envelope but no
usable model rows
THEN a writing scan fails as an unreadable catalog and leaves every prior
leg row unchanged, even when configured exact ids are absent.

#### Scenario: A row without a free end states no expiry fact

WHEN a leg has a recorded free end in the past but the current scan row
states no free end
THEN the scan does not write or lift an `expired` park on that evidence
alone; a billed leg stays routable as billed and an operator park keeps
its operator reason and end.

#### Scenario: Subscription-only 402

WHEN a probe answers 402 with a body that mentions a subscription
THEN the reason is `subscription_only` and the leg is parked, not
advertised and not adopted.

#### Scenario: Balance 402

WHEN a probe answers 402 with a body that does not mention a subscription
THEN the reason is `balance_402` and the leg is parked.

#### Scenario: Balance evidence from the leg state file

WHEN `--leg-state` names a leg state file with a row `state = "parked"`,
`reason = "balance_402"` and a `parked_until` in the future (or none), and
the catalog lists a model with that id as `free`
THEN that row is `verdict=billed park=balance_402` with the evidence
`leg state: parked balance_402`, and it is not an adoption candidate.

#### Scenario: An expired balance park is not evidence

WHEN the leg state file holds a `balance_402` park row whose `parked_until`
is already past
THEN the row is not evidence and the `free` catalog row stays `free`.

#### Scenario: Other park reasons are not balance evidence

WHEN the leg state file holds a `parked` row with another reason, or an
`active` or `candidate` row carrying `balance_402`
THEN no catalog row changes.

#### Scenario: A park row keyed by a deployment id

WHEN a `balance_402` park row's id matches no catalog model id
THEN no verdict changes and stderr names the row in one line saying park
rows are keyed by deployment id.

#### Scenario: A missing or broken leg state file

WHEN `--leg-state` names a file that is missing, unreadable or not a valid
leg state file
THEN stderr carries one warning line naming the path and the scan continues
with the provider's signal alone.

#### Scenario: No leg state file given

WHEN `--scan-free` runs without `--leg-state`
THEN every `free` row's evidence ends with `no-402-evidence` and no verdict
changes.

#### Scenario: A leg state file with no balance park row

WHEN `--leg-state` names a valid leg state file with no `balance_402` park
row, or none for a given free row's id
THEN that `free` row's evidence ends with `no-402-evidence` and no verdict
changes.

#### Scenario: Unknown response shape

WHEN a provider's catalog is JSON without a `data` or `models` list
THEN the scan reports no candidates and logs the provider, the host and
the top-level keys, and the body is not logged.

### Requirement: Free-leg lifecycle verification

`llmux-import --verify-free CONFIG` SHALL re-verify every deployment the
config explicitly marks `billing = "free"` and SHALL print one JSON report.
Free is the explicit marker only: quota or expiry metadata without that marker
SHALL NOT admit a leg into verification, matching free-only routing, and the
verifier SHALL send no request for a billed or unmarked deployment. Each row
SHALL identify the deployment (`leg_id`, `canonical_model`, provider kind) and
its `capacity_ref` (`base_url_host`, `upstream_model`, `credential_scope` —
the credential id, or `anonymous`), and SHALL report `classification`,
`tombstone_candidate`, `evidence_source`, `probed`, normalized evidence
(`cost`, `error_class`, `http_status`, `observed_at`, `probed_at`),
`expires_at` when present, and a machine-operable `reason` for an
inconclusive or skipped check. Credential values and configured header values
SHALL never appear in the report.

Lifecycle evidence SHALL be judged once per exact upstream capacity ref, not
per canonical row: rows that share host, upstream model, credential scope,
base path (ignoring a trailing slash), and configured headers SHALL share one
verdict and at most one metadata read and
one probe, while the same model under another credential is separate
capacity. A wildcard deployment (`upstream_model = "*"`) has no fixed upstream
model, so it SHALL be `unknown` with a reason and no upstream request.

Verification SHALL prefer cheaper evidence in this order, because checking
must not spend the scarce free quota it protects: passive buyer observations,
then free provider metadata, then an active chat probe. Passive evidence is
read from the gateway request log given by `--verify-free-request-log PATH`
(tail only). The newest attempt-leg outcome for any leg on the capacity ref
within the last 24 hours, from a record whose `traffic_class` is not
`synthetic_probe`, decides the verdict. Records older than the config file's
modification time SHALL be ignored, because the importer assigns leg ids by
position and an earlier record may describe other capacity under the same id.
Once a leg's `expires_at` has passed, records from before that expiry SHALL be
ignored for its capacity ref. Otherwise: `routed` is `still_free`, and
`rate_limited` or `quota_exhausted` is `quota_drained`. Other outcomes
(network, 5xx, timeout, auth, not-found) and older records are not lifecycle
evidence and fall through. When passive evidence decides a capacity ref, the
verifier SHALL send no metadata or chat request for it. Provider metadata such
as a model catalog or quota endpoint is the next source. A catalog listing
SHALL NOT by itself classify a leg `still_free`, because listing does not
prove servability. Catalog absence MAY classify `promo_ended` only for a
reviewed metadata adapter whose catalog is known to be complete for the free
ids. Experiential's catalog is not such evidence for free ids because it omits
`:free` ids. Providers without a reviewed metadata adapter SHALL remain
inconclusive rather than using absence as removal evidence.

An active one-token chat probe SHALL run only within the per-run budget the
operator grants with `--verify-free-probe-budget N`, counted per capacity
ref. The default budget is 0 and SHALL make no chat-completion request; a
capacity ref left without budget SHALL be `unknown` with a reason. The budget
is for capacity the operator considers important and sparse in buyer
traffic, because request-capped free tiers count even tiny probes against the
same quota as buyer traffic. The verifier SHALL NOT blind-probe even within a
budget. A capacity ref probes only when its host is in the reviewed probe-safe
table and the deployment can use the OpenAI chat-completions probe shape with either a static API-key credential or
explicit anonymous access. Every other leg SHALL be `unknown` with
`probed = false` and a reason; no chat request SHALL be made for it. A host
joins the table only with per-account evidence that a probe cannot spend
money. Failing closed for a zero-balance account is not enough, because a
funded account is charged the moment a discount ends and the verifier cannot
see the balance. The table currently holds loopback test fixtures only, so
production verification relies on passive and metadata evidence. Metadata
reads and probes SHALL carry the deployment's configured headers before the
bearer key, as the gateway adapter does, so they see the buyer's account and
organization context.

A probe that returns `usage.cost == 0` (or less) SHALL classify the leg
`still_free`. Positive cost, a billing class answer (`insufficient_credits`,
402, or payment/credit failure), or provider termination (`model_not_allowed`,
`model_not_granted`, or 404/not-found) SHALL classify it `promo_ended`. A 429,
cooldown, quota, or rate-limit class answer, with any status, SHALL classify
it `quota_drained`, even when the error text also contains billing words. A
5xx SHALL be `unknown` with `error_class = "server_error"` even when its text
names billing ("billing service unavailable"), because it is the upstream
failing rather than an answer about the offer. Any other result, including
network errors and timeouts, SHALL be `unknown` with normalized evidence. When the config row's `expires_at` has already
passed but passive or probe evidence says it still serves free, the
classification SHALL be `promo_extended`, signalling either an extended
promotion or stale expiry metadata rather than an end.

Only `promo_ended` SHALL set `tombstone_candidate = true`. A tombstone
suppresses publication — routing, `/v1/models` advertising, and config
regeneration — and SHALL NOT delete the config or recovery-source row; a later
`still_free` or `promo_extended` verdict for the same capacity ref is the
recovery signal that lifts it. `quota_drained` and `unknown` SHALL never set
it: quota exhaustion, cooldowns, transport failures, and missing traffic park
capacity and recover automatically, they are not removal evidence.

Lifecycle probes SHALL use the same minimal one-token chat request and safety
bounds as discovery probes: https or loopback-http base URLs only, a 20-second
deadline, and a 64 KiB response-body cap. Metadata reads SHALL use the same
transport policy and deadline, with a 1 MiB catalog cap.

#### Scenario: Default verification does not spend a probe

WHEN a configured free leg has no passive buyer observation and its metadata
is missing or inconclusive, and no probe budget is granted
THEN its row reports `classification = "unknown"`, `probed = false`, and the
reason, and the verifier makes no chat-completion request.

#### Scenario: Buyer traffic decides without an upstream request

WHEN the request log holds a buyer `routed` attempt on a free leg from an hour
ago, and a later buyer `rate_limited` 429 attempt on another free leg
THEN the first row reports `still_free` and the second `quota_drained` with
`evidence_source = "passive_buyer"`, `tombstone_candidate = false`, and the
observation time, and the verifier sends no request for either.

#### Scenario: Probe, stale, pre-config, and pre-expiry traffic are not buyer evidence

WHEN the only request-log records for a free leg are a `synthetic_probe`
record, a buyer record older than 24 hours, a buyer record older than the
config file, or, for a leg whose `expires_at` has passed, a buyer record from
before that expiry
THEN the verifier falls through to metadata and the probe budget for it.

#### Scenario: One verdict per exact capacity ref

WHEN two canonical rows route to the same upstream host, upstream model, and
credential, and a third uses the same model under another credential
THEN the first two rows share one `capacity_ref` and one probe, and the third
is judged separately.

#### Scenario: The probe budget caps chat requests per run

WHEN three free capacity refs need a probe and `--verify-free-probe-budget 1`
is passed
THEN exactly one chat request is sent and the other two rows are `unknown`
with a reason naming the exhausted budget.

#### Scenario: Billed and unmarked deployments are never touched

WHEN a config holds an explicitly free, an explicitly billed, and an unmarked
deployment and a probe budget is granted
THEN only the free deployment appears in the report and receives requests.

#### Scenario: Metadata absence ends a promo without a probe

WHEN a reviewed metadata catalog no longer lists a configured free model
THEN its row reports `classification = "promo_ended"`,
`evidence_source = "free_metadata"`, `tombstone_candidate = true`, and
`probed = false`.

#### Scenario: Metadata presence is not free evidence

WHEN a reviewed metadata catalog still lists a configured free model but no
passive or probe evidence is available
THEN its row reports `classification = "unknown"` rather than `still_free`,
because a catalog listing does not prove servability.

#### Scenario: Cost-positive free leg becomes a tombstone candidate

WHEN a probe budget is granted and a configured free leg probes successfully
with `usage.cost > 0`
THEN its row reports `classification = "promo_ended"`,
`tombstone_candidate = true`, the observed cost, and the probe time.

#### Scenario: Quota exhaustion and cooldown park, never tombstone

WHEN a probe returns 429 with a quota error, or 403 with a cooldown error
whose text also mentions billing
THEN its row reports `classification = "quota_drained"` and
`tombstone_candidate = false`.

#### Scenario: A billing-worded 5xx is not a promo end

WHEN a probe returns 503 with "billing service unavailable"
THEN its row reports `classification = "unknown"`,
`error_class = "server_error"`, and `tombstone_candidate = false`.

#### Scenario: Unknown probe policy makes no upstream call

WHEN a probe budget is granted for a configured free leg whose host is not in
the reviewed probe-safe table (today, any non-loopback host, Experiential
included)
THEN the row reports `classification = "unknown"`, `probed = false`, and the
reason, and the verifier makes no upstream request for that leg.

#### Scenario: Wildcard deployment is not verified

WHEN a free catch-all deployment has `upstream_model = "*"`
THEN its row reports `unknown` with a wildcard reason and the verifier sends
no request for it.

#### Scenario: Expired promo still free signals extension

WHEN a configured free leg with an `expires_at` in the past is still served
free by buyer traffic or a budgeted probe
THEN its row reports `classification = "promo_extended"` rather than
`still_free`, so stale expiry metadata or a real extension can be reviewed.


#### Scenario: Lapsed free offer still active

WHEN a configured free leg has a `free_until` that the gateway treats as
passed (`now >= free_until`, the same boundary as its expiry gate) and the
leg is not already closed by its configured `expires_at`
THEN its row reports `free_status = "free_expired_still_active"` and the
verifier exits with `FREE_EXPIRED_STILL_ACTIVE` instead of `0`, because the
gateway is still routing to a leg whose announced free period has ended.

WHEN the leg's configured `expires_at` has itself passed
THEN the gateway already skips that leg, so its row SHALL NOT report
`free_expired_still_active` whatever its `free_until`.

### Requirement: Scheduled free-model discovery

The shipped `llmux2-discovery.timer` SHALL run the free-model discovery
scan on its 5-minute cadence (`OnUnitActiveSec=300`). The service SHALL
resolve the recorded active slot from `active.json` and pass that slot's
TOML as `--scan-config` to one `--scan-free PROVIDER` run per catalogue
provider in `llmux-import`'s provider table, plus one `--scan-free
experlabs` run. The Experiential run SHALL pass `--scan-metadata-only`. A
provider with no deployment in the active
config SHALL be skipped before any catalog read. The service SHALL pass a
per-provider `--scan-outcome-file` and use its token to classify the run:
`completed` or `skipped-interval` is coverage, `skipped-unconfigured` is
neutral, `skipped-interval-unverified` is provider-scoped noncoverage,
`catalog-unreadable` is a provider-scoped catalog failure, and a missing,
unreadable, or process-inconsistent outcome is an operational failure. An
optional
`$HOME/llmux2/scan-keys/<provider>` file SHALL be passed as that one
provider's `--scan-key-file`, taking precedence over a catalog key resolved
from the active config. The service SHALL make zero
model calls: catalogue scans and the metadata-only entitlement scan are
metadata GETs only, so a scan cannot spend quota or bill an account. Each
run SHALL write only its own provider's legs into the active config's
effective runtime leg state file, leaving the other providers' rows as they
are, and SHALL honour `--scan-min-interval` with `--scan-last-read` so a
provider is read at
most once per interval. The running server applies the fresh state by
polling the leg state file (`leg_state_poll_interval_secs`, default 60
seconds; setting it to 0 disables polling so the file is read
only at startup and on `POST /admin/reload`), so a scan applies
without a redeploy and without a reload step. The leg state path is
`server.leg_state_path`, defaulting to `llmux-leg-state.toml` beside
the config file. Every provider scan SHALL still run before the aggregate
result is decided. A catalog-unreadable provider SHALL fail the unit when no
connected provider scan completed or was fresh in its interval; when such
coverage exists, the unit SHALL succeed but SHALL log a partial catalog scan
failure, and the provider's own error SHALL remain in the journal with its
provider, URL, and HTTP status when the read returned one. If every
connected provider catalog is unreadable, or any scan outcome is missing or
operationally inconsistent, the unit SHALL fail, so stale state is never
served silently.

#### Scenario: A missed discovery run catches up

WHEN the host was down and the timer resumes
THEN the scan runs on the next tick and each provider whose minimum
interval has lapsed is read again.

#### Scenario: One catalog fails while another provider succeeds

WHEN one connected provider's catalog read fails and another connected
provider scan completes or is fresh in the same service run
THEN every provider is still attempted, the failed provider's prior leg rows
are not rewritten from the unreadable catalog, the successful provider's own
leg-state changes are written, the journal keeps the failed provider, URL,
and HTTP status, and the unit reports a partial catalog scan failure without
exiting nonzero.

#### Scenario: Every connected catalog fails

WHEN no connected provider scan completes or is fresh in its interval
THEN the unit exits nonzero after the remaining provider scans ran, with
each provider's catalog failure still visible.

#### Scenario: A throttled failed attempt is not fresh coverage

WHEN a provider's previous attempt inside the minimum interval was a 429 or
another attempt with no completed usable scan, and no connected provider has
completed or freshly covered state
THEN the next throttled run SHALL write `skipped-interval-unverified`, every
provider SHALL still be classified, and the unit SHALL exit nonzero.

#### Scenario: Discovery applies without a redeploy

WHEN a discovery scan changes the leg state
THEN the running gateway serves the new state after its next leg-state
poll and no slot swap, reload or binary deploy happens.


### Requirement: Reviewed free-tier conditions

The importer SHALL keep a reviewed table of provider-documented free-tier
conditions (`src/free_conditions.rs`), each row citing its official source,
and SHALL stamp what the table documents onto emitted free legs: `quota`
fields the `QuotaSpec` shape can express. Sliding rpm/rpd/tpm/tpd caps are
emitted directly; hourly, monthly, and wall-clock-anchored caps whose exact
window shape or reset phase is unverified are documented in the row and either
approximated by a strictly safer sliding bound or omitted. Fixed anchored
windows are representable in `[[shared_quotas]]`, but the importer does not
emit them today. The table also stamps `expires_at` for time-boxed free
offers. A row whose documented cap is one
account-wide (or per-IP) allowance SHALL instead name a `[[shared_quotas]]`
family: the emitted config carries one `[[shared_quotas]]` row per family
and each matching leg binds it with `shared_quota`, so two legs on the same
credential — or on the same provider and base URL for anonymous legs — draw
on one window rather than duplicating the allowance per leg. A leg whose
row only covers a specific plan SHALL keep its existing billing decision —
the table caps, it does not assert free — while a row for a
plan-independent offer (a provider-documented `:free` model variant, a
per-IP anonymous allowance) SHALL mark the leg `billing = "free"` without
`--free-providers`. Anonymous allowances SHALL apply only to credential-less
legs, and plan-independent assertions SHALL never apply where a key could
sit on a paid plan.

#### Scenario: Documented caps emitted on free legs

WHEN a combo leg maps to a model the conditions table covers and the leg is
free
THEN its deployment carries the documented `quota` fields — or a
`shared_quota` binding when the row's cap is one account allowance — so the
gateway throttles the leg instead of learning the cap from a 429.

#### Scenario: Free-plan evidence binds to one account

WHEN `--free-providers` has a `kind = "connection"` entry naming a builtin
key's export connection id with `model = "gemini-3.1-flash-lite"`, or a
`kind = "workers-account"` entry naming a Cloudflare account id with a
Workers AI model
THEN only those legs on that key or account emit `billing = "free"`; other
models, other keys of the same provider or host, other Cloudflare accounts,
provider-id or host rows, and a node id claiming the Cloudflare prefix stay
billed.

#### Scenario: Free-plan evidence kinds never cross

WHEN a `--free-providers` entry without `kind` names a string that equals a
builtin key's export connection id or a Cloudflare account id, or a
`connection` or `workers-account` entry names a string that equals a custom
provider-node id
THEN that leg stays `billing = "billed"`; and an entry with an unknown `kind`
or a `workers-account` value that is not a 32-hex account id aborts the
import.

#### Scenario: Free variant marks itself

WHEN an OpenRouter leg's upstream model id ends in `:free`
THEN it emits `billing = "free"` with `shared_quota = "openrouter-free"`
under a `[[shared_quotas]]` row carrying `rpm = 20` and `rpd = 50`, and
needs no `--free-providers` entry.

#### Scenario: Time-boxed offer expires

WHEN a free leg sits on a host whose reviewed conditions carry an
`expires_at`
THEN the emitted deployment carries that stamp, so the leg stops taking
requests when the promo ends; billed legs on the same host are unstamped.

### Requirement: Morph Ultra import boundary

With `--morph-ultra`, the importer SHALL treat keyed connections to the
official Morph endpoint as Ultra-plan credentials: it SHALL emit only the
reviewed in-scope upstream ids (`morph-kimik31`, `morph-dsv41flash`,
`morph-dsv41flash-1017`, and `morph-dsv41flash-abliterated`), drop other Morph
upstream ids with a warning, and write the same exact list as the credential's
`allowed_upstream_models`.
This is the reviewed DeepSeek-plus-Kimi-K3.1 subset, not a mirror of every id
Morph may mark with Ultra metadata. The ambiguous `morph-kimik3` id SHALL
remain excluded because the reviewed scope uses only canonical Kimi K3.1;
Morph's machine-readable catalog also identifies it as Kimi K3 rather than
Kimi K3.1, even where Ultra prose calls it a K3.1 alias. Without the flag,
Morph imports SHALL remain unfiltered.

#### Scenario: Paid Kimi Abliterated never enters an Ultra config

WHEN an export combo asks for `morph/morph-kimik3-abliterated` and the import
runs with `--morph-ultra`
THEN no deployment on the Morph credential contains that per-token model,
the credential allowlist omits it, and the import warns that it is outside
the reviewed Morph Ultra scope.

#### Scenario: Opt-in only

WHEN the same export imports without `--morph-ultra`
THEN existing Morph deployments keep their prior behavior, because not every
Morph key is an Ultra-plan key.

### Requirement: Build commit is observable

`llmux-server` SHALL embed the commit it was built from: an explicit
`LLMUX_BUILD_SHA` build environment value, otherwise `git rev-parse HEAD` of
the checkout, otherwise `unknown`. An explicit value SHALL be at most 64
characters of `[0-9A-Za-z._+-]`; any other value, including one that is not
UTF-8 (which SHALL NOT read as unset), SHALL fail the build, since
the commit is sent as a header and an invalid header byte would turn every
health check into a 500. It SHALL expose that value as the
`x-llmux-build` header on `/healthz` (the body stays exactly `ok`), as
`commit` in `GET /admin/status`, and through `llmux-server --version` (or
`-V`), which prints `llmux-server <version> (<commit>)` and exits 0 without
loading a config. The build script SHALL watch only git paths that exist (a
packed-only branch through its nearest existing ref directory, so the next
commit's loose ref is noticed) and SHALL NOT include a dirty marker, so builds
stay cached between commits yet never report a stale commit.

#### Scenario: A non-UTF-8 override fails the build

WHEN `LLMUX_BUILD_SHA` holds bytes that are not UTF-8
THEN the build script fails with a message naming `LLMUX_BUILD_SHA` and
UTF-8, instead of falling back to git or `unknown`.

#### Scenario: Merged but not deployed is mechanical

WHEN an operator compares `curl -sI http://127.0.0.1:8090/healthz` header
`x-llmux-build` against `origin/main`
THEN a merged commit that is not an ancestor of the running commit is known
to be undeployed, without reading binary names or logs.

### Requirement: Simple and extensible

The codebase SHALL stay simple with low overhead, and be easy to extend and
maintain. Code that does not serve the requirements should be removed or
merged.

#### Scenario: Dead path pruned

WHEN a module no longer serves a requirement
THEN it is removed or folded into the code that replaces it.

### Requirement: Host-side snapshot producer

`deploy/producer/dump-omniroute.py` SHALL be the host-side replacement for the
container dump: it SHALL open the live OmniRoute database read-only
(`SQLITE_OPEN_READONLY`) and SHALL read the eight tables inside a single
`BEGIN`/`COMMIT` transaction, SHALL decrypt every `enc:v1:` field — top level
and nested inside a JSON string column — with the container's key schedule
(`scrypt(pass, b"omniroute-field-encryption-v1", N=16384, r=8, p=1, dklen=32)`),
and SHALL print one JSON object whose keys are exactly those eight tables.
It SHALL print no field value, key or passphrase on either stream. A table with
zero rows SHALL be `[]`, the same object the container dump writes, and the
column names SHALL come from the schema rather than from a cursor whose
`SELECT` has already completed.

`deploy/producer/refresh-export-host.conf` SHALL run that producer as the drop-in
of the prune unit before the tracked `export-filter` and `snapshot-record`
stages, and SHALL record the manifest with `--source host-sqlite-dump`. It SHALL
be installed and edited by the deploy account, and SHALL name the producer
through one fixed root-owned executable path, with no `/usr/bin/env`, no
`PYTHONPATH` assignment and no deploy-account-writable path, because the step
runs as root while `/opt/omniroute` is not traversable by `opc`. That executable
SHALL be owned by `root`, SHALL NOT be writable by `opc`, and SHALL be the only
argument of the sudoers rule the site installs. The database and key
permissions SHALL NOT be widened to make the producer run.

#### Scenario: A table is empty

WHEN any of the eight tables holds no row, including the repository's own import
fixture case (`model_combo_mappings: 0`)
THEN the producer exits 0 and writes that table as `[]`, and the snapshot, the
filter and the manifest complete as on a full database, instead of the dump
stopping prune with an `apsw.ExecutionCompleteError`.

#### Scenario: A field fails to authenticate

WHEN the derived key does not decrypt a field, or a tag does not authenticate
THEN the producer exits non-zero with **zero bytes** on stdout, after reporting
the `decrypt_fail` count on stderr, so a caller that redirects stdout publishes
nothing, rather than a snapshot of ciphertext.

#### Scenario: The producer fails under the drop-in

WHEN the producer step ends non-zero, or another step of the drop-in fails
THEN the step stops with `set -e` before the `mv`, so `export.snapshot.json` and
its manifest are neither replaced nor created, and both `umask 077` temporaries
are removed on exit. A drop-in without `set -e` publishes the failed run's
leftovers, which the host tests reject.

#### Scenario: Root loads no deploy-account code

WHEN a site installs the producer
THEN the script, the APSW vendor directory and the wrapper that exports
`PYTHONPATH` and `OMNIROUTE_DATA_DIR` are owned by `root` and not writable by the
deploy account, the sudoers rule holds a single fixed path with no arguments,
and the deploy account's `~/llmux2` contributes only the snapshot, the filter,
the manifest and the drop-in itself.

#### Scenario: A root-only path is declared for prune

WHEN `producer.env` (read by `prune.sh` as the deploy account) declares a
`PRODUCER_DB` or `PRODUCER_KEY` the account cannot read
THEN `check_producer` refuses the run before prune starts, so a site cuts over by
removing the container's declarations from that file and keeping the root-only
paths inside the root-owned wrapper, not by widening their permissions.
