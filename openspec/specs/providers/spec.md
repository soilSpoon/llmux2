# providers

## Purpose

Which upstream providers llmux2 serves and how they are authenticated.

## Requirements

### Requirement: Unified provider management

The gateway SHALL manage multiple LLM providers behind a single API, each as a
configured deployment with its own credential source.

#### Scenario: Mixed credential types

WHEN two deployments use OAuth (refreshable) and static API keys respectively
THEN both are usable through the same gateway configuration.

#### Scenario: A running OAuth credential shares a rotating refresh token file

WHEN another gateway replaces a file-backed OAuth refresh token
THEN the next refresh SHALL use the changed token from disk. Gateways sharing
the file SHALL serialize the read, refresh and atomic write with an advisory
lock when available. If the issuer rejects the refresh grant while the file
changes again, the gateway SHALL retry once with the changed token within the
same refresh timeout. Grant timeouts on an adopted token SHALL NOT disable the
credential, even across refreshes, until the token succeeds or is definitively
rejected. A file that has not changed SHALL NOT supersede an in-memory rotation
that could not be persisted. Using a changed token SHALL NOT claim it: the
source SHALL record, under the same lock, which token each rotation replaced in
a sidecar beside the file that holds fingerprints only, and a changed token
SHALL join the source's account lineage only when those recorded edges walk
back to a token it already owns. A token with no such chain (a sign-in that
replaced the file) SHALL NOT join it. The sidecar SHALL be created only where
nothing exists or where the file already holds this gateway's own edge list, and
SHALL NOT replace any other file at that path, because another credential can
name it as its secret. A rotation that echoes the token it was given SHALL
record no edge, and a sidecar the gateway cannot write SHALL NOT prevent the
rotated token from being stored. The token and its sidecar SHALL be read within
the same refresh deadline, so a stalled sidecar cannot outlive the refresh that
holds the token file's lock.

#### Scenario: A shared OAuth token lock remains held at the refresh deadline

WHEN another process holds the shared token lock through the refresh timeout
THEN the gateway SHALL report a timeout without sending an unlocked grant or
disabling the credential for later requests. Time spent waiting for the lock
SHALL NOT reduce the timeout for the subsequent grant exchange. The initial
token-file read SHALL share the lock deadline; a retry read SHALL share the
grant deadline. A read timeout SHALL NOT disable the credential. A credential
source SHALL NOT start another sidecar open or token-file read while its prior
operation of the same kind is still in flight. Reads SHALL ignore token files
larger than 64 KiB.

### Requirement: Dahl account-key rotation

A `dahl` credential SHALL authenticate inference with the current account API
key from its local state file and SHALL refresh that key when upstream rejects
it as invalid. Refresh SHALL sign in with the configured fingerprint, inspect
the account pool and owned key allocation, create a replacement key, allocate
an explicit token budget, persist the replacement state atomically before use,
and only then make the replacement current. Rotation SHALL NOT create quota;
it moves tokens from Dahl's shared account pool. The operator SHALL choose the
budget with `allocation_tokens` or explicitly opt into `allocate_entire_pool`.

The state file SHALL distinguish keys created by llmux (`owned`) from imported
or user-managed keys. Rotation SHALL revoke only an owned previous key, because
Dahl returns its remaining allocation to the shared pool. It SHALL leave
user-managed keys untouched. Fingerprints, API keys, and session cookies SHALL
NOT appear in errors or logs.

#### Scenario: Invalid Dahl key rotates and retries

WHEN Dahl rejects the current key as invalid
THEN the gateway signs in with the fingerprint, creates and allocates a
replacement key, atomically persists it, revokes only the owned previous key,
and retries the same deployment with the new bearer token.

#### Scenario: Empty account pool

WHEN the Dahl account pool and the owned previous key have no tokens available
THEN refresh fails without switching credentials or treating rotation as new
quota.

#### Scenario: Caller cancelled during rotation

WHEN the request that triggered a Dahl refresh is cancelled or hits its
deadline while rotation is in progress
THEN the rotation SHALL continue independently of that request, bounded by
`request_timeout` per account API call, so an allocated replacement is still
persisted and made current. For any credential source, a refresh cut off by
the request deadline SHALL fail that request as a timeout and SHALL NOT
disable the credential; only a refresh that returns failure does.

#### Scenario: Replacement cannot be persisted

WHEN allocation to the replacement fails or does not complete, or the
replacement state cannot be persisted
THEN refresh SHALL revoke the replacement so its allocation returns to the
shared pool, and SHALL fail without switching credentials. A save error after
the state file was already replaced (for example a failed directory fsync)
SHALL count as persisted, so the key the file names is never revoked.

#### Scenario: Crash or shutdown during rotation

WHEN a process stops after creating a replacement but before making it current
THEN the state file SHALL already name it as `pending_key_id` (written before
allocation), and the next rotation SHALL revoke that pending key first so its
allocation returns to the pool. If that revoke fails, refresh SHALL fail
without creating or funding another key, keeping the record for a later retry.

#### Scenario: Gateways sharing one state file

WHEN two gateways or a hot-reloaded source use the same `state_file`
THEN rotations SHALL serialize on an exclusive `<state_file>.lock` file lock and
re-read the state under it; a source whose key is older than the file SHALL
adopt the file's key instead of funding another replacement. If the lock cannot
be taken, refresh SHALL fail before creating or funding any key.

#### Scenario: Late rejection of the previous key

WHEN a 401 for a request sent with the previous key arrives after this source
installed a replacement less than `request_timeout` ago
THEN refresh SHALL keep the fresh replacement, without creating a key, when
Dahl's account key list still shows it active with tokens, or when that
check cannot complete (sign-in or key-list failure); only a successful check
that no longer shows the key SHALL rotate.

#### Scenario: Corrupted state file

WHEN the state file exists but is malformed or names no usable key
THEN the source SHALL fail to start rather than replace a key that may still
hold an owned allocation.

#### Scenario: Old-key cleanup stalls

WHEN revoking the owned previous key stalls or fails after the replacement is
persisted and current
THEN refresh SHALL still succeed; cleanup runs separately and best effort.

### Requirement: Free and usage-limited providers

The gateway SHALL support providers that are free or carry usage limits
(rate limits, periodic quota, expiring quota) alongside paid ones.

#### Scenario: Free-tier provider

WHEN a provider only offers a free tier with a request cap
THEN it is configured as a normal deployment and its limits are tracked like
any other.

### Requirement: Free-only use of mixed providers

A provider that offers free and paid models on one credit balance SHALL serve
the gateway only with its free models. Paid-model legs on such a provider
SHALL be marked billed and SHALL NOT be emitted or enabled without explicit
owner opt-in; a credit balance SHALL NOT by itself make a paid leg eligible.
Each provider's free-model conditions — plan tier, free model list, `:free`
suffixes, quota classes — SHALL be recorded so billing classification stays
accurate per model, not per provider.

#### Scenario: Credit does not unlock paid legs

WHEN a mixed free/paid provider account holds paid credit
THEN only its free models carry deployments, and paid models are never served
on that credit — even when every free leg is exhausted.

### Requirement: Runtime free-catalog discovery

For a provider whose catalog terms permit external free routing and whose
catalog marks those models machine-readably, the gateway SHALL discover
additions and removals at runtime from `[[free_catalogs]]` entries rather than
operator-edited per-model config. Each eligible entry names a `kind` whose
parsing rule is fixed in code (Kilo or OrcaRouter's anonymous free package);
a catalog URL is HTTPS or loopback HTTP and SHALL never be `openrouter.ai` or
its subdomains. The fetcher SHALL fail closed: only a model whose free signal
is explicit in the provider's own metadata (Kilo: an explicit `isFree` true
with no expiry at or before now; OrcaRouter: a `success` answer marking the
package active, an explicit `is_free_tier` true, and a non-empty `free_alias`
other than the package's own rotating `orcarouter/free`) may be registered as
a `billing = "free"` leg, and a missing, ambiguous or unparseable signal SHALL
never register. The last known good discovered set SHALL be persisted beside
the config file and a failed or malformed fetch SHALL leave routing exactly as
it was. Generated names SHALL yield to the written config: a static model or
deployment of the same name wins and the discovered duplicate is skipped. An
`orcarouter_free` entry whose discovered legs would dial the default
`api.orcarouter.ai` gateway SHALL declare a credential: the package read stays
anonymous, but that gateway requires a bearer key for inference, so a
credential-less entry aimed there SHALL fail the config load instead of
registering lanes no buyer can call. The host comparison SHALL normalize case
and a trailing dot, as the openrouter host check already does. An
operator-supplied `base_url` keeps its own auth policy.

The legacy `opencode_zen` kind SHALL remain accepted for config compatibility,
but SHALL NOT be polled or overlaid from cache: OpenCode's zero-price catalog
does not grant external clients free-chat eligibility.

A discovered lane SHALL carry the limits its catalog states, so a catalog edit
can cap or end an offer with no code edit. For OrcaRouter's free package, the
package-level `claim_end` SHALL become the lane's `expires_at` (a positive
epoch second, rendered as RFC 3339): an absent, null or zero value SHALL mean
"no end stated", and a value at or before now, negative, fractional or of a
type the parser does not expect SHALL register nothing rather than keep an
expired lane. A positive per-alias `minute_limit` SHALL become the leg's
`quota.rpm`, and a positive `daily_limit` SHALL become one fixed `requests`
window of 86,400 seconds anchored at the epoch so every reset falls on UTC
midnight, with the default parking level. A zero cap SHALL mean "no cap stated"
and register exactly as an uncapped lane did before, and a negative,
fractional, string, bool or otherwise unreadable cap SHALL skip that entry,
never fall back to unlimited and never invent a zero budget.

#### Scenario: A catalog edit caps a discovered lane

WHEN the free package states `minute_limit` 10 and `daily_limit` 500 for an
alias
THEN the next rebuild registers that lane with `rpm = 10` and one daily
`requests` window of 500 that resets at UTC midnight, with no config edit.

#### Scenario: A catalog end removes a discovered lane

WHEN the free package states a `claim_end` that has passed, or a value the
parser cannot read
THEN that package registers no lanes and routing drops them at the next poll,
instead of keeping a lane the catalog no longer backs.

#### Scenario: A catalog addition appears without a config edit

WHEN a provider catalog gains an explicitly free chat model
THEN within one poll interval the gateway offers it as a free leg under the
catalog's prefix, with no edit of the config file.

#### Scenario: A failed fetch changes nothing

WHEN the catalog endpoint times out, answers non-200, or returns malformed
JSON
THEN the gateway keeps serving exactly the last known good discovered set and
logs the failure.

#### Scenario: A priced model never enters free routing

WHEN a catalog entry carries a positive price, no price, or a non-chat type
THEN it is never registered as a free leg.

#### Scenario: OpenCode free discovery remains inert

WHEN an `opencode_zen` entry or its stale cache contains zero-priced chat
models
THEN the gateway does not poll or register those models, while other eligible
catalog kinds continue to work.

#### Scenario: A credential-less OrcaRouter entry cannot register

WHEN an `orcarouter_free` entry names no `credential` and no `base_url`
override
THEN the config load fails because the default gateway requires a bearer key,
and no anonymous OrcaRouter leg is registered.

### Requirement: OpenCode requests use ordinary gateway identity

An `opencode` deployment SHALL use the OpenAI-compatible Chat Completions
adapter and default to `https://opencode.ai/inference/openai/v1` when
`base_url` is omitted. The adapter SHALL pass configured authentication
normally and SHALL NOT add the public bearer, OpenCode client identity headers,
derived session or project identifiers, or a pinned first-party system prompt.
Caller messages and tools SHALL NOT be replaced by OpenCode-specific rewrites,
and OpenAI-shaped SSE data frames SHALL pass through without reordering,
including fragmented tool calls and the `usage.opencode` billing block.

Provider quota evidence (`FreeUsageLimitError` in any supported envelope, or
HTTP 402/429) SHALL be terminal and SHALL NOT fall back to a billed or
OmniRoute leg for any caller, including an unrestricted key.
For request formats the leg supports, the terminal quota cooldown SHALL
include any leg-local reset-less 402 cooldown or park without changing the
credential cooldown. The gateway SHALL NOT advertise a retry time earlier
than the terminal quota cooldown based on a billed or fallback leg that
the cooldown blocks. A 403 client-gate refusal SHALL be surfaced to the caller
rather than treated as a refreshable credential failure. Image inputs SHALL
fail as a terminal invalid request before any upstream call or fallback
because the OpenCode chat contract does not accept them. This provider-contract
refusal SHALL NOT use per-leg unsupported-conversion fallback; ordinary
conversion incompatibility remains non-terminal for other providers. Client
cancellation SHALL close the upstream response without a compensating request
or immediate replay. A zero-price model listing or an `auth = "none"`
deployment SHALL NOT be treated as proof of external free-tier eligibility.

A static free deployment to `opencode.ai`, or an `opencode` free deployment
using an `/inference/` base path, SHALL be excluded before transmission and
shall not count as free supply. A model whose deployments are only restricted
OpenCode free routes and billed fallbacks SHALL not be listed or routed. If
another eligible route keeps the model routable, a billed fallback SHALL not
silently replace the restricted route; equal-priority affinity SHALL be
computed only across routable candidates. Explicit billed non-fallback
OpenCode routes and other eligible provider routes SHALL remain available.
When a model has configured upgrades, its upgrade-aware free-before-billed
ordering SHALL remain active even if every upgrade deployment is restricted.
Restricted routes and billed fallbacks excluded from routing SHALL also be
excluded from context-limit and retry-recovery candidate calculations.

#### Scenario: An eligible fallback remains available without paid fallback

WHEN a model has a restricted OpenCode free route, a billed fallback, and an
eligible non-billed fallback
THEN the restricted route and billed fallback are not sent, while the
non-billed fallback remains routable.

#### Scenario: Restricted routes do not consume affinity slots

WHEN equal-priority eligible routes share a routing group with a restricted
OpenCode free route
THEN the restricted route is excluded before affinity rotation, so it does
not bias the eligible routes' starting slots.

#### Scenario: Restricted upgrades do not restore billed priority

WHEN a model has a configured upgrade set containing only restricted OpenCode
free routes, an eligible free direct route, and a higher-priority billed direct
route
THEN the eligible free route is tried first and a successful request does not
send the billed route.

#### Scenario: A blocked billed fallback does not widen the context limit

WHEN a prompt exceeds the eligible free route's context limit but fits only a
billed fallback behind a restricted OpenCode free route
THEN middle-out preflight uses the eligible route's context limit and does not
treat the blocked fallback as a reason to skip shortening.

#### Scenario: A blocked billed fallback does not set the retry hint

WHEN the eligible free route is rate limited and its billed fallback is blocked
by a restricted OpenCode free route
THEN the blocked fallback does not contribute a zero-duration retry hint.

#### Scenario: Anonymous deployment does not imply free eligibility

WHEN a deployment sets `provider = "opencode"` and `auth = "none"`
THEN the configuration loads without a credential and uses the OpenCode base
URL if none is configured, but the request does not impersonate the OpenCode
client or create free catalog eligibility.

#### Scenario: Paid OpenCode route keeps configured authentication

WHEN an explicit paid `opencode` deployment has a configured credential
THEN the adapter sends that credential and no first-party client identity.

#### Scenario: Restricted trial lanes stay out of the general free sample

WHEN the free-provider example is loaded
THEN it contains no OpenCode free route or NVIDIA hosted trial route, while
other eligible providers remain configured.

#### Scenario: Existing configuration remains inert

WHEN no deployment names `opencode`
THEN registering the provider kind changes no existing deployment or request.

### Requirement: DeepAI text API

The gateway SHALL convert non-streaming Chat Completions requests with one
user text message for keyed `text-generator` and `summarization` deployments.
It SHALL reject unsupported options and send the key in
`Api-Key`, not `Authorization`. DeepAI Code SHALL use the existing
`openai_compat` adapter when its gateway speaks Chat Completions.

#### Scenario: DeepAI Code lane

WHEN a deployment uses the `deepai_code` provider kind
THEN the gateway SHALL send the credential as `Api-Key`, never as
Authorization, and SHALL forward the deployment's configured
`x-deepai-code-theos` header unchanged, because the lane refuses a request
without it. A client-version tracker MAY supply that value: the deployment's
configured value is sent when the tracker has none, and the tracker value is
sent in its place when it has one.
AND a `403` whose code or type is `theos_exhausted` SHALL be classified as a
spent credential quota rather than an unusable credential, while
`theos_insufficient` SHALL be classified as deployment-scoped quota exhaustion.
When the error carries the lane's RFC3339 `refresh_at`, that timestamp SHALL be
the reset hint. `social_login_required` SHALL remain a credential refusal.
AND the check-in and proof refusals `machine_required` and `check_in_refused`
SHALL park that leg as `not_provisioned` with the detail
`checkin_proof_required`, while `machine_bound`, `network_bound`, and a `401`
`not_available` or `not_available_region` SHALL park it with the detail
`not_provisioned`. Neither refusal is a credential failure and neither retries
with the same lane. The request log's leg `error_detail` SHALL carry that
detail, so a park names the missing check-in proof and is not read as a plan
refusal.

#### Scenario: Check-in header slot is empty by default

WHEN a client-version tracker supplies no check-in or proof header
THEN the adapter SHALL add none, and the request carries only the deployment's
configured headers, so an unwired slot sends exactly what the deployment
states.

#### Scenario: A release's proof helper is read from its bundle

WHEN the release feed names an app version that has not been recorded
THEN the gateway SHALL read the lane constant and the proof helper's SHA-256
from that release's bundle, not from a configured model name or a byte scan of
the zip. The bundle SHALL be walked to its `app.asar` entry, the entry inflated
once, and the helper's bytes taken at the path the asar header names: the fixed
path `apps/desktop/prod-resources/resource-monitor/t3-resource-monitor`. A
release that moves or leaves out the helper SHALL yield no hash rather than a
hash of another file that carries the name; the tree copy outside the asar is a
different file and is not the baseline.
AND the helper hash SHALL be recorded on the read that saw the release, and a
change from the previous release SHALL be reported once, by the poll that sees
it, ahead of any `426`. Later polls of the same release SHALL NOT report the
change again.
AND a state file written before the helper was read SHALL be completed once: the
next poll of the same release SHALL read the bundle to record the baseline,
after which polls of that release skip the download.
AND the download SHALL accept the release's whole size: a published `0.3.60`
bundle is 398,799,583 bytes, and a read SHALL NOT stop below the bundle reader's
own limit.

> Note: this reader follows no HTTP redirects, and the public release bundle URL
> currently answers `307`; a live refresh therefore does not observe a release
> until that is addressed separately. The bundle format above is the format the
> published `0.3.60` release has.

#### Scenario: DeepAI text response

WHEN a configured `deepai` deployment receives a text chat request
and DeepAI returns a string `output`
THEN the gateway returns the output as assistant text and identifies the
configured upstream model in the response.

### Requirement: OpenAI Responses cached-token usage

When converting native OpenAI Responses usage to Chat Completions usage,
including before Anthropic Messages conversion, the adapter SHALL map a
nonnegative integer `usage.input_tokens_details.cached_tokens` to
`usage.prompt_tokens_details.cached_tokens`. It SHALL NOT add token details
when the count is absent or invalid.

#### Scenario: Responses completion has cached input

WHEN an upstream `response.completed` reports a cached-token count
THEN the converted non-streaming usage and the terminal streaming usage,
when emitted, include that count without changing the token totals.

### Requirement: Absent usage counters stay absent

When an upstream's usage object states only some of its counters, the
converted usage SHALL include only the counters that were stated. An absent
count SHALL NOT be reported as `0`: a reported zero is a measurement, and
spend settlement refunds the reservation of a side it reads as measured at
zero, so an absent output count reported as zero would let repeated
partially reported responses overspend the allowance. With a counter absent
the request's usage is incomplete, the reported cost is unknown, and the
reservation stays in place. A counter the upstream states as `0` SHALL be
kept as `0`.

#### Scenario: Usage states only the input count

WHEN an upstream reports `usage` with `prompt_tokens` and no
`completion_tokens` or `output_tokens`
THEN the converted usage has `input_tokens` and no `output_tokens` key, and
the request is settled as cost-unknown rather than as a zero-output request.

This rule SHALL hold for every conversion direction. The native `anthropic`
adapter converts a Messages response to chat usage for a chat request, and
SHALL keep each counter's presence in that direction too: `prompt_tokens`
is stated only when the response states `input_tokens`, `completion_tokens`
only when it states `output_tokens`, and `total_tokens` only when both are
stated. A stream's final `message_delta` that states no output count SHALL
keep the count the `message_start` reported rather than reset it.

#### Scenario: Native Messages response states no output count

WHEN a chat request is served by the native `anthropic` adapter and the
response's `usage` states `input_tokens` but no `output_tokens`
THEN the converted chat usage has `prompt_tokens`, no `completion_tokens`
and no `total_tokens`, and the output reservation is kept rather than
refunded.

### Requirement: Freebuff via Codebuff Chat Completions

A deployment with a `freebuff` API key credential SHALL use the Codebuff
OpenAI-compatible Chat Completions endpoint. The adapter SHALL append
`/chat/completions` to the configured base URL (Codebuff production:
`https://www.codebuff.com/api/v1`), authenticate with an Authorization bearer
key, and send the configured upstream model ID as supplied by Codebuff (for
example, `deepseek/deepseek-v4-flash`). The adapter SHALL NOT emulate the
upstream's Freebuff session admission or grant free-tier eligibility.

#### Scenario: Configured Freebuff deployment

WHEN a deployment references a `freebuff` credential and a configured upstream
model ID
THEN the gateway initializes and forwards Chat Completions JSON and SSE, and
translates OpenAI Responses and Anthropic Messages via Chat Completions.

#### Scenario: Freebuff rate limit

WHEN Codebuff returns HTTP 429 with a Retry-After header
THEN the gateway classifies it as rate limited and retains the retry delay.

### Requirement: FreeCode2API local gateway

A deployment with a `freecode` API key credential SHALL use the local
FreeCode2API gateway's OpenAI-compatible Chat Completions endpoint
(`http://127.0.0.1:10088/v1` by default), authenticate with an Authorization
bearer key, and send the configured upstream model ID (`free` for
DeepSeek 4.1 Flash, `gemini-neon` for Gemini Helium). The adapter SHALL
forward Chat Completions JSON and SSE and translate OpenAI Responses and
Anthropic Messages via Chat Completions, like `freebuff`; the account pool,
device login and failover stay in FreeCode2API, not in llmux2.

FreeCode2API SHALL NOT be a free lane. `docs/free-providers.md` records the
2026-12-27 exclusion from free routing, because its terms forbid rotating
devices or accounts to multiply free allowances and replaying the desktop
client's credentials sits outside that document's rule. The shipped free
provider sample SHALL carry no `freecode` deployment and no `FREECODE_API_KEY`
reference, a deployment an owner configures anyway is opt-in and SHALL be
registered as `billed`, and configuration loading SHALL reject a `freecode`
deployment whose billing class the free-only gate could route (that is, any
class other than `billed`).

#### Scenario: Configured FreeCode deployment

WHEN a deployment references a `freecode` credential and a configured upstream
model ID
THEN the gateway initializes and forwards Chat Completions JSON and SSE, and
translates OpenAI Responses and Anthropic Messages via Chat Completions.

#### Scenario: FreeCode stays owner opt-in

WHEN a deployment declares `freecode` with any billing class other than
`billed` (`free`, `included`, or `owned_subscription`)
THEN loading the configuration fails, and an owner's FreeCode2API deployment is
billed-class, not a free lane.

#### Scenario: FreeCode rate limit

WHEN FreeCode2API returns HTTP 429 with a Retry-After header
THEN the gateway classifies it as rate limited and retains the retry delay.
### Requirement: AWS Quick through Magpie

An `aws_quick` deployment SHALL send Chat Completions to the Magpie gateway.
It SHALL accept `auth = "none"` and default to `http://127.0.0.1:3425` when
`base_url` is omitted. It SHALL convert OpenAI Responses and Anthropic Messages
requests to Chat Completions and return responses in the caller's format.

The adapter SHALL set both `model` and `agent_mode` to the mode selected by
`upstream_model`, or by the requested model for a catch-all deployment.
It SHALL recognize `fast`, `balanced`, `smart`, and `advanced` as bare modes
or after a slash-separated prefix. It SHALL map
`us.anthropic.claude-haiku-5-5` to `fast` and
`us.anthropic.claude-opus-5-5` to `smart`. Unrecognized model names SHALL
select `smart`.

The adapter SHALL translate recognized client effort to Magpie's
`off`, `low`, `medium`, `high`, or `max`, send it in `thinking_effort`,
and set `x-magpie-effort` unless the deployment already sets that header.
Unrecognized effort SHALL NOT add a header or a body effort value.

#### Scenario: Responses request selects fast mode and maximum effort

WHEN an `aws_quick` deployment with `upstream_model = "aws-quick/fast"`
receives an OpenAI Responses request with `reasoning.effort = "xhigh"`
THEN the upstream Chat Completions request sends `model` and `agent_mode`
as `fast` and sends `max` in both `thinking_effort` and `x-magpie-effort`.
The gateway returns the upstream result in OpenAI Responses format.

#### Scenario: Unknown model falls back and the configured header wins

WHEN an `aws_quick` deployment has an unknown upstream model and sets
`x-magpie-effort: low`, and a Chat Completions request asks for
`reasoning_effort = "high"`
THEN the upstream body selects `smart` and contains `thinking_effort: high`,
but the upstream header remains `x-magpie-effort: low`.

### Requirement: Devin ACP effort selects the model tier

The `devin_acp` provider SHALL translate a recognized `reasoning_effort`,
`thinking_effort`, or `effort` value in the request body to a Devin catalog
tier and rewrite the deployment `upstream_model`'s published tier suffix
(`-medium`, `-high`, or `-max`, preserving a trailing `-lightning`). Recognized
spellings map only onto tiers Devin lists free: `off`, `none`, `disabled`,
`false`, `low`, `minimal`, `medium`, `med` select `medium`; `high`, `enabled`,
`true` select `high`; `max`, `xhigh` select `max`. An absent or unrecognized
effort SHALL keep the deployment's configured `upstream_model` unchanged, and a
model id without a tier suffix SHALL NOT gain one from effort alone.

#### Scenario: Effort selects the tier

WHEN a request carries `"reasoning_effort": "max"` against a deployment whose
`upstream_model` is `swe-2-high`
THEN the ACP session opens with model `swe-2-max`
AND the response reports `swe-2-max`.

#### Scenario: Free tiers only

WHEN a request carries `"reasoning_effort": "low"` against a deployment whose
`upstream_model` is `swe-2-flash-high`
THEN the ACP session opens with `swe-2-flash-medium`, the lightest published
free tier, and not a paid or unpublished id.

#### Scenario: No effort or unknown spelling

WHEN the request carries no effort field or an unrecognized value
THEN the deployment's configured `upstream_model` is used unchanged.

### Requirement: Devin ACP replies and emulated tool calls

The `devin_acp` provider SHALL drive the default `devin acp` agent — not a
task-specific agent type such as `summarizer`, which emits conversation
summaries on long transcripts — and frame the flattened transcript so the
reply is a single assistant message. Each session SHALL be placed in `ask`
mode via `session/set_mode` so the agent's own tools are disabled agent-side;
a `session/request_permission` that arrives anyway SHALL be answered with the
`cancelled` outcome rather than a JSON-RPC error, and unrelated client-capability
methods MAY still be answered `method not supported`. When the request carries
a non-empty `tools` array and `tool_choice` is not `"none"`, the prompt SHALL
present the tool schemas and a structured-call protocol; `"required"` demands
at least one call, a `{"type":"function","function":{"name":…}}` choice demands
that named tool, and `parallel_tool_calls: false` caps the protocol at one
call. A reply consisting of a `{"tool_calls":[…]}` object SHALL be emitted as
OpenAI `tool_calls` with `finish_reason: "tool_calls"`, with `id`, `type`, the
`function` wrapper for flat `{"name","arguments"}` calls, and string-form
`arguments` filled in when the model omits or object-encodes them. Any other
reply SHALL be emitted as text content. Tool turns never stream incrementally:
the reply is buffered and emitted in one shot because the JSON must be complete
before it can be classified, but the stream SHALL open with the role-only delta
once the first `session/update` arrives so a buffered turn is not silent.
Assistant `tool_calls` turns and `tool` results SHALL keep their call identity
in the transcript (`tool(<id>[, <name>]): …`). The `session/prompt` usage
block, when present, SHALL be mapped to OpenAI `usage` (`prompt_tokens`,
`completion_tokens`, `total_tokens`, `prompt_tokens_details.cached_tokens`);
streams emit it only when `stream_options.include_usage` is true.

#### Scenario: Tool call reply

WHEN a request offers a `read` function tool and the agent replies with
`{"tool_calls":[{"function":{"name":"read","arguments":{"path":"/etc/hostname"}}}]}`
THEN the completion carries `finish_reason: "tool_calls"`, null `content`, and
`tool_calls` with `id`, `type: "function"`, and `arguments` as a JSON string.

#### Scenario: Plain reply with tools offered

WHEN tools are offered but the agent replies with plain text
THEN the completion carries that text as content and `finish_reason: "stop"`.

#### Scenario: Tool choice none

WHEN the request offers tools but sets `"tool_choice": "none"`
THEN the prompt carries no tool schemas or tool-call protocol and the reply is
always emitted as text.

#### Scenario: Internal tools stay off

WHEN a request is served
THEN the session enters `ask` mode before `session/prompt`, so an agent tool
attempt is refused structurally rather than by prompt wording.

#### Scenario: Permission request during a turn

WHEN the agent issues `session/request_permission` mid-turn despite `ask` mode
THEN the bridge answers `{"outcome":{"outcome":"cancelled"}}` and the turn
still completes.

#### Scenario: Usage on a streamed turn

WHEN a stream request sets `stream_options.include_usage`
THEN a final `choices: []` chunk carries the mapped usage before `[DONE]`.

### Requirement: Devin ACP image forwarding

The `devin_acp` provider SHALL forward client-supplied image parts so the agent
can actually see them. ACP `image` content blocks are acknowledged at the
protocol level but never shown to the model (verified on devin 3000.14.30821:
the agent reports "no image was provided"), so inline image bytes SHALL be
decoded and written to files under `<home>/.llmux-images/<unique>/` for the
agent to `read` from its sandbox — the only channel that reaches the model.
OpenAI `image_url`/`input_image` parts (string or `{url}` object) and Anthropic
`image` source parts are detected in message order. The transcript SHALL mark
each image's position with `[image N]` and end with an `[Images]` index listing
`image N: <path-or-url>` in the same order, so the model can pair image and
surrounding turn. Remote references SHALL be indexed by URL only when they are
`http://` or `https://` — a bare path or `file://` URL is dropped, since the
index invites the agent to `read` it and would expose sandbox files; non-base64
`data:` URLs degrade the same way. Staged files SHALL be removed
when the turn ends, including aborted turns. A single image whose decoded
bytes exceed 8 MiB SHALL fail the request `413 Payload Too Large` — checked
by encoded length before decode so the payload is never materialized — and
malformed base64 SHALL fail `400`. Messages carrying only images SHALL still
produce a turn.

#### Scenario: Multimodal user message

WHEN a user message carries `[{"type":"text","text":"what is this?"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]`
THEN the bytes are staged under `<home>/.llmux-images/`, the transcript text
contains `user: what is this?\n[image 1]`, and an `[Images]` index names the
staged file path so the agent reads it.

#### Scenario: Remote image URL

WHEN an image part references `https://example.test/x.png`
THEN the transcript marks the position and indexes the URL itself — no file is
staged — and the turn still completes.

#### Scenario: Local-path image reference

WHEN an image part references a non-HTTP(S) URL such as
`file:///etc/passwd` or `.local/share/devin/credentials.toml`
THEN the reference produces no `[image N]` index entry, so the agent is never
invited to read a sandbox-local file it was not given.

#### Scenario: Staging cleanup

WHEN a turn with staged images completes or is aborted
THEN the request's `.llmux-images/<unique>/` directory is removed, leaving no
payload files behind.

### Requirement: ACP agent CLIs as managed children

The `acp_agent` provider SHALL serve an OpenAI chat request by spawning the
agent CLI named by the deployment's `acp_agent` credential as a child process
and speaking ACP JSON-RPC on its stdio (`initialize`, `session/new`,
`session/set_mode` "ask", `session/prompt`). The credential SHALL declare the
child's `command` as an absolute path, plus `args`, an `env` allowlist, a
sandbox `home`, an optional `cwd` defaulting to `home`, an optional
`turn_timeout_ms`, an optional `session_mode`, an optional `auth_method`, and
an optional `model_selection`.
The child SHALL run under a
scrubbed environment whose `HOME` and XDG directories point at `home` (so the
CLI resolves its own config and sign-ins there), with only the declared `env`
entries added on top; `env` values MAY use `env:`/`file:` references like
deployment headers. The credential SHALL map an API-key-less credential id to
the `acp_agent` provider kind, and a deployment referencing it SHALL default
its `base_url` to the placeholder endpoint.

`session_mode` SHALL default to `per_request`: a fresh child is spawned,
handshaken, spoken to, and killed inside `turn_timeout` for each request, and
the child SHALL also be killed when the attempt's deadline or cancellation
drops the turn. `session_mode = "persistent"` SHALL keep one initialized child
per credential id and multiplex `session/new` turns through it, serializing
concurrent requests; a dead child SHALL be dropped and lazily respawned, and a
turn that fails with a definitive RPC error response SHALL keep the child
while any other failure drops it.

`auth_method` SHALL name an ACP `authenticate` method id; when set, the
handshake SHALL call `authenticate` with it after `initialize` and before any
`session/new` — for an agent with cached credentials this is a silent token
refresh, while an agent that is not signed in SHALL fail or stall the spawn
(and thus the turn, bound by `turn_timeout`) rather than reach `session/new`
unauthenticated.

`model_selection` SHALL default to `top_level`, preserving the existing
`session/new` `model` field. `model_selection = "kiro_v3"` SHALL instead seed
the exact deployment upstream id as `_meta.kiro.modelId` on `session/new`; when
the session response does not already report that exact id as the current
`model` config option, the bridge SHALL call `session/set_config_option` with
`configId = "model"` and the exact id. The turn SHALL fail before
`session/prompt` as model-not-found when selection is rejected, unreported, or
reports any other current model; the CLI's default or fallback model SHALL NOT
be silently used.

A `model_selection = "kiro_v3"` turn SHALL also set and re-verify the account
safety options before `session/prompt`: `autopilot = off`,
`sessionToolsMessaging = off`, `memoryReflection = off`, and
`contentCollection = disabled`, each through `session/set_config_option` with
its own `configId`. The turn SHALL fail before `session/prompt` as a server
error when a response omits the option or reports any other current value, so a
CLI that stops advertising one of them fails closed rather than prompting with
the persisted user default. Tool approvals SHALL stay denied on this path: a
`session/request_permission` SHALL still be answered `cancelled`, and the
session's `cwd` SHALL remain the credential's configured work directory rather
than its sandbox `home`.


Reply chunks from `session/update` `agent_message_chunk` notifications SHALL
stream as OpenAI deltas and aggregate into the non-streamed completion;
`session/request_permission` SHALL be answered `cancelled` like the Devin
bridge, and a `session/prompt` usage block SHALL map to OpenAI `usage`. A
spawn failure SHALL surface as a connect-class error, the child exiting or
closing stdio mid-turn as a stream-broken error, the turn exceeding
`turn_timeout` as a timeout error, a `{`-led line that is not valid JSON-RPC
as a server error rather than a hang, and a well-formed RPC error response
SHALL map to its failover class (rate-limited, quota-exhausted, model-not-found,
or server). Non-JSON noise lines (banners) SHALL be skipped. Credential values
— including resolved `env` secrets — SHALL NOT appear in errors, logs, or
other output.

Agent CLIs speaking a different JSON-RPC dialect (Codex `app-server`'s
`thread/start`/`turn/start`, zcode) SHALL NOT be claimed by this provider;
they are a separate protocol family.

#### Scenario: Per-request spawn and cleanup

WHEN a chat request hits an `acp_agent` deployment in the default mode
THEN a fresh child runs the credential's command and args under the sandboxed
environment, the ACP handshake and prompt complete, the reply maps to an
OpenAI completion, and the child is no longer running afterwards.

#### Scenario: Child exits non-zero

WHEN the CLI exits before answering (for example on a missing sign-in)
THEN the request fails with a stream-broken or connect-class error and no
request hangs.

#### Scenario: Turn timeout

WHEN the child never answers within `turn_timeout`
THEN the request fails with a timeout error and the child is killed.

#### Scenario: Malformed JSON-RPC frame

WHEN the child emits a `{`-led line that is not valid JSON-RPC
THEN the request fails with a server error instead of waiting for a well-formed
response that cannot come.

#### Scenario: Persistent reuse

WHEN a credential sets `session_mode = "persistent"` and serves two requests
THEN one child is initialized once and both turns run through it; when the
child has died, the next request respawns it.

#### Scenario: Sandbox home

WHEN the credential declares `home` and `env` entries
THEN the child sees `HOME` and the XDG dirs inside `home`, plus exactly the
declared variables, with the parent's other environment scrubbed.

#### Scenario: Kiro safety options are confirmed before the prompt

WHEN a `model_selection = "kiro_v3"` turn creates its session
THEN the bridge sets `autopilot`, `sessionToolsMessaging`, `memoryReflection`,
and `contentCollection` to their off/disabled values, re-reads each reported
value, and starts the session in the credential's work directory; when one
value is missing or different, the turn fails before `session/prompt` and the
child's reply is never requested.

### Requirement: Antigravity v1internal streaming

An `antigravity` deployment SHALL send the upstream request to
`/v1internal:streamGenerateContent?alt=sse` with the deployment's
`x-llmux-project` header and a User-Agent identifying a current Antigravity
client release. The upstream gates on the advertised client version and
answers a stale version with a 200 carrying only an unsupported-version
notice, so the UA moves with the real client line.

The client version MAY be tracked from a configured release feed (a URL
and the JSON path of the version field) and kept in a per-header state
file. A feed value that is empty or whitespace only SHALL be a failed
refresh: the last known value stays in use and is never replaced by an
empty string. A feed value that cannot be carried in an HTTP header (an
internal newline or a control byte) SHALL likewise be a failed refresh
rather than a version, because every request built with it would fail its
header conversion and silently fall back to the deployment's configured
value.

The upstream stream ends at EOF without a `data: [DONE]` frame. The adapter
SHALL treat EOF on a clean SSE event boundary as end-of-stream and EOF with
bytes still pending in an incomplete event as stream-broken.

#### Scenario: DONE-less upstream stream completes

WHEN an antigravity upstream closes the response after a finish-reason event
with no `[DONE]` frame
THEN the turn completes normally with the streamed content.

#### Scenario: Mid-event EOF

WHEN the upstream EOFs with a partial SSE event buffered
THEN the attempt fails as stream-broken.

### Requirement: Gemini CLI v1internal streaming

A `gemini-cli` deployment SHALL send the upstream request to
`/v1internal:streamGenerateContent?alt=sse` with the deployment's
`x-llmux-project` header and a User-Agent identifying a current Gemini CLI
client release. It SHALL use the Gemini CLI Code Assist envelope
(`user_prompt_id` and snake-case `session_id`) and SHALL NOT use the
Antigravity envelope identity fields (`requestId`, `userAgent`, `requestType`)
or inject the Antigravity system instruction.

#### Scenario: Gemini CLI envelope identity

WHEN a `gemini-cli` deployment builds a streaming request
THEN the body carries `user_prompt_id` and `request.session_id`, and omits the
Antigravity-only `requestId`, `userAgent`, and `requestType` fields.

### Requirement: Gemini supply target boundary

Gemini supply SHALL use official authenticated endpoints only. The configuration
loader SHALL reject `gemini.google.com` and `geminiweb-pa.clients6.google.com`
deployment targets. In a Gemini or Google target context, meaning a
`gemini-cli` or `antigravity` deployment or any target host under `google.com`
or `googleapis.com`, it SHALL also reject browser-session headers (`cookie`,
`cookie2`, `set-cookie`, `x-framework-xsrf-token`, and `x-goog-ext-*`) and
`SAPISIDHASH`, `SAPISID1PHASH`, or `SAPISID3PHASH` authorization schemes
without echoing their values. Outside that context, deployment headers keep the
baseline validation, so a non-Gemini connection may still import its own
`Cookie` header. A deployment on `generativelanguage.googleapis.com` SHALL use
the official OpenAI-compatible `/v1beta/openai` endpoint. Outside loopback test
fixtures, `gemini-cli` and `antigravity` deployments SHALL use
`daily-cloudcode-pa.googleapis.com`. Google login SHALL authenticate a
credential only: it SHALL NOT create a quota, allowance, or entitlement row by
itself.

#### Scenario: Browser-session Gemini supply is rejected

WHEN a deployment targets `gemini.google.com`, or a Gemini/Google target
carries a copied `cookie`, `x-framework-xsrf-token`, `x-goog-ext-*`, or SAPISID
authorization header
THEN configuration loading rejects it before any upstream transmission, and the
error does not expose the session value.

#### Scenario: Non-Gemini custom headers keep loading

WHEN a non-Gemini deployment carries a custom `Cookie`, `X-Auth-Token`, or
`X-Session` header
THEN configuration loading accepts it exactly as before, so an imported
credential-less connection still becomes authenticated.

#### Scenario: Official Gemini targets remain available

WHEN a Gemini API-key deployment uses
`https://generativelanguage.googleapis.com/v1beta/openai`, or a Gemini CLI or
Antigravity deployment uses `https://daily-cloudcode-pa.googleapis.com`
THEN configuration loading accepts it, while loopback upstreams remain available
to synthetic tests.

#### Scenario: Login alone creates no allowance

WHEN `llmux-login gemini-cli` writes its credential snippet
THEN the snippet carries OAuth file references and no quota fields, so no free
allowance exists until the operator explicitly configures one.

### Requirement: Cloud Code chat conversion fidelity

Antigravity and Gemini CLI conversion SHALL preserve ordered user text and
base64 data-url image parts as Cloud Code `inlineData` parts, reject image
references it cannot represent rather than dropping them, resolve each tool
result through its `tool_call_id`, honor explicit `none`, `required`, and named
`tool_choice` selections, and give every streaming tool-call delta its ordinal
`index`. The adapters SHALL NOT advertise OpenAI Responses conversion until
Responses output translation exists.

#### Scenario: Tool and image history keeps its meaning

WHEN a chat history carries a data-url image and out-of-order results for
parallel tool calls
THEN the Cloud Code request keeps the image as `inlineData` and labels each
`functionResponse` with the function named by that result's `tool_call_id`.

#### Scenario: Responses input is not falsely accepted

WHEN a client uses the OpenAI Responses inbound format with a Cloud Code
deployment
THEN the adapter reports no conversion support rather than returning Chat
Completions payloads to a Responses client.

### Requirement: Keyless deployments

The gateway SHALL support explicit keyless upstreams via `auth = "none"` with
no credential, for providers that allow anonymous access.

#### Scenario: Anonymous provider

WHEN a deployment is configured with `auth = "none"` and no credential
THEN requests are sent upstream without an adapter-generated authorization header.

### Requirement: AutoClaw managed gateway

The gateway SHALL serve AutoClaw's managed gateway as an OpenAI-compatible
`autoclaw` deployment with an `autoclaw_portal` credential. The credential
SHALL read the signed-in account's `access_token`, `refresh_token`,
`device_id` and `api_base_url` from one state file, and SHALL resolve the
signing `app_id` and `app_key` only from `env:` or `file:` references. A
literal signing value, a missing or relative state file, or a static
`x-authorization` header on the deployment SHALL fail configuration loading.

Every inference request SHALL carry the access token in `x-authorization`
as a sensitive header, never in `Authorization`, plus `x-auth-timestamp`
(unix seconds) and `x-auth-sign`, the MD5 of `app_id`, that timestamp and
`app_key`. The signature SHALL be computed per request and not stored.

The token lifetime SHALL come from the access token's JWT `exp` claim. The
source SHALL refresh `refresh_skew_ms` (default 300000) before expiry, and
SHALL refresh at start when the saved token has less than the skew left.
A refresh SHALL post the refresh token, `source_id: "autoclaw"` and the
device id to `<api_base_url>/userapi/v1/refresh`, accept only
`{code: 0, data: {access_token, refresh_token}}`, and persist the returned
refresh token before use. `400002` SHALL retry once at
`/userapi/v1/agent-refresh`. `400000` and every other code SHALL be a
failed refresh, handled by the existing refresh backoff (doubling to 60s),
never a retry loop.

A 403 whose body is a top-level `{"code": N}` envelope with no `error`
object SHALL be classified by that code: `810000` as a spent quota,
`810001` as a rate limit that honors `retry-after-ms`, and `410004` or
`410005` as a credential refusal that is never refreshed. Any other 403
envelope code SHALL keep the generic 403 handling, a credential refusal
that is never refreshed.

`x-auth-appid` is a static deployment header. The gateway SHALL NOT compare
it with the credential's `app_id`.

#### Scenario: Signed request

WHEN an `autoclaw` deployment sends an inference request
THEN the request carries `x-authorization`, `x-auth-timestamp` and
`x-auth-sign`, and no `Authorization` header.

#### Scenario: Spent credit balance

WHEN the gateway answers 403 with code 810000
THEN the deployment is treated as quota-exhausted and no refresh is
attempted.

#### Scenario: Banned account

WHEN the gateway answers 403 with code 410004
THEN the credential is disabled and no refresh is attempted.

#### Scenario: Re-login required

WHEN a refresh answers code 400000
THEN the refresh fails and the source waits for its backoff before trying
again.

#### Scenario: Static app id differs from the signing app id

WHEN a deployment's static `x-auth-appid` differs from its credential's
`app_id`
THEN configuration loading succeeds
AND token refresh succeeds, because the refresh request sends the
credential's `app_id` itself
AND each inference request is signed with the credential's `app_id` while
reporting the other value, so the gateway answers 403 and the deployment
is parked as a credential refusal until an operator corrects the header.

### Requirement: Startup check collects every credential kind

The startup check that `llmux-server --check` runs SHALL accept every
configuration the gateway can serve, so it SHALL collect credential ids
from every credential kind the gateway starts, including `autoclaw_portal`
accounts.

#### Scenario: Startup check on an AutoClaw deployment

WHEN `llmux-server --check` reads a configuration with an `autoclaw_portal`
credential and a deployment that uses it
THEN the check passes.

### Requirement: Deployment-specific Chat Completions field filtering

The OpenAI Chat adapter SHALL omit configured unsupported fields from the
outbound payload for that deployment in JSON and streaming mode. Unconfigured
deployments SHALL retain their existing request handling.

#### Scenario: Strict OpenAI-compatible deployment

WHEN an OpenAI Chat deployment is configured to strip an unsupported field
THEN only the configured field is dropped, including only the `effort` member
for `reasoning.effort` unless the enclosing object becomes empty.

### Requirement: Chat Completions cache usage translated to Anthropic Messages

When converting Chat Completions responses into Anthropic Messages, the
gateway SHALL preserve upstream `cache_read_input_tokens` and
`cache_creation_input_tokens` when present. The `cache_creation` breakdown
SHALL be preserved in the full message (including `message_start` if already
known) and omitted from `message_delta.usage`. If the upstream does not
provide `cache_read_input_tokens`, the gateway SHALL use the
cached-token count from `prompt_tokens_details` or `input_tokens_details`.
If the upstream does not provide `cache_creation_input_tokens`, the gateway
SHALL use the cache-write count from `prompt_tokens_details` or
`input_tokens_details` when present.
Messages `input_tokens` SHALL count only uncached input, excluding reported
cache reads and writes. OpenAI `prompt_tokens` is total input, so reported
cache reads and writes SHALL be subtracted from it. An already Messages-shaped
`input_tokens` accompanying Messages cache counters is already uncached and
SHALL NOT be reduced again; `input_tokens` with cache counts in
`input_tokens_details` or `prompt_tokens_details` and no Messages cache
fields is total input, so its reported cache reads and writes SHALL be
subtracted. Missing cache counts SHALL remain absent unless already reported
in an earlier frame of the same stream.
Each usage frame SHALL update only the counts and breakdown it reports;
omitted or null fields SHALL retain their last reported values. For
total-input usage, the gateway SHALL calculate uncached input from the
accumulated input total and cache counts, even if they arrive in separate
frames. The same field rules apply to complete JSON usage, with missing token
counts defaulting to zero and missing cache fields omitted.

#### Scenario: JSON and streaming Messages cache accounting

WHEN an OpenAI-compatible upstream reports 4,081 prompt tokens, including
3,840 cached tokens, in a completion or a final stream usage event
THEN the Messages usage reports `input_tokens = 241` and
`cache_read_input_tokens = 3840`.

### Requirement: Anthropic sampling parameter compatibility

Current Claude models (Claude 5 generation, Fable 5, Opus 4.8) reject
`temperature`, `top_p` and `top_k` with HTTP 400 `` `<field>` is deprecated for
this model`` unless the value is the default. The Anthropic adapter SHALL accept
`strip_request_fields` limited to `temperature`, `top_p` and `top_k` and omit
them from the upstream body on both the OpenAI Chat conversion and the native
Messages passthrough. When an upstream still answers such a 400 for a field
that was sent, the adapter SHALL remove only that field and log which field was
dropped. The gateway SHALL resend to the same deployment only if its cooldown
and deployment and credential quotas allow another upstream request. If they
do not, it SHALL return the original 400. The retry SHALL NOT
move to another deployment, so the served model never changes, and SHALL NOT
apply to any other 400.

#### Scenario: Configured stripping

WHEN an anthropic deployment sets `strip_request_fields = ["temperature", "top_p"]`
THEN neither field reaches the upstream on /v1/chat/completions or /v1/messages,
and other fields are untouched.

#### Scenario: Deprecation rejection heals

WHEN the upstream answers 400 `` `temperature` is deprecated for this model``
and quota allows another upstream request
THEN the same deployment is retried once without `temperature`, and the client
receives that retry's response.

#### Scenario: Other bad request

WHEN the upstream answers any other 400
THEN it is returned to the client without a retry.

### Requirement: Static deployment headers

The gateway SHALL support optional per-deployment headers with literal or
env/file-reference values resolved at load time, applied to every upstream
attempt and protected from logging. It SHALL reject invalid, duplicate,
hop-by-hop, framing, and proxy-authentication headers. Authorization and the
adapter credential header SHALL be rejected unless the deployment uses auth none.

#### Scenario: Static secret header

WHEN an anonymous compatible deployment references a secret Authorization file
THEN each attempt sends that header without an adapter-generated credential.

#### Scenario: Unsafe header

WHEN a deployment configures Host or overrides credentialed Authorization
THEN configuration loading fails without exposing its value.

### Requirement: Native Anthropic protocol headers

The gateway SHALL forward client `anthropic-version` and `anthropic-beta`
headers only when passing a native Messages request through to Anthropic.

#### Scenario: Native client selects an API version and betas

WHEN a native Messages request supplies Anthropic protocol headers
THEN the Anthropic upstream receives them, with the gateway's default version
used only if the client omitted a version.

### Requirement: Multiple accounts per provider

The gateway SHALL support several credentials of one provider — multiple
accounts or plans — each as its own deployment with its own quota tracking.
Ordering between them follows the normal routing rules, since two accounts of
one provider can carry different plans; they are never pooled into one limit.

#### Scenario: Two accounts of one provider

WHEN two OAuth connections of the same provider are imported
THEN the model carries one deployment per connection, each tracked against
its own account quota window rather than a shared one.

A deployment-scoped quota refusal parks the configured row only, unless the
provider adapter's quota signal names one upstream model
(`deployment_quota_parks_supply_unit`, default false). An adapter that opts in
SHALL read the scope from the route identity — its own provider kind and an
exact upstream model — never from a provider, model or endpoint list, so every
alias of the same provider, credential, static headers, base URL and upstream
model parks together. A catch-all `*` row forwards the request's own model and
names no single unit, so it keeps the route-local cooldown.

#### Scenario: A deployment quota signal parks by supply-unit identity

WHEN an adapter classifies a provider refusal as deployment-scoped quota
exhaustion and the route pins one exact upstream model
THEN the refusal parks that supply unit rather than only the configured row,
and a `*` row or an adapter that does not opt in keeps the route-local
cooldown.

### Requirement: Persistent credential disable

A credential MAY set `disabled = true`; the gateway SHALL treat it exactly
like an admin-API disable — its deployments never route — and the state
SHALL survive reloads because it is re-applied on every config load. The
admin credential surface SHALL report the live flag and whether the config
requests the disabled state; the admin API MAY still re-enable a
config-disabled credential until the next reload restores the flag.

A config-disabled dynamic credential SHALL NOT be contacted at load: its
credential source SHALL make no call to the token or refresh endpoint while
the disable stands, and SHALL report no material until a request or an admin
re-enable needs it. Starting the source would otherwise spend a remote
refresh, and a refused one, on a credential that can never serve.

#### Scenario: Disabled credential survives reload

WHEN a credential carries `disabled = true` and the config reloads
THEN the credential stays disabled and its deployments never serve traffic,
while the admin list reports the config-sourced state.

#### Scenario: Disabled dynamic credential is not contacted

WHEN the config disables an `oauth`, `nous_portal`, `dahl`, or
`autoclaw_portal` credential
THEN loading the config makes zero calls to its token or refresh endpoint.

### Requirement: Dynamic credential sign-in isolation

A dynamic credential's remote sign-in SHALL never take the gateway down. When
an enabled `oauth`, `nous_portal`, `dahl`, or `autoclaw_portal` credential
cannot sign in at load, the gateway SHALL still start: that credential loads
with no material, its deployments fail over as unavailable, and no request is
sent unauthenticated. The credential SHALL be retried with bounded pressure —
one serialized start attempt per request that needs it, plus a background
task whose delay starts at 1 second and doubles to a 60 second cap, and whose
retries stop when a reload replaces the source.

A failed attempt on a credential that has not signed in yet SHALL NOT park it,
so a returned login heals it on the next request; a credential that signed in
and was later refused SHALL still park. A structural failure — an empty
`app_id` or `app_key`, an invalid `token_url` or `base_url`, a zero timeout, or
a missing or unparseable state file — SHALL remain fail-closed and SHALL NOT be
opened by this isolation. A credential that signs in at load still fails the
load; a config-disabled credential reports its structural failure when it is
first asked to serve, and still sends nothing unauthenticated.

#### Scenario: Logged-out account at restart

WHEN the gateway starts and one dynamic credential's refresh endpoint answers
a logged-out refusal
THEN the gateway starts, the other legs serve, that credential's legs answer
as unavailable, and the upstream sees no unauthenticated request.

#### Scenario: Login returns

WHEN the account signs in again after starting degraded
THEN the next request signs the credential in and its leg serves without a
reload or an admin action.

#### Scenario: Structural failure stays fatal

WHEN an enabled dynamic credential's state file is missing or unparseable
THEN the config load fails and the gateway does not start.

### Requirement: Excluded providers and practices

The gateway SHALL NOT integrate OpenRouter, Factory, Augment, Z.AI, or
multi-IP distribution to raise limits, and SHALL NOT
add paid paths that cost provider fees unless the owner explicitly asks.
DuckDuckGo and Cloudflare Playground have no key-based HTTP API and SHALL NOT
be integrated by copying a session cookie, solving a browser challenge, or
driving a headless browser to pass a TLS fingerprint check. The importer SHALL
keep their model ids on an OmniRoute fallback leg when that fallback is
configured, and SHALL otherwise warn that the fallback flags are required.

#### Scenario: Codex access

WHEN a Codex deployment uses ChatGPT OAuth
THEN it is reachable only with the owner's own gateway key and never joins a
shared fallback pool.

#### Scenario: xAI OAuth deployment

WHEN a deployment uses an OAuth credential minted by `llmux-login xai`
or imported from an `xai-oauth` connection
(the public Grok CLI client on auth.x.ai)
THEN requests go to the configured xAI base URL with the OAuth bearer. Chat
models use Chat Completions and the responses-only catalog ids use Responses;
`grok-4.7` is one of those ids. A client effort suffix is stripped before the
upstream id.

#### Scenario: xAI subscription proxy identity

WHEN an xAI deployment's base URL host is `cli-chat-proxy.grok.com`
THEN the request carries `x-xai-token-auth: xai-grok-cli`,
`x-grok-client-identifier: grok-shell`, and `x-grok-client-version: 1.0.46`
unless the deployment's `headers` already set the same header, and no other
host receives those identity headers.

#### Scenario: xAI subscription proxy 403

WHEN an xAI deployment whose base URL host is `cli-chat-proxy.grok.com`
answers 403
THEN an HTML body keeps the shared transient (WAF) classification; a body
naming an account action (`suspend`, `banned`, `terminated`, `deactivated`)
is a fatal auth failure that disables the credential; otherwise a body naming
a spent allowance (`limit`, `quota`, `credit`, `usage`, `exceeded`) is
`QuotaExhausted` without a reset hint even if it also names an auth word; a
body naming only a token
rejection (`invalid token`, `token expired`, `session expired`,
`unauthenticated`, `unauthorized`, …) is a refreshable auth failure (refresh
once, then fatal); any other 403 is a spent weekly/credit plan allowance
(`QuotaExhausted` without a reset hint), so the credential is parked and
recovers without operator action. Other statuses and other hosts keep the
shared classification.

#### Scenario: Nous Portal subscription deployment

WHEN a deployment uses a `nous_portal` credential created by `llmux-login nous`
(device-code login, rotating refresh token in an owner-only state file)
THEN requests go to inference-api.nousresearch.com with the portal access token
via `openai_compat`, refreshed ahead of expiry and once on a 401, the model is
exposed as `nous/<portal id>`, and it never joins another vendor's combo.

#### Scenario: Google OAuth login for Gemini CLI and Antigravity

WHEN `llmux-login gemini-cli` or `llmux-login antigravity` completes
THEN the sign-in uses the matching public installed-application Google OAuth
client, PKCE S256, a loopback callback with exact state matching, and form-based
token exchange with that client's public installed-application secret; a malformed
or state-mismatched callback returns 400 without completing or cancelling the
attempt, so a later valid callback can still finish it. The refresh token and
client secret are written as separate mode-0600 files beside
`credentials.json`, and the printed `[[credentials]]` snippet references those
files rather than printing either secret value. Each snippet names a provider the
server registers, so a deployment inheriting that credential passes startup
validation. Gemini CLI uses the Gemini CLI
client, Cloud Platform/userinfo scopes, and `/oauth2callback`; Antigravity uses
the Antigravity client, those scopes plus `cclog` and `experimentsandconfigs`,
and `/oauth-callback`. Errors never include authorization URLs, tokens, client
secrets, or endpoint response bodies.

#### Scenario: A file-backed OAuth login names the account, not just the path

WHEN an `oauth` credential sets `refresh_token = "file:<path>"`
THEN the account a rebuild compares is that path plus the fingerprints of the
refresh tokens the source owns: the token its config named (for this
credential, the token the loader read from the file at start) and every
rotation the token endpoint issued for a token it already owned. A token the
file merely holds does not join the lineage: a sign-in that replaced the file
leaves no trace, so a running build that reads and exchanges a replacement
login's token before the reload still starts fresh after it. Gateways that
share the file rotate the login in turn, so each rotation also records which
token it replaced in a `<token>.lineage` sidecar beside the file, written under
the same advisory lock and holding a bounded window of token fingerprints only
(never a token), mode 0600. A changed token joins the lineage only when those
edges walk back to a token this source owns; a chain that ends outside the
lineage, an absent, unreadable, over-long or unrecognized sidecar, or a build
that predates it proves nothing and starts fresh. A sidecar that is not a
regular file is never read, and its open is non-blocking and read-only, so a
build that reads the lineage cannot stall on a fifo or a socket at that path
and a sidecar a peer left readable but not writable still proves the chain.
The sidecar is best effort:
a destination that cannot be replaced costs only the proof, never the rotated
token, and an issuer that echoes the token it was given records no edge. A reload carries a leg's spent allowance
only when the lineages share a token, so the gateway's own rotation and a
peer's rotation of the shared login both keep their spent daily window, while a
token the operator drops in from another sign-in starts fresh. A build whose
config reads a token the gateway previously rotated — a reload refused the
bearer right after the exchange saved that rotation — names the same lineage
from those recorded edges, so it carries the spent window instead of refilling
it. Re-signing in as
the same account at the same path may start fresh (an over-start), and a
provider whose tokens carry no account claim is still named by this lineage
rather than by an unverified claim. Tokens are kept as fingerprints only,
never in errors or logs.

#### Scenario: OAuth bearer comes from a configurable token response field

WHEN an `oauth` credential sets `token_field` (default `access_token`)
THEN the bearer token is read from that field of the token endpoint response —
for example `id_token` for OIDC issuers whose access token is not the API
credential — and a response missing the field or carrying it empty fails the
refresh without exposing any token value in errors or logs.

#### Scenario: Default User-Agent on upstream requests

WHEN any adapter (`openai_compat`, `anthropic`, `openai_responses`), the OAuth
and Nous refresh clients, or `llmux-login` sends a request
THEN it carries `User-Agent: llmux/<version>` unless the deployment's `headers`
already set one, because Nous's Cloudflare and Vercel edges answer a request
without a User-Agent with HTTP 403.

#### Scenario: Cloudflare/WAF 403 is not an auth failure

WHEN an `openai_compat` upstream answers 403 with an HTML body
THEN it is classified as a transient server error and the credential stays
enabled; a JSON 403 whose code or type is `rate_limit_exceeded` is a transient
rate limit with any retry hint, a JSON 403 whose code or type is
`model_not_allowed` is a model/deployment failure rather than an auth failure,
other 403 JSON or plain bodies remain non-refreshable auth failures, and a 401
remains refreshable.

#### Scenario: Arrearage on an auth status is quota, not auth

WHEN an `openai_compat` upstream answers 401 or 403 with a JSON body whose
`code`, `type`, or leading `message` word states `Arrearage`
THEN it is classified as quota exhaustion and the credential is parked until
the balance settles (next 00:00 UTC without a reset hint), never disabled as
an authentication failure; the same statuses without that marker stay auth
failures as above.

#### Scenario: Nous login keeps polling through transient portal responses

WHEN `llmux-login nous` polls and the portal answers 403/429/5xx, a non-JSON
body, or fails to respond
THEN it backs off and keeps polling until the device code expires, failing early
only on a definitive OAuth error (`access_denied`, `expired_token`, or another
OAuth `error` code). Errors name the HTTP status and the first 200 characters of
the body, never the device code or tokens.

### Requirement: Hashed end-user attribution

When `[server] end_user_header` is set and the gateway has derived an end-user
hash, the Anthropic adapter SHALL set `metadata.user_id` to that hash on both
the OpenAI Chat conversion and the native Messages passthrough, overriding a
client-supplied `user` or `metadata.user_id` and preserving other metadata
fields on passthrough. An `openai` or `openai_compat` deployment SHALL set the
Chat Completions `user` field to the same hash, then apply `strip_request_fields`,
so a deployment that strips `user` does not send it. Other provider kinds SHALL
NOT gain a `user` field from this feature. When no hash is present, adapters
SHALL keep their previous behavior, including copying a client `user` into
Anthropic `metadata.user_id`.

#### Scenario: Hash overrides a client id

WHEN a request carries an end-user hash and a client `user` or `metadata.user_id`
THEN the Anthropic upstream receives the hash as `metadata.user_id` and an
OpenAI-compatible upstream receives it as `user`, and neither body contains the
raw identifier.

#### Scenario: Stripped user field

WHEN an `openai_compat` deployment lists `user` in `strip_request_fields`
THEN the hashed `user` field is omitted from the upstream body.

#### Scenario: No hash

WHEN the end-user feature is off or the request has no identifier
THEN Anthropic still copies a client `user` into `metadata.user_id` and does not
invent one.

### Requirement: Single-shot OpenCode probe harness

The repository SHALL provide a development-only probe harness, separate from the
gateway runtime, that builds a standard OpenAI Chat Completions request through
the OpenCode adapter without client impersonation and sends at most one
upstream request. An execute request SHALL set
`stream_options.include_usage = true` so endpoints that emit usage only when
requested can provide the evidence the probe classifies. It SHALL default to a
dry run that opens no connection,
require an explicit execute flag plus a run id and a validated target row,
enforce a 20-second total timeout and a 10-second stream-idle timeout that may
only be shortened, capture at most 64 KiB of response data, and record redacted
evidence with separate sha256 values for the exact unredacted outbound bytes
and the canonical redacted copy. It SHALL record exactly one design §6.7
terminal class and SHALL exit non-zero for every class other than
`free zero-cost streaming success`. It SHALL NOT be wired into gateway config,
keysync, runtime defaults, the server binary, or a deployment path, and it
SHALL NOT retry or fall back.

#### Scenario: Dry run opens no connection

WHEN the harness runs without the explicit execute flag
THEN it records a dry-run evidence record and makes no network connection.

#### Scenario: Ambiguous outcome fails closed

WHEN the single response is non-SSE, malformed, truncated, missing a required
success fact, or otherwise not classifiable
THEN the harness records a named §6.7 class and exits non-zero without sending a
second request.
