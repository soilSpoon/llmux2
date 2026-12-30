# reliability

## Purpose

Failure handling: failover, cooldowns, context limits, availability, and
deployment behavior under load.

## Requirements

### Requirement: Failover on limit and failure

The gateway SHALL detect 429, quota exhaustion, and upstream failures and
retry the request on the next eligible deployment. When the inbound body is
disk-spooled, each new deployment candidate SHALL materialize a fresh replay
copy from immutable request-side storage; a candidate's copy SHALL NOT be
retained for the rest of the request or used after a response commits.

#### Scenario: 429 triggers failover

WHEN a deployment answers 429
THEN the request is retried on the next eligible deployment without surfacing
the error to the client.

#### Scenario: An explicitly missing upstream model or an Anthropic HTTP 408 triggers failover

WHEN a deployment returns HTTP 400 or 404 with the explicit upstream error
code `model_not_found`, an OpenAI-compatible non-streaming success status
contains that explicit error instead of a completion, or the Anthropic adapter
receives HTTP 408
THEN the gateway SHALL try the next eligible deployment within the existing
attempt and time budgets, before committing a response. An upstream 400 or 404
SHALL remain terminal only when it describes the request itself; the 404
without the code `model_not_found` and the other provider-side 4xx that refuse
only the leg move to the next eligible deployment, as the next scenario
describes.

#### Scenario: A provider-side 4xx refuses the leg, not the request

WHEN an OpenAI-compatible deployment answers HTTP 422, or HTTP 404 without the
explicit error code `model_not_found`, or (on a host with a documented
error-code table) HTTP 400 with no code that table lists
THEN the gateway SHALL record the refusal as `provider_rejected`, try the
next eligible deployment within the existing budgets, and park nothing. WHEN
every eligible deployment refuses, the gateway SHALL return the last
refusal's status and body. A documented request-level 400 code
(`invalid_request_error`, `InvalidParameter`, ...) and every 400 from a host
without a table SHALL remain terminal, because the buyer's request itself is
what those describe.

### Requirement: Same-deployment repair of a deprecated parameter

The gateway SHALL let a provider adapter repair a rejected request body and
resend it to the same deployment before any response is committed, at most three
times per attempt. The Anthropic adapter uses this to drop a `temperature`,
`top_p` or `top_k` that the upstream reports as deprecated for the model.

#### Scenario: Repair stays on the deployment

WHEN a repaired request is sent
THEN it targets the same deployment and counts as one HTTP attempt toward routing limits.

### Requirement: Stream commitment

The gateway SHALL commit a streaming response only on a frame that carries
content, a tool call, a finish reason, or usage, or on `[DONE]`. An
OpenAI-compatible keepalive (`choices` empty, and none of those fields) SHALL
NOT commit. Keepalives before that frame are dropped; keepalives after it are
forwarded. The wait for a committing frame is bounded by the existing request
and deployment timeouts.

An OpenAI-compatible assistant-role preamble without content, tool calls,
finish reason, usage or other output SHALL NOT commit. The first such preamble
is held until commitment and then sent before the committing frame. If the
attempt fails before commitment, its preamble is discarded.

Once a streaming response has been committed, the gateway
SHALL NOT retry that request on another deployment.

#### Scenario: Keepalives then content

WHEN an OpenAI-compatible stream sends keepalive chunks and then a content chunk
THEN the client receives the content chunk and any later keepalive, and does not
receive the keepalives that preceded the first committing frame.

#### Scenario: Mid-stream failure surfaces

WHEN the upstream fails after content events were already forwarded
THEN the error is surfaced to the client instead of restarting elsewhere.

#### Scenario: An error frame before commit fails over

WHEN an OpenAI-compatible upstream answers HTTP 200 `text/event-stream` and,
before any committing frame, sends an SSE data frame whose JSON has an `error`
object and no non-empty `choices`
THEN the gateway classifies that frame the same way as a non-streaming embedded
error (a 429 payload is rate limited, including a `Retry-After` hint from the
response headers; a quota marker is quota exhausted; a payload
with an overload marker and no explicit status is rate limited; an explicit
client status stays terminal; otherwise it is a server error) and tries the
next eligible deployment within the attempt budget. The failing deployment
receives the same cooldown as a non-stream error of that class. If every deployment fails that
way, the client receives the classified error, not an empty 200 stream.

### Requirement: Cooldowns

The gateway SHALL cool down a deployment after rate-limit or quota errors —
including ones that arrive after a stream has started — and skip it while it
cools down. Rate-limit hints and local backoffs stay capped by
`cooldown.max_ms`, except that an owned subscription's credential-wide
`Retry-After` is honored up to `cooldown.quota_max_ms` like a quota reset.
A provider-reported quota reset is authoritative instead:
it SHALL be honored up to `cooldown.quota_max_ms` (default 32 days, always at
least `max_ms`), so a real reset horizon is not silently shortened to the
backoff cap. An unhinted quota exhaustion keeps the estimate cap, and a reset
reported by rate-limit headers uses the same quota cap.

A deployment-scoped quota refusal stays local to the configured deployment row
unless the provider adapter marks its quota signal as naming one upstream model
(`deployment_quota_parks_supply_unit`, default false). When it does, the park
belongs to the exact upstream supply unit — provider, credential, static
headers, base URL and upstream model — so every configured alias of that unit
is skipped for the same cooldown, including aliases whose local `quota` or
`shared_quota` bindings differ. Sibling upstream models, other credentials and
other endpoints stay eligible, and a `*` catch-all row keeps the route-local
cooldown because it names no single unit.

#### Scenario: A deployment quota park covers every alias of one supply unit

WHEN one leg reports deployment-scoped quota exhaustion and its adapter marks
that signal as supply-scoped, and a second configured alias of the same
provider, credential, static headers, base URL and upstream model differs only
in its local quota binding
THEN both are skipped until the park ends and the second alias makes no
upstream call, a leg on a sibling upstream model keeps serving, and the local
limit windows of the leg that answered still apply as before.

#### Scenario: A Cloudflare daily quota cools until UTC midnight

WHEN a 429 body carries Cloudflare Workers AI's daily-quota signature — an
`errors[]` entry with code 4006 or 3036, or the "daily free allocation"
phrasing —
THEN the gateway treats it as credential quota exhaustion with an explicit
reset at the next 00:00 UTC, not as a transient rate limit. Other `errors[]`
codes (for example a capacity 429) keep the rate-limit path.

#### Scenario: A monthly quota resets on the first of the next month

WHEN a quota-exhausted error says the monthly quota is exceeded
THEN the credential cools until the first day of the next month at 00:00 UTC,
bounded only by `quota_max_ms`.

#### Scenario: A reset beyond the quota cap is clamped there

WHEN a provider reports a quota reset farther out than `cooldown.quota_max_ms`
THEN the cooldown ends at `quota_max_ms` rather than `max_ms` or the raw reset.

#### Scenario: Post-stream 429 cools down

WHEN a stream ends with a rate-limit error
THEN the deployment is skipped for new requests until its cooldown ends.

#### Scenario: A committed stream reports credential quota exhaustion

WHEN a committed stream ends with credential quota exhaustion
THEN the gateway surfaces the stream error without replay and applies the
same credential-wide cooldown as for a pre-commit quota error.

#### Scenario: Gemini reports an explicit quota violation

WHEN a Gemini 429 contains a daily `google.rpc.QuotaFailure` violation
THEN the gateway treats it as credential quota exhaustion rather than
deployment throttling. A positive `google.rpc.RetryInfo.retryDelay` takes
precedence over generic retry headers. Invalid or zero delays fall back to
other hints or local backoff.

#### Scenario: Anthropic exposes an exhausted rate-limit window

WHEN Anthropic reports zero remaining requests, total tokens, input tokens,
or output tokens with a future RFC3339 reset
THEN the gateway proactively skips that deployment until the applicable
reset. On a 429, a positive `Retry-After` takes precedence; otherwise the
latest future reset for an exhausted or unreported window is used. Invalid
or stale resets are ignored, and resets are subject to the configured
quota-reset cap (`cooldown.quota_max_ms`).

#### Scenario: Anthropic rejects an account with insufficient credit

WHEN Anthropic returns an HTTP 400 `invalid_request_error` beginning with
`Your credit balance is too low to access the Anthropic API.`
THEN the gateway treats it as credential quota exhaustion without an
upstream reset hint. It applies the existing cooldown to deployments sharing
the credential and tries the next eligible deployment if quota fallback is
enabled. Other HTTP 400s retain their existing behavior.

### Requirement: Automatic park of a repeatedly failing free leg

The gateway SHALL count consecutive upstream 5xx answers on each free or
included-capacity leg. A success or any non-5xx outcome resets the count.
When the count reaches the automatic-park threshold, the leg SHALL park for
the configured free-5xx park interval and the runtime leg state file SHALL
carry the same timed park. A billed or owned-subscription leg keeps ordinary
failover and cooldown behavior without this automatic park.

The gateway SHALL count, the same way and on its own consecutive count, the
answers in which a free or included-capacity leg's upstream says it does not
know the model: a plain HTTP 404 without the provider's explicit
`model_not_found` code (the classifier's `provider_rejected`). A success,
a 422, a 5xx, or any other outcome resets that count. An answer the provider
states is `model_not_found`, and an HTTP 410, keep the permanent `gone` park
and SHALL NOT be counted here: the two parks must not raise, shorten, or
stand in for each other. A catch-all leg (`upstream_model = "*"`) SHALL NOT
be parked by this count, because one unservable model is not proof that a
leg serving many models is dead. When the count reaches its own threshold the
leg SHALL park for the configured missing-model park interval, in its own
in-memory slot, and the runtime leg state file SHALL carry the same timed
park as a reasonless row the way the automatic 5xx park is written, so a
build that does not know the reason reads the same park until the same
instant.

A reload or catalog-driven routing rebuild is not an upstream outcome, so it
SHALL NOT reset the count. The replacement executor SHALL carry the count
onto the same leg only when the leg id and upstream account still match
(credential, account identity, static headers, provider, base endpoint,
upstream model, and automatic-park billing class); a leg whose account,
endpoint, upstream model, or automatic-park billing class changed starts
fresh. An upstream outcome from a request already in flight through the
rebuild is newer than the rebuild and SHALL apply to the carried count. When
that outcome reaches the automatic-park threshold, the timed park SHALL apply
to the replacement executor as well. Only the consecutive-5xx and missing-model
counts, those automatic parks, and the credential's live auth park SHALL carry
this way;
budget-guard and free-ledger parks SHALL stay with the generation that
measured them, so a rebuilt free ledger enforces the
slot its own routing reads and a guard removed from the new config cannot keep
the replacement executor closed.

Once the automatic park's row commits, the runtime leg state file owns that
park: dropping the row is the manual recovery, whether the file is applied by
the next poll or read again on reload, and the in-memory carry SHALL NOT
recreate it. A threshold crossing whose row is still queued or otherwise
unwritten when routing rebuilds SHALL still apply to the replacement executor;
a row whose write never committed SHALL NOT be treated as manually removed.
A poll or reload release decision and its write SHALL apply to the same
automatic-park outcome version: a threshold crossing registered or published
after that decision is newer input and SHALL NOT be overwritten as part of
the older recovery. Once the row has committed, the file is the authority:
a reasonless row is the automatic park itself, so the shared in-memory park
SHALL converge to the row's end — an operator shortening it is a partial
recovery — rather than being cleared while the row is present, which would
release a serving replacement before it applies the file. Any other parked
row — a legacy auth row or a longer manual park — can carry the automatic
outcome merged under its own reason and later end, since the file merge
rule keeps the longer park's reason. While such a row is present the shared
park SHALL NOT be cleared, and it SHALL converge down toward the row's end
without ever rising: the end may be longer because of the other cause,
which the file slot already covers, so an operator shortening the merged
row below the automatic deadline is a partial recovery. Only the absence of
a previously committed row, or a row no longer parked, is the full manual
recovery.

The automatic-5xx channel is handed off through one runtime leg state file:
the streak's park commits there, and that file's rows own its recovery. A
reload pointing at a different state file SHALL NOT inherit the carried
streak or park — none of the first file's rows committed there, so the
carried park could be neither owned nor released; the replacement starts the
channel fresh. Both generations having no state file is the memory-only
channel the carry exists for.

#### Scenario: Rebuild preserves a free leg's failure streak

WHEN a free leg answers consecutive upstream 5xx below the automatic-park
threshold, routing is rebuilt without an intervening upstream outcome, and
the same leg then answers enough further consecutive 5xx to reach the
threshold
THEN it parks for the free-5xx park interval instead of restarting the count
at the rebuild.

#### Scenario: Late success resets a carried failure streak

WHEN a free leg answers consecutive upstream 5xx below the automatic-park
threshold, routing is rebuilt while another request on that leg is in flight,
and that in-flight request then succeeds on the prior routing generation
THEN the carried count resets before any later upstream 5xx.

#### Scenario: Automatic-park billing class changes start fresh

WHEN a leg changes between a billed class and a free or included-capacity
class across a routing rebuild
THEN the replacement leg starts a fresh consecutive-5xx count.

#### Scenario: Late threshold failure parks the replacement leg

WHEN a free leg answers consecutive upstream 5xx below the automatic-park
threshold, routing is rebuilt while another request on that leg is in flight,
and that in-flight request then answers the threshold-crossing 5xx on the
prior routing generation
THEN the replacement leg parks for the configured free-5xx park interval.

#### Scenario: Dropping a committed automatic park recovers the leg

WHEN an automatic free-leg 5xx park has committed to the runtime leg state
file, that row is dropped, and the file is applied or read again on reload
THEN the leg recovers instead of the prior executor's in-memory park being
copied onto the replacement.

#### Scenario: A newer threshold failure survives a release in progress

WHEN a committed automatic-park row has been dropped, a poll or reload has
already decided that the older park may be released, and a request already in
flight then reaches the automatic-park threshold before that release clears
memory
THEN the newer threshold park survives and the release clears only the older
park version it decided on.

#### Scenario: A retired generation's poll cannot unpark the replacement

WHEN a reload has published a replacement executor, a threshold-crossing 5xx
on that replacement has committed its automatic-park row, and a poll captured
on the retired executor then applies the same file
THEN the retired executor may apply the row to its own file park slot but
SHALL NOT clear the shared automatic park used by the serving replacement.


#### Scenario: A shortened committed cooldown ends the park at its new end

WHEN an automatic park's reasonless row has committed, the operator shortens
its end in the runtime leg state file, and a poll or reload then applies the
file
THEN the shared automatic park converges to the row's new end, so the leg
recovers at the shortened end even though the original end has not passed.


#### Scenario: A merged manual row cannot unpark the replacement

WHEN an automatic park's outcome has merged on disk into a longer manual
park row of another reason, and a poll captured on a retired executor then
applies that file
THEN the retired executor may apply the row to its own file park slot but
SHALL NOT clear the shared automatic park used by the serving replacement.

#### Scenario: A reload pointing at a new state file starts fresh

WHEN a free leg's automatic 5xx park has committed to one runtime leg state
file and routing is rebuilt pointing at a different state file
THEN the replacement executor starts a fresh consecutive-5xx count with no
carried park, because the new file can neither own nor release the first
file's outcome.

#### Scenario: An unwritten threshold failure still carries across a rebuild

WHEN a free leg reaches the automatic-park threshold but its state-file row
has not committed when routing is rebuilt
THEN the replacement leg parks without waiting for another failure streak,
and the state file takes over the park once the row commits.

#### Scenario: Budget parks do not ride the failure-streak carry

WHEN a budget guard or free ledger parks a free leg, routing is rebuilt, and
the replacement config no longer republishes that park
THEN the replacement leg starts without it while the automatic 5xx streak and
its own park still carry.

#### Scenario: Repeated missing-model refusals park a free leg

WHEN a free or included-capacity, non-catch-all leg answers the
missing-model threshold in consecutive plain HTTP 404 refusals without an
intervening success
THEN it parks for the configured missing-model park interval, leaves the
candidate set at once, and its reasonless timed row is written to the runtime
leg state file.

#### Scenario: One missing-model refusal or a success in between parks nothing

WHEN a free leg answers one plain HTTP 404 refusal, or reaches fewer than the
threshold and then succeeds
THEN it stays a candidate and no park row is written.

#### Scenario: A refused request shape, a billed leg, and a catch-all are not parked

WHEN a leg answers consecutive 422 refusals, or a billed leg answers
consecutive missing-model 404 refusals, or a catch-all leg answers them
THEN no missing-model park is written and no slot is closed by that count.

#### Scenario: A missing-model park ends by itself

WHEN a missing-model park's end passes with no operator action
THEN the leg is a candidate again and takes the next request, and a success
resets the count for a fresh streak.

#### Scenario: Dropping a committed missing-model park recovers the leg

WHEN a missing-model park has committed to the runtime leg state file, that
row is dropped, and the file is applied
THEN the leg is a candidate again without waiting for the park's end.

### Requirement: Unprovisioned deployments park until reload

When the provider reports that the credential's plan does not provision API
access for a deployment (for example a "no API allowance" error or a
`no_api_allowance` code), the gateway SHALL park that deployment until the
config reloads. Retrying it can never succeed, so it gets no cooldown and is
never re-probed; the credential itself is not disabled, and sibling
deployments on the same credential — including ones sharing its cooldown
bucket on a different route — stay eligible. The parked state SHALL be a
distinct failure class and skip reason in deployment stats and request logs
(`not_provisioned`), not a transient candidate failure, and SHALL count as
disabled in ops alerting.

#### Scenario: Missing allowance parks only that leg

WHEN a deployment answers that the plan has no API allowance
THEN the gateway marks it not-provisioned, later requests skip it without
consuming an attempt, and the credential's other deployments keep serving.

#### Scenario: Credential-scope cooling is distinguishable

WHEN an operator reads deployment stats during a credential-shared quota
cooldown
THEN each cooled deployment reports `cooldown_scope: "credential"`,
distinguishing the shared reset from a per-deployment backoff, and a parked
deployment reports `not_provisioned: true`.

### Requirement: Runtime leg state file

The gateway SHALL read one runtime leg state file (`llmux-leg-state.toml`
next to the active config, or `server.leg_state_path` when set) at startup
and again on every `/admin/reload`. A `[[leg]]` row with `state = "parked"`
SHALL park that deployment until its `parked_until`, or until its recovery
signal when `parked_until` is omitted; a park in this file is the same park
the budget guard sets, so routing, `deployment_available` and the retry
hint SHALL agree on it. The state file is the source of truth for runtime
parks; a deployment's config `expires_at` remains a compatible input that
closes the leg on its own. A `[[leg]]` row's `free_until` SHALL be the
free offer's end for a deployment the config marks `billing = "free"` when
the config states no `free_until`; it SHALL NOT expire a billed or
included-capacity deployment. The config's own `free_until` wins when
present, and `expires_at` still bounds the leg at the earlier instant. An
unknown key in the file (a key this version
does not read, in a `[[leg]]` row, a `[[ledger]]` row or at the top level)
SHALL be ignored with every known key of that row keeping its value, and
SHALL be reported in one warning per row that names the key and the row id
(the file, for a top-level key), once at startup and once per
`/admin/reload`. A malformed file (a TOML syntax error, or a known key whose
value does not parse) SHALL refuse the reload instead of loading as "no
park".
The file SHALL never enable a deployment the config disables: a recovery
row for a config-disabled credential or an expired deployment leaves it
closed. `state = "candidate"` rows SHALL NOT park or adopt anything; they
record a free-correction candidate (`reason = "correction_to_free"`) or a
new free variant outside the allowed substitution range (`reason =
"out_of_substitution_range"`) so a later, reviewed step can act on them.
`[[ledger]]` rows SHALL carry the free-limit ledger shape (`id`, `cap`,
`unit`, `reset`, `free_until`, `used`) that the free-limit ledger reads.
A `[[leg]]` row MAY carry `upstream_model`, the model id the deployment
sends under when it differs from the row's `id` (a deployment id); a file
without it SHALL load unchanged.
A `[[auth]]` row is the credential-auth park: a deployment the gateway
stops routing while the credential's key is refused. It SHALL be written
in the separate `[[auth]]` table, with `id` (the deployment id),
`observed_at`, and the optional `credential` (the credential whose key was
refused), `upstream_model` and `parked_until`. An absent `parked_until`
is a park until its recovery signal, and the recovery signal is the row's
removal. A `[[auth]]` row SHALL record `rechecks`, the number of its park
windows that lapsed and were refused again, and an absent key SHALL mean
zero. A refusal observed inside the row's open window SHALL repeat the
park and SHALL NOT count a renewal; a refusal observed after that window
ended SHALL count one renewal, because the credential was tried again
after its park and refused again. At two renewals the gateway SHALL write
the row with no `parked_until`, so the park stops ending by time and waits
for its recovery signal, and a later refusal SHALL NOT put an end back on
it. The count SHALL survive a rewrite, a poll and a reload; a row written
without the key SHALL load as zero. The instant a refusal is observed
SHALL be the instant its upstream answer arrived, not the instant the
blocking writer reached the file: a row the queue holds past the end of
the window it belongs to SHALL be merged as the refusal that was observed
inside it, and the park's deadline SHALL be derived from that same
instant. A successful request on the credential's key SHALL clear the
credential's auth park and its renewal count, because the key works and
the windows an earlier refusal opened are stale; the clear SHALL be
decided at that success's instant, so a refusal observed after it SHALL
park as a first window. An admin clear of a credential's auth rows SHALL
take effect at the instant it is decided: a refusal decided before the
clear SHALL neither write its row nor publish its park, even while the
clear's removal still waits in the writer, because that removal deletes
the row and the published park would outlast it. An auth park decided by a
request already in flight through a routing rebuild SHALL close the
replacement executor when the leg id, the credential and the state file are
unchanged: the live auth slot SHALL be shared across those generations
rather than rebuilt, so a commit the retired generation makes is seen by
the serving one. The file SHALL remain the authority over that shared slot:
an apply that finds no row and no write still queued SHALL release it, and
one that finds the row SHALL keep the row's end.
An absent `credential` is a fail-closed
wildcard: the row parks that deployment whatever credential it now runs,
so the admin re-enable of a credential (the clear that names it) SHALL NOT
remove it, and deleting the row is the only recovery. A row that names a
credential SHALL park nothing on a leg that now runs another credential:
a refused key does not follow a redeploy that installed a different one.
The merge that records a refusal SHALL scope the history the same way: a
deployment may be given another credential without a code change, so when
the row the file holds names a credential and the failure names a different
one, the gateway SHALL write the failure's row as that credential's first
window, with no inherited renewal count and its own end, and SHALL NOT carry
over an absent `parked_until`. A row without a credential SHALL be merged as
before, because it parks that deployment whatever it runs.
Two `[[auth]]` rows with one `id` SHALL refuse the file, as two `[[leg]]`
rows with one id do.
An auth park occupies the leg's auth slot and not its own park row: the
write that records the row SHALL apply the end its merge produced to that
slot, so a row with no end closes the running leg when it is written and
does not wait for a poll. An `[[auth]]` row's removal SHALL release only the
auth park and SHALL leave
a cooldown, a spent-balance park or an operator park of the same leg in
force, and an auth park SHALL NOT replace or shorten those rows' end. A
`[[leg]]` row with `reason = "auth"` SHALL be read as the older spelling of
the same park, for a file written before the `[[auth]]` table; when both
name the leg, the later end SHALL win. An unknown key in a `[[auth]]` row
SHALL be ignored like any other, with one warning naming the key and the
row id.
`[[auth]]` is a top-level table an older build does not read, so a
rollback SHALL NOT fail on it: that build ignores it as an unknown key with
one warning, keeps every `[[leg]]` and `[[ledger]]` row, and loads. The
rollback applies no auth park from that table (a refused credential can
route again until the older build writes its own `[[leg]]` row, or until
the newer build reads the file again), and its next write of any park row
SHALL rewrite the file from the model it knows, which drops the `[[auth]]`
rows it could not read. Rollback therefore loses the auth parks; it does
not refuse to start.

When an upstream answers a spent-balance 402 (one the gateway classifies as
`balance_402`, not a subscription-only answer), the gateway SHALL record it
in the leg state file: a `parked` row with `reason = "balance_402"` for
that deployment, carrying `upstream_model` and a `parked_until` no earlier
than the park the gateway applied or the end already in the file. The file
SHALL be written atomically and SHALL keep its other rows; a file that
cannot be read or written SHALL NOT fail the request. A 402 that mentions a
subscription SHALL NOT write such a row. When the resolved file does not
exist yet, the gateway SHALL create it with that row; rows already in the
file SHALL be kept, and a row with the same id SHALL be replaced. A file
that does not parse SHALL NOT be written over. A park row whose write
fails SHALL be written once more before it is given up, and a row given
up SHALL be named in one stderr line with the reason and the error. A
retried write SHALL keep its place in the writer's order: a clear
submitted before a later auth row is written before that row, so a retry
cannot erase a refusal the clear never saw.
When an upstream answer says the model itself is gone (an HTTP 410, or a
body the provider marks `model_not_found`), the gateway SHALL treat the
leg as incompatible with the model and SHALL fail the request over
instead of ending it. For a deployment billed `free` or `included` whose
configured `upstream_model` is not the catch-all `*`, the gateway SHALL
also record it in the leg state file: a `parked` row with
`reason = "gone"`, the attempt's `upstream_model` and no `parked_until`,
so only a later catalog relist or an operator removing the row makes it a
candidate again. The runtime park SHALL be held in the slot a leg state
file poll clears, not the budget guard's, so that relist revives the leg
with no restart and no reload. A billed deployment SHALL NOT be parked
this way, and a catch-all deployment SHALL NOT be parked by one model's
end.

#### Scenario: A dead model's free leg leaves the candidate set

WHEN a free deployment answers HTTP 410 for a model that has reached its
end of life
THEN the request fails over to the next candidate, and the leg state file
gains one `parked` row with `reason = "gone"`, that `upstream_model` and
no `parked_until`; a billed deployment in the same position fails over and
writes no row, and a catch-all deployment is not parked.

#### Scenario: A relist revives a leg parked because its model is gone

WHEN the catalog relist no longer lists the retired model, so its row
leaves the leg state file
THEN the next poll makes the leg active and a candidate again, with no
restart and no reload.

#### Scenario: A spent balance is recorded in the leg state file

WHEN a deployment's upstream answers a spent-balance 402
and the config resolves a leg state file
THEN the file gains one `parked` row with `reason = "balance_402"` for that
deployment id, its `upstream_model`, and the park end as `parked_until`.

#### Scenario: No leg state file yet

WHEN the resolved leg state file does not exist
THEN a spent-balance 402 creates it holding the one `balance_402` row.

#### Scenario: A subscription-only 402 records nothing

WHEN the 402 error text mentions a subscription
THEN the leg is cooled like any quota exhaustion and the leg state file is
left as it was.

#### Scenario: A parked leg is skipped after reload

WHEN the state file marks a deployment `parked` and `/admin/reload` runs
THEN requests for its model are routed to another deployment and
`budget_parked_until` reports the park, with no redeploy.

#### Scenario: A recovery row revives the leg

WHEN the parked row is removed and `/admin/reload` runs
THEN the deployment is selected again.

#### Scenario: An unknown key is ignored and reported

WHEN the file contains a key this version does not read
THEN the file loads with every known key unchanged, the park or recovery in
that row applies, and one warning names the key and the row id.

#### Scenario: A malformed file cannot un-park a leg

WHEN the file has a TOML syntax error, or a known key whose value does not
parse
THEN the reload is rejected with `invalid_leg_state` and routing keeps the
previously loaded state.

#### Scenario: Config-disabled legs stay disabled

WHEN the config disables a credential or expires a deployment and the state
file has no park for it
THEN the deployment is not selected after reload.

#### Scenario: A credentialless auth row is fail-closed

WHEN a `[[auth]]` row names a deployment and no credential
THEN that deployment is not selected whatever credential it now runs, and
an admin re-enable of a named credential does not remove the row.

#### Scenario: An auth park is scoped to the credential it names

WHEN a `[[auth]]` row names credential `old-key` and the deployment now
runs credential `current-key`
THEN the deployment is selected, because its own key was never refused.

#### Scenario: A replaced credential starts its own window

WHEN the `[[auth]]` row in the file names the deployment's previous
credential, with renewals or with no `parked_until`, and a failure names the
credential the deployment runs now
THEN the row written names the new credential, counts no renewals and keeps
its own end, so the new key is parked for one window and not until removal.

#### Scenario: A refusal inside the open window repeats the park

WHEN a credential is refused while its `[[auth]]` row's `parked_until` is
still in the future
THEN the park end does not move earlier and the row's `rechecks` does not
change.

#### Scenario: A credential refused after its park lapsed stops ending by time

WHEN an `[[auth]]` row's `parked_until` has passed, the credential is
refused again after it, and that was the row's second such renewal
THEN the row is written with no `parked_until`, the leg stays parked
across polls and reloads, and only the row's removal recovers it.

#### Scenario: Auth and leg parks of one leg are independent

WHEN an `[[auth]]` row and a cooldown row name one deployment and the auth
row is removed
THEN the deployment stays parked until the cooldown's end.

#### Scenario: A rollback reads a file with auth rows

WHEN a build that does not read the `[[auth]]` table loads the file
THEN it loads it, warns once about the unknown top-level key, applies the
`[[leg]]` and `[[ledger]]` rows, applies no auth park, and does not refuse
to start.

### Requirement: Rate-limit avoidance

The gateway SHALL reduce 429s proactively: secure additional paths, pace
requests, and pre-empt deployments before their limits hit, rather than only
reacting to errors.

#### Scenario: Client retry timing on a synthesized 429

WHEN the gateway cannot route a request and synthesizes a 429
THEN it reports the earliest compatible deployment's known wait as a
rounded-up `Retry-After` in seconds. Zero means a compatible deployment is
ready now; when no wait can be determined the header is omitted. The gateway
does not forward raw upstream account limit headers.

#### Scenario: Pre-empt before the cap

WHEN a deployment's remaining limit approaches zero
THEN new requests are routed elsewhere before a 429 occurs.

#### Scenario: Observed request budget is spent locally

WHEN a successful response reports `remaining` requests together with a reset
THEN the gateway records that window for the upstream route (provider,
credential, static headers, base URL and upstream model — shared by
deployments that differ only in configured quota bindings; differing static
headers keep budgets apart because they can select an account or an
organization, while cooldowns and concurrency limits stay shared across
header-only variants as before), counts each later upstream send it admits
on that route against it,
and skips the deployment with skip reason `observed_quota` once the
admissions reach the reported remaining count, until the reported reset
AND the next report replaces the local count, an observation without a reset
is not treated as a window, and the window is learned only from buyer
responses — never from a request sent to measure quota.
AND a catch-all deployment (upstream model `*`) records no such window,
because it forwards many upstream models with separate budgets.

#### Scenario: Quota exhaustion with a reset is an empty observed window

WHEN a quota exhaustion carries an explicit reset
THEN the route's observed window records zero remaining until that reset,
with an error source, alongside the existing credential cooldown; the leg is
parked, not removed.

### Requirement: Context-length rejection

On context overflow the gateway SHALL NOT fall back to a different or
larger-context model; it SHALL return a clear OpenAI-shaped 400
`context_length_exceeded` before calling upstream, using a pre-send token
estimate against the deployment's context size.

#### Scenario: Native Anthropic attachments

WHEN a native Messages request contains a base64 image or document, including in
tool result content
THEN the context estimate excludes the encoded attachment data but counts
surrounding text.

#### Scenario: Opt-in truncation

WHEN the caller opts into middle-out truncation
THEN the gateway keeps the system message and latest turns, drops middle
content, and reports the dropped count in a response header. Rejection stays
the default.

### Requirement: Always available

The gateway SHALL be designed to not go down: patches deploy with zero
downtime and no single failure takes the service offline.

#### Scenario: Zero-downtime patch

WHEN a new build is deployed
THEN in-flight requests finish and new requests keep being served without an
outage window.

#### Scenario: One credential cannot sign in

WHEN a dynamic credential's remote sign-in is refused at start
THEN the gateway still starts and serves its other legs, and that
credential's legs fail over as unavailable; the detail is the `providers`
capability's "Dynamic credential sign-in isolation" requirement.

### Requirement: Stability under load

The gateway SHALL stay stable under high request volume with minimal
overhead per request.

#### Scenario: Sustained high RPS

WHEN request volume stays high for an extended period
THEN latency and error rates stay within target without resource exhaustion.

### Requirement: Explicit request-path state machine

The attempt loop SHALL be driven by the pure transition function
`machine::State::step`, with phases `Select`, `Admit`, `Build`, `Gate`, `Send`,
`Refresh`, and `Done`. The following invariants SHALL hold and are model-checked
in `tla/` (names in parentheses):

- A retry never starts after a response was committed (`NoReplayAfterCommit`,
  `NoRetryAfterCommit`).
- Attempts never exceed `routing.max_attempts` and no attempt starts after the
  request deadline (`AttemptsBounded`, `NoAttemptAfterDeadline`).
- A permit is released on every terminal path: failure, exhaustion, stream end,
  idle timeout, mid-stream error, and client disconnect (`PermitReleasedOnExhaust`,
  `PermitReleasedWhenClosed`).
- A deployment in cooldown is not selected before `cooldown_until`
  (`NoSelectInCooldown`).
- During a slot handoff at least one slot accepts connections and a draining
  slot accepts none (`AlwaysOneAccepting`, `DrainingNotAccepting`).

#### Scenario: Transition table

WHEN `max_attempts` is reached in `Select` or `Admit`
THEN `step` returns `StopGroups` and no further attempt starts.

#### Scenario: Attempt cap applies across a refresh

WHEN the send that used the last allowed attempt is refused for a stale
client version or a refreshable credential error, and the refresh that
follows succeeds
THEN `step` returns `StopGroups` from `Refresh` instead of `Build` or
`Admit`, and the upstream is not called a second time.

### Requirement: Request-log error summaries are key-free

The request log's summary of an upstream error body SHALL mask every secret
value of the credential the request was sent with. A header credential sent
as `<scheme> <token>` (for example `Authorization: Bearer <key>`) SHALL have
both the whole header value and the bare token treated as secrets, so an
upstream that echoes the key without its scheme in a 400 or 500 body does
not place it in the log in plain text, also when the body carries the key
with JSON string escapes (`\\`, `\"`, `\n`, `\uXXXX` in either hex case),
whether the body is JSON or not, so a backslash the credential holds is
masked as a literal character too.
A body carrying no secret SHALL be
summarised unchanged.

The redaction SHALL use the credential material the gateway built the sent
request with, kept with the attempt until its leg is recorded, and SHALL NOT
re-read the credential source when the summary is written. A credential
that expires or rotates between the send and the response must not change
what is masked.

The secrets SHALL also include every sensitive header value on the request
that was sent: a deployment with no credential (`auth = "none"`) MAY carry
its key as a static `Authorization` or key header, and the config loader
marks every deployment header value sensitive. The gateway SHALL read these
values from the built request rather than from the config, so an adapter
that adds or overwrites a header is still covered, and the leg recorded
when a rejected send is repaired and resent SHALL be masked the same way.
It SHALL mask the values of the deployment's static credential headers
(`Authorization`, `api-key`, `x-api-key`).

#### Scenario: Key sent as a deployment header

WHEN a deployment with `auth = "none"` carries `Authorization: Bearer <key>`
in its static headers and the upstream's error body echoes `<key>`
THEN the logged `error_summary` contains `<masked>` in its place and no
copy of the key, both for a leg that fails outright and for the rejected
leg of a repaired and resent attempt.

#### Scenario: Bare key echoed without its scheme

WHEN a leg's credential is a preformatted `Bearer <key>` header and the
upstream's error body contains only `<key>`
THEN the logged `body_head` and `error.code`/`error.type` contain
`<masked>` in its place and no copy of the key.

#### Scenario: Credential rotates or expires after the send

WHEN a request is sent with a credential and that credential then rotates
to a new token or becomes unreadable before the upstream's error body is
summarised
THEN the logged `error_summary` masks the token that was sent, exactly as
it would have at the moment of the send, and the same holds for the leg
recorded when a rejected send is repaired and resent.
