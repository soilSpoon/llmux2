# routing

## Purpose

How llmux2 chooses a deployment for a canonical model when several could serve
it, including quota-aware priority and cost policy.

## Requirements

### Requirement: Canonical model names

The gateway SHALL expose public canonical model names, each mapped to one or
more provider deployments with provider-specific model IDs.

#### Scenario: Two deployments behind one name

WHEN canonical model `m` maps to deployments on two providers with different
upstream model IDs
THEN a client requesting `m` is served by whichever deployment routing selects.

### Requirement: Same-model serving only

Every deployment under one canonical model SHALL serve that same model. A
different numeric version is a different model even inside one family, and a
different family SHALL NOT satisfy the canonical SKU. When no deployment of
the requested model or an explicitly configured upgrade supply can serve, the
gateway SHALL return the existing exhausted error rather than substituting
another canonical model — even a stronger one.

Config validation SHALL conservatively compare canonical model names with each
deployment's `upstream_model` before runtime. The comparison SHALL normalize
ASCII case, `/` provider namespaces, `:` tags, and `-`/`_`/`.` punctuation so
spellings such as `deepseek-v4.1-flash` and
`nvidia/DeepSeek-V4-1-Flash-NVFP4` carry the same family and version evidence.
When both names yield interpretable evidence, the comparison SHALL reject the
deployment if any numeric version component differs after trailing `.0`
components are dropped (for example `4-5` versus `4.6`, or `4.1.1` versus
`4.1.2`). It SHALL also reject the deployment when a valid release-date
snapshot differs or appears on only one side (for example `1017` versus
`1028`, `0731`, or no snapshot). Split month/day spellings and compact MMDD
spellings of the same date carry the same snapshot evidence. It SHALL reject
the deployment as a family/SKU mismatch when
each name carries an identity token the other lacks, wherever the token
appears (for example `llama-4-scout` versus `llama-4-maverick`, `flash` versus
`pro`, or `deepseek` versus `qwen`), or when a known SKU token such as
`vision`, `pro`, `flash`, `mini`, `max`, `medium`, `coder`, `codex`, or a Claude
tier (`haiku`, `sonnet`, `opus`, `fable`) appears on only one side. Differing
Claude tier tokens SHALL be rejected even when one name omits the version.
Only these tokens SHALL be ignored: the serving variants `low`, `high`, and
`thinking`; the `free` pricing tag; non-date numeric release metadata outside
the version run; and `v<N>` revision tags after the version run. The speed
grades `fast` and `ultrafast` are serving-speed grades of the same version:
they SHALL be ignored when the rest of the version and snapshot evidence
matches, whether the other side is the base model or the other speed grade.
An unknown token on only one side, such
as a vendor prefix or a packaging word like `preview` or `instruct`, is not
explicit evidence of another model and SHALL NOT by itself reject the
deployment. Opaque, abbreviated, or incomplete IDs that do not yield
comparable evidence SHALL remain accepted rather than being forced to fail;
the guard disproves explicit mismatches but does not prove exact SKU or
variant identity.

One directional operator-approved exception relaxes only this deployment
comparison: `deepseek-v4.1-flash-eco` MAY be used as `upstream_model` for
exactly `deepseek-v4.1-flash`, `deepseek-v4.1-flash-1017`, `deepseek-v4-flash`,
and `deepseek-v4-flash-0731` after the same normalization the identity rule
applies. The exception SHALL NOT apply to any other request canonical, SHALL
NOT make those names upgrade pairs, and SHALL NOT be inferred for a different
upstream spelling.

#### Scenario: Punctuation-only spelling is the same version

WHEN canonical `deepseek-v4.1-flash` maps a deployment whose upstream ID is
`deepseek-v4-1-flash`
THEN config validation accepts the deployment.

#### Scenario: Cross-version upstream rejected

WHEN canonical `claude-sonnet-4.5` maps a deployment whose upstream ID is
`anthropic/claude-sonnet-4-6`
THEN config validation rejects the config as a model identity mismatch.

#### Scenario: Cross-family upstream rejected

WHEN canonical `claude-haiku-5.5` maps a deployment whose upstream ID is
`claude-sonnet-5-5`
THEN config validation rejects the config even though the numeric versions
match.

#### Scenario: Version-first Claude tier mismatch rejected

WHEN canonical `claude-3-haiku` maps a deployment whose upstream ID is
`claude-3-opus-20240229`
THEN config validation rejects the config even though both numeric versions are
3.

#### Scenario: Split and compact release dates are equivalent

WHEN canonical `deepseek-r1-05-28` maps a deployment whose upstream ID is
`deepseek/deepseek-r1-0528`
THEN config validation accepts the deployment.

#### Scenario: Same-version serving variant accepted

WHEN canonical `claude-sonnet-4.5` maps a deployment whose upstream ID is
`claude-sonnet-4-5-low`
THEN config validation accepts the deployment.

#### Scenario: Same-snapshot speed grade falls back to base model

WHEN canonical `deepseek-v4.1-flash-1017-fast` or
`deepseek-v4.1-flash-1017-ultrafast` maps a deployment whose upstream ID is
`deepseek-v4.1-flash-1017`
THEN config validation accepts the deployment.

#### Scenario: Speed grade cannot cross snapshots or omit the snapshot

WHEN canonical `deepseek-v4.1-flash-1017-fast` maps a deployment whose
upstream ID is `deepseek-v4.1-flash-1028`, `deepseek-v4.1-flash-0731`, or
`deepseek-v4.1-flash`
THEN config validation rejects the config as a model identity mismatch.

#### Scenario: Fast and ultrafast satisfy one another at the same snapshot

WHEN canonical `deepseek-v4.1-flash-1017-fast` maps a deployment whose
upstream ID is `deepseek-v4.1-flash-1017-ultrafast`
THEN config validation accepts the deployment.

#### Scenario: Approved eco upstream exception

WHEN a deployment on canonical `deepseek-v4-flash-0731` uses
`deepseek-v4.1-flash-eco` as its upstream
THEN config validation accepts that exact directional pair even though the
upstream version and serving lane differ.

#### Scenario: Unlisted canonical cannot use the eco upstream

WHEN a deployment on canonical `deepseek-v4.1-flash-1017-fast` or
`deepseek-v4.1-pro` uses `deepseek-v4.1-flash-eco` as its upstream
THEN config validation rejects the config because neither request canonical is
on the eco allowlist.

#### Scenario: Third version component compared

WHEN canonical `deepseek-v4.1.1-flash` maps a deployment whose upstream ID is
`deepseek-v4.1.2-flash`
THEN config validation rejects the config as a model identity mismatch.

#### Scenario: Post-version SKU mismatch rejected

WHEN canonical `llama-4-scout-17b-16e-instruct` maps a deployment whose
upstream ID is `@cf/meta/llama-4-maverick-17b-16e-instruct`
THEN config validation rejects the config even though both versions are 4.

#### Scenario: One-sided SKU token rejected

WHEN canonical `deepseek-v4.1-flash` maps a deployment whose upstream ID is
`deepseek-vision-v4.1-flash`
THEN config validation rejects the config.

#### Scenario: Opaque upstream alias not judged

WHEN canonical `deepseek-v4.1-flash` maps a deployment whose upstream ID is an
opaque alias that exposes no comparable family and version
THEN config validation accepts it and leaves exact identity to operator or
import review.

#### Scenario: Underdetermined variant upstream ID serves the canonical

WHEN canonical `A` has no interpretable numeric version and maps a deployment
whose upstream ID is `A-2`
THEN the conservative guard does not reject the deployment and a request for
`A` may be served by it.

#### Scenario: Exhausted model never substitutes

WHEN every deployment of the requested model and every explicitly configured
upgrade supply deployment is ineligible
THEN the gateway returns the exhausted error and does not route the request to
a different canonical model.

### Requirement: Response model reports the requested SKU

The gateway SHALL report the requested canonical name as the response `model`
when an approved eco deployment answers with `deepseek-v4.1-flash-eco` for a
request whose canonical name is one of the four allowlisted SKUs. The restore
SHALL cover complete responses and every stream event that carries the model:
the root `model` of an OpenAI Chat body or chunk, the `message.model` of an
`/v1/messages` `message_start` event, and the `response.model` of the
`/v1/responses` `response.created`, `response.in_progress`, and
`response.completed` events. It SHALL apply only to the exact approved
(request, served) pairs. Any other upstream `model` string — a non-eco
upstream name, or a request canonical outside the allowlist — SHALL pass
through unchanged so a mis-served response stays visible. The restore SHALL
NOT change the request, routing, billing, or the model identities recorded
for the call.

#### Scenario: Complete body reports the requested SKU

WHEN a request for `deepseek-v4.1-flash` is answered by a deployment whose
upstream ID is `deepseek-v4.1-flash-eco`
THEN the complete response body's `model` is `deepseek-v4.1-flash`.

#### Scenario: Chat stream reports the requested SKU per chunk

WHEN the same request streams from the eco deployment
THEN every OpenAI Chat chunk that carries `model` names
`deepseek-v4.1-flash`.

#### Scenario: Translated stream envelopes report the requested SKU

WHEN the same request streams through `/v1/messages` or `/v1/responses`
THEN `message_start.message.model` and each `response.*` event's
`response.model` name `deepseek-v4.1-flash`.

#### Scenario: Unapproved served name passes through

WHEN an upstream answers with a `model` string that is not the approved eco
name, or the request canonical is outside the eco allowlist
THEN the response `model` is that upstream string unchanged.

### Requirement: A discovered free leg is judged by the model it answers under

A free deployment the catalog overlay registered SHALL carry the catalog's
`free_alias` as its `upstream_model`, because that alias is what the upstream
is asked for and no catalog publishes the name it answers under. For such a
leg the drift rule SHALL judge what the leg's own successful answers report,
not the alias: the first readable answer SHALL be remembered as the leg's
identity, in the process and in a file beside the leg state file that older
builds never read, and a later answer that does not name that model under the
identity rules that compare a written leg's registered id SHALL park the leg
with `canonical_drift` until an operator reviews it. A remembered name SHALL
NOT be replaced by a later answer, so a changed name is judged rather than
adopted, and a restart SHALL keep the remembered name. A leg written in the
config, a billed or included leg, and a catch-all SHALL keep the existing
rule: an answer that reports another model is explicit evidence that the
alias now serves it. An absent, empty, or unparseable report SHALL judge
nothing. The buyer's answer SHALL pass through unchanged in every case.

#### Scenario: A discovered leg's first answer pins its name

WHEN a leg the free-catalog overlay registered answers successfully with a
model name that differs from the catalog alias
THEN the leg stays active, the name is remembered beside the leg state file,
and the leg state file gains no row.

#### Scenario: A changed name parks a discovered leg

WHEN a discovered leg whose remembered name is X answers with a model other
than X
THEN the leg is parked with `canonical_drift` until an operator reviews it,
and the remembered name stays X.

### Requirement: Explicit same-line upgrade substitution

The gateway MAY serve a lower-version canonical request from a higher-version
supply only when the operator explicitly configures the exact pair with
`[[model_upgrades]]` `request` and `supply`. Both entries SHALL name existing
canonical models, not aliases or the catch-all. Validation SHALL reject a
missing model, duplicate pair, equal or reverse version, cross-family
or SKU change, Claude tier substitution (including `sonnet-4.5` →
`sonnet-4.6`), any date-snapshot substitution, serving-variant substitution
across another version, snapshot, family or SKU, unclear extra numeric
tokens, namespace/tag-shaped names, changed packaging or preview tokens, and
a version shape other than the same two numeric components. A serving-variant
pair whose names are identical once every serving-variant token (`low`,
`high`, `thinking`, `fast`, `ultrafast`) is removed is a valid pair, so one
side or both may carry a variant (`X-fast` ← `X`, `X-low` ← `X-high`). Such a
pair SHALL name nonempty `supply_deployments`, so it never opens every leg
that merely shares the supply model. A serving-variant token inserted between
numeric version components or split snapshot components is not part of a valid
pair because stripping it would create a version or snapshot that the original
name did not contain.
Validation SHALL also reject the pair when the requested model supports
streaming and the supply model does not, and when the request model's
`allowed_keys` is not a subset of the supply model's `allowed_keys` (an
unrestricted request model with a restricted supply model SHALL also be
rejected). Every `allowed_keys` boundary is therefore preserved for routing,
listing, admission and context checks: a key allowed only on the request model
never reaches capacity the supply model restricts. The approval is never
inferred from ascending names, benchmark claims, response-contract assumptions,
or already deployed legs. Neither side may carry an all-digit token outside
the two version components (`-128`, `-12345`) or a packaging token
(`preview`, `instruct`, `fp8`, `turbo`, `versatile`, `beta`, `alpha`, `rc`,
`latest`, `experimental`). Four operator-approved DeepSeek pairs are excepted
from the snapshot and two-part-shape rules only when explicitly configured:
`deepseek-v4-flash` ← `deepseek-v4-flash-0731`, `deepseek-v4.1-flash`, or
`deepseek-v4.1-flash-1017`, and `deepseek-v4.1-flash` ←
`deepseek-v4.1-flash-1017`. Those exception pairs SHALL name nonempty
`supply_deployments`, each a deployment of the supply canonical, so approval
does not open unpriced or uneconomic legs merely because they share the supply
model. Other pairs keep the previous default of using every supply deployment
when `supply_deployments` is omitted. An explicit empty `supply_deployments`
list SHALL be rejected for every pair rather than silently re-enabling every
supply deployment. Multiple supplies for one request and an overlapping graph
are allowed, but substitution remains one hop only. An upgrade pair counts as
supply for a model without deployments only when it resolves to at least one
supply deployment: with the one-hop rule a pair onto an upgrade-only supply
yields zero candidates, and validation SHALL reject the configuration instead
of accepting a model that can never serve.

A supply canonical on the eco allowlist SHALL NOT launder the eco upstream to
an unlisted request. After upgrade supply selection, every selected deployment
whose upstream is `deepseek-v4.1-flash-eco` SHALL independently satisfy the
directional eco exception for the ultimate request canonical; validation
SHALL reject the config otherwise.

Candidates SHALL be ranked free same-version, free higher-version supply,
billed same-version, billed higher-version supply; within each class normal
priority ordering applies and only legs eligible under `billing`, owner and
`free_only` rules take part. For a request model with an explicitly configured
approved DeepSeek exception pair or serving-variant pair, every eligible
same-version candidate SHALL instead rank before every upgrade-supply
candidate, while the existing free/owned/billed ordering remains inside each
exactness class. For this ordering, a same-version or same-variant candidate
is a direct deployment whose upstream ID is not known by the conservative
identity comparison to be another version, snapshot, family, SKU or serving
variant; an opaque upstream ID stays exact because the operator's direct
deployment choice is the only evidence. This narrower ordering SHALL apply
only to request models with such an approved configured pair and SHALL NOT
change standard same-line upgrades. A configuration without
`[[model_upgrades]]` SHALL keep its previous ordering exactly, including the
free-only `billed_allow` exception. A same-version leg that is unavailable is
skipped by the normal eligibility rules, after which upgrade supply may serve.
Upgrade supply SHALL count as an offered leg for model discovery and free-only admission, while the
request log SHALL keep the client-requested canonical `model` separate from the
provider-native `upstream_model` of the serving leg. The substitution is one
hop only and SHALL NOT be transitive, even when the supply model has its own
explicit upgrade pair.

#### Scenario: Only the explicit muse upgrade is accepted

WHEN config contains `[[model_upgrades]]` with `request = "muse-spark-1.2"`
and `supply = "muse-spark-1.3"` and both canonical models exist
THEN validation accepts the pair.

#### Scenario: Candidate classes rank free before billed

WHEN `muse-spark-1.2` has an eligible free same-version deployment, an
eligible billed same-version deployment, and an explicit `muse-spark-1.3`
supply with one free and one billed deployment
THEN the request tries free same-version, then free upgrade supply, then
billed same-version, then billed upgrade supply
AND a same-version leg that is unavailable is skipped by the normal
eligibility rules.

#### Scenario: Approved DeepSeek same versions precede upgrade supply

WHEN an approved DeepSeek exception pair is explicitly configured and the
request has eligible same-version deployments in more than one billing class
plus a free upgrade supply deployment
THEN the request tries every eligible same-version deployment first, keeping
the existing free/owned/billed order inside that exactness class
AND only after those exact candidates are unavailable or fail does it try the
free upgrade supply
AND this ordering applies to each approved DeepSeek request direction without
changing standard same-line upgrade ordering.

#### Scenario: Variant supply follows the same-variant supply

WHEN config contains `[[model_upgrades]]` with `request = "acme-4.1-fast"`,
`supply = "acme-4.1"`, and a named `supply_deployments` entry, and the request
has eligible same-variant deployments in more than one billing class
THEN the request tries every eligible same-variant deployment first, in the
existing free/owned/billed order, before the variant substitute
AND `acme-4.1-fast` ← `acme-4.2` and `acme-4.1-fast` ← `acme-4.1-pro` are
rejected as model upgrade errors.

#### Scenario: A known base upstream waits behind the matching variant

WHEN `acme-4.1-fast` ← `acme-4.1` is configured, the request has a free direct
deployment whose upstream ID is `acme-4.1`, and a billed direct deployment
whose upstream ID is `acme-4.1-fast`
THEN the billed matching-variant deployment is tried before the free
base-variant deployment
AND the base-variant deployment remains eligible only in the substitute class
with the configured upgrade supply.

#### Scenario: Restricted supply keeps its key boundary

WHEN the supply model lists `allowed_keys` that do not cover every key of the
request model, or the request model is unrestricted
THEN validation rejects the pair as a model upgrade error.

#### Scenario: Forbidden upgrade shapes rejected

WHEN a configured pair is reverse, equal, cross-family, a Claude tier change,
`sonnet-4.5` → `sonnet-4.6`, snapshot-bearing, serving-variant-bearing,
preview/packaging-changing, or numerically ambiguous
THEN validation rejects the config as a model upgrade error.

#### Scenario: Approved DeepSeek graph uses only selected supply legs

WHEN config contains the approved DeepSeek pairs with `supply_deployments`
THEN validation accepts multiple supplies for `deepseek-v4-flash`
AND only the named deployments of each supply canonical become upgrade candidates
AND an overlapping pair on `deepseek-v4.1-flash` does not make
`deepseek-v4.1-flash-1017` a transitive candidate for `deepseek-v4-flash`.

#### Scenario: DeepSeek exception requires selected legs

WHEN an approved DeepSeek exception pair omits `supply_deployments`, names an
empty list, duplicates a leg, or names a deployment outside the supply canonical
THEN validation rejects the config as a model upgrade error.

#### Scenario: Unlisted speed variant cannot reach eco through an upgrade

WHEN `deepseek-v4.1-flash-1017` has a deployment whose upstream is
`deepseek-v4.1-flash-eco` and an explicit upgrade from
`deepseek-v4.1-flash-1017-fast` selects that deployment
THEN validation rejects the config because the ultimate request canonical is
not one of the approved eco request names.

#### Scenario: Approved request may select eco through an upgrade

WHEN an explicit upgrade from approved request canonical `deepseek-v4.1-flash`
selects the eco deployment under `deepseek-v4.1-flash-1017`
THEN validation accepts the selection because the ultimate request canonical
is on the eco allowlist.

#### Scenario: Genuine same-snapshot upgrade supply remains accepted

WHEN the same `deepseek-v4.1-flash-1017-fast` to `deepseek-v4.1-flash-1017`
upgrade selects a deployment whose upstream is `deepseek-v4.1-flash-1017`
THEN validation accepts the selection.

#### Scenario: Upgrade-only request with empty one-hop supply rejected

WHEN a model has no deployments and its explicit upgrade pairs resolve to
zero supply deployments (for example because the supply is itself
upgrade-only and the next hop does not count)
THEN validation rejects the config as unservable.

#### Scenario: Standard pairs reject an explicit empty leg selection

WHEN a standard same-line upgrade pair sets `supply_deployments = []`
THEN validation rejects the config as a model upgrade error, while omitting
the field keeps the legacy all-supply-deployments default.

#### Scenario: Unconfigured higher version still rejected

WHEN no explicit `[[model_upgrades]]` pair exists
THEN a deployment or route must not use a different numeric version to satisfy
a canonical model.

### Requirement: Configured catch-all route

The gateway SHALL optionally route unknown model IDs through a single model
named `*`, passing the requested ID unchanged to its deployments. The catch-all
SHALL have no aliases or allowed keys, SHALL require `upstream_model = "*"`,
and SHALL NOT appear in model discovery. Other models SHALL NOT use that upstream
model value. Only the catch-all MAY declare `exclude`, containing nonempty exact
IDs or prefixes with a single trailing `*`, matched ASCII case-insensitively.
The literal request model `*` SHALL always be unknown. Normal routing limits,
priority, retries, and stream-commit rules SHALL remain unchanged.

#### Scenario: Unknown ID routed to catch-all

WHEN an ID has no configured name or alias and is not excluded
AND a catch-all is configured
THEN the catch-all deployments receive the original requested ID.

#### Scenario: Excluded ID retains unknown-model error

WHEN an unknown ID matches an exact exclusion or case-insensitive prefix exclusion
THEN the gateway returns the existing unknown-model error without an upstream call.

#### Scenario: Known model never uses catch-all

WHEN a configured name or alias is requested
THEN only that model's deployments are eligible, even if they are exhausted
AND its existing allowed-key restrictions remain enforced.

### Requirement: Eligibility before ranking

The gateway SHALL skip a deployment that cannot serve right now — in cooldown,
reporting zero remaining limit, at its concurrency cap, past its configured
`expires_at`, or parked because the provider does not provision it — before
applying priority ordering. An expired or not-provisioned deployment SHALL
NOT consume an attempt or quota and SHALL NOT mark a transient upstream
failure; it stays ineligible until the config changes.

After a rate-limit strike's cooldown, the gateway SHALL admit at most one
request at a time to test recovery until a request succeeds or
`cooldown.max_ms` elapses from the cooldown deadline recorded for that
strike. Expired strikes SHALL neither gate admission nor increase the next
backoff. Strike expiry SHALL NOT shorten a cooldown or bypass any quota or
concurrency limit.

#### Scenario: Cooling-down deployment skipped

WHEN the top-priority deployment is in cooldown
THEN the request goes to the next eligible deployment regardless of priority.

#### Scenario: Stale rate-limit strike does not gate recovery

WHEN a deployment has no further rate-limit response or success by
`cooldown.max_ms` after its strike's cooldown deadline
THEN the stale strike does not restrict concurrent admission, and the next
unhinted rate limit starts at the default backoff.

#### Scenario: Expired promo deployment skipped

WHEN a deployment's `expires_at` timestamp is in the past
THEN it is skipped as permanently ineligible, even if it has quota left
AND its last update to config or a reload is what restores it.

#### Scenario: Expired deployment reports its end

WHEN an operator reads deployment state
THEN each deployment exposes its `expires_at` and whether it has expired.

#### Scenario: Unprovisioned deployment skipped

WHEN a deployment is parked because the provider reported no API allowance
THEN it is skipped as permanently ineligible until the next config reload,
while sibling deployments on the same credential stay eligible.

#### Scenario: Request cannot be converted for the first deployment

WHEN a request uses a feature the selected deployment's adapter cannot convert
THEN the gateway skips that deployment without consuming an attempt or quota
or recording an upstream failure, and considers the next deployment.

#### Scenario: Conversion rejected even by rate-limited deployments

WHEN no eligible-format deployment can convert the request, including those
temporarily rate-limited
THEN the gateway returns an invalid-request error rather than a rate-limit error.

### Requirement: Per-leg non-stream output token limit

A deployment MAY declare `nonstream_max_output_tokens` when its upstream
deterministically rejects non-streaming requests that ask for more output
tokens than a cap. The gateway SHALL skip such a deployment, without consuming
an attempt or quota, for requests that are non-streaming and carry a larger
`max_output_tokens`; the request then considers the next deployment. Streaming
requests and requests without an output-token ask SHALL NOT be skipped by this
rule, because the upstream cap does not apply to them. The limit is per-leg
only: there is no model-capability fallback, and a zero value is invalid.

#### Scenario: Oversized non-stream request skips the capped leg

WHEN a leg declares `nonstream_max_output_tokens = 65536`
AND a non-streaming request carries `max_tokens` above 65536
THEN that leg is skipped without an upstream call, is attributed an
`output_token_limit` skip, and the next eligible deployment is tried.

#### Scenario: Streaming request exempt from the cap

WHEN a streaming request carries `max_tokens` above the leg's
`nonstream_max_output_tokens`
THEN the leg stays eligible for that request.

#### Scenario: Uncapped or within-cap requests unaffected

WHEN a non-streaming request carries no `max_tokens`, or one at or below the
leg's `nonstream_max_output_tokens`
THEN the leg stays eligible for that request.

### Requirement: Quota window tracking

The gateway SHALL model each periodic quota as a window bound to a
(credential, quota-family) pair, tracking its reset time — provider-reported
resets are authoritative even beyond the configured cooldown cap — the
remaining amount, and whether the current window has started but seen no
usage. An exhausted window SHALL park its deployments until the reset rather
than dropping or hammering them. A reset window with no recorded usage SHALL
be treated as full allowance. Daily caps, per-minute limits, and expiry dates
on free deployments SHALL be tracked the same way, so a temporarily exhausted
leg is never pruned for today's exhaustion alone.

For an OpenAI chat request the token estimate charged to these windows is
`ceil(counted prompt bytes / 4)` plus any explicit output-token cap, except
that the input part has a floor of 5 estimated tokens. That floor is the
shared minimum OpenAI chat admission cost: it covers message framing and
tokenizer overhead the byte estimate cannot see, and every component that
asks whether a minimal chat could be admitted SHALL use it rather than a
hypothetical one-token request.

An account-wide cap SHALL be declared once as a named `[[shared_quotas]]`
family (rpm/rpd/tpm/tpd and fixed windows, positive values) and bound per
deployment with `shared_quota = "<name>"`. Legs that name the same family draw on one set of
windows within the family's scope — the leg's credential, or provider plus
base URL for anonymous legs, approximating a per-IP allowance — even when the
legs serve different upstream models, so two OpenRouter `:free` legs on one
key admit 50 requests a day in total, not 50 each. Legs that do not bind the
family are never throttled by it, so a paid leg sharing the credential is
unaffected. Cooldowns, inflight counts, and limit strikes stay per-deployment;
only the quota windows are shared.

An operator-supplied USD credit ceiling MAY instead be declared as a named
`[[credit_pools]]` entry and bound with the same `shared_quota = "<name>"`
field. Credit-pool names are distinct from shared-quota names. A pool is
scoped like a shared-quota family — by credential, or by provider plus base
URL for anonymous legs — and carries only trusted synthetic input:
`budget_micros`, `reserve_micros_per_request`, `reset_at`, and `valid_until`.
The gateway SHALL NOT infer a provider ledger shape or refresh the input from
an undocumented upstream API. If any of budget, reset, or freshness input is
absent, or the current time has reached `reset_at` or `valid_until`, admission
SHALL fail closed before any upstream call. Otherwise the gateway SHALL
reserve `reserve_micros_per_request` atomically with admission, so concurrent
requests cannot reserve the same budget twice; reservations are a conservative
upper bound until the operator supplies fresher input. A credit denial or a
quota/credit-limit response on one pool SHALL stop that request from falling
through into another credit pool in the same account scope, while an explicit
request for a model bound only to the unaffected pool may still use it.
Transient upstream failures keep the existing short failover behavior and do
not by themselves poison another pool.

#### Scenario: Missing credit input fails closed

WHEN a deployment binds a credit pool whose trusted budget, reset, or
freshness input is absent
THEN the gateway rejects the request before any upstream call instead of
inferring a provider ledger.

#### Scenario: Concurrent credit admission is atomic

WHEN two requests concurrently enter deployments bound to one credit pool
whose remaining trusted budget admits only one reservation
THEN at most one request reserves the budget and reaches upstream.

#### Scenario: No credit-pool fallthrough

WHEN one credit pool is exhausted or reports a quota/credit limit
AND another deployment for the same requested model is bound to a different
credit pool on the same account scope
THEN that request does not reserve or spend the second pool as a fallback.

#### Scenario: Shared free-tier cap across models

WHEN two deployments on one credential serve different upstream models but
bind the same `shared_quota` family
THEN a request through one counts against the other's remaining allowance.

#### Scenario: Sibling leg outside the family

WHEN a third deployment on the same credential does not set `shared_quota`
THEN the family's drained window never throttles it.

#### Scenario: Parked leg revives at reset

WHEN a deployment's daily-quota window resets at UTC midnight
THEN it is skipped until the reset and becomes eligible again afterwards.

#### Scenario: Fresh window counts as full

WHEN a credential's weekly window has reset but recorded no usage yet
THEN the gateway ranks it as holding its full allowance rather than assuming
it is spent.

### Requirement: Fixed anchored quota windows

A quota specification MAY carry fixed anchored windows — `fixed` entries with
`unit` (`requests` or `tokens`), `max`, `span_secs`, and an RFC 3339 `anchor`
written as a quoted string — for provider allowances that reset at a
wall-clock boundary: antigravity-style weekly windows, UTC-midnight daily
allowances, calendar-style monthly caps. Window boundaries are
`anchor + k × span_secs` for integer k, so the anchor pins the phase rather
than the first use. Usage accumulates within the current window and resets
wholesale at the boundary: the full budget is available immediately after a
reset, unlike the sliding `rpm`/`rpd`/`tpm`/`tpd` windows, which ration it
back as usage ages out. `max` and `span_secs` SHALL be positive. Concurrent
admissions SHALL choose the fixed window after acquiring the window lock, and
window indices SHALL be monotonic: a timestamp captured before a boundary but
charged afterward counts in the current window and cannot erase charges already
made there. Where the provider's window shape or phase is unknown, the sliding
windows remain the conservative choice — a sliding span never admits more in
any interval of that length than its cap, whatever the provider's real
boundaries.

A leg MAY stop short of a fixed window's `max` by a `park_at_percent`
below 100, so a window whose crossing bills the account is not spent to
the last unit. The park point SHALL never be zero while `max` is positive,
whatever the percentage: 90 percent of a one-cent spend window parks at
one cent, not none, and a `park_at_percent` of 0 parks a positive cap at
its first unit rather than closing a window that still has room. A `max`
of 0 parks at 0.

A leg's own fixed windows are normally soft: a request larger than the whole
window is admitted to an idle leg rather than refused, so an undersized
quota cannot idle a deployment. Two kinds are ceilings instead, and a
request that does not fit an empty one SHALL be refused before any upstream
call: a spend window (`usd_cents`), wherever it is configured, and a fixed
TOKEN window on a leg whose billing is `free`. Free supply is an allowance
the provider cuts off, so a request larger than the whole allowance must
never reach the upstream; a billed leg's token window stays soft. A
credential's fixed windows are hard in all units, as before.

The bindings of one route (same provider, credential, endpoint, upstream
model and quota) share one set of route-local windows, and SHALL read that
set one way: when any binding of the route is free, its fixed token windows
carry the free-leg ceiling, and a free-only request is refused before any
upstream call whichever binding was built first. A billed binding reads the
same windows as soft, as the next paragraph says. The importer and the
gateway SHALL NOT split a route's windows by billing, which would double the
route's allowance.

#### Scenario: Billed binding built before a free binding on the same route

WHEN a route has a billed binding and a free binding, the billed binding is
built first, and a free-only request needs more tokens than the route's
whole fixed token window
THEN the request is refused before any upstream call with no attempt made,
exactly as it would be if the free binding had been built first.

#### Scenario: Weekly window front-loads after reset

WHEN a credential carries a fixed weekly window anchored at the provider's
reset and the window boundary passes
THEN its legs may spend the whole weekly budget at once rather than waiting
for last week's usage to age out of a sliding window.

#### Scenario: Mid-window budget enforcement

WHEN usage within the current fixed window reaches `max`
THEN further requests skip the window's deployments until the next boundary,
and the reported retry time is that boundary.

Token windows (`tpm`, `tpd` and fixed `tokens` windows) SHALL settle to the
upstream's reported usage the same way spend windows do: once a response
reports input and output tokens, the admission estimate is withdrawn from the
window it was charged in and the reported total is charged instead. A
request that omitted its output limit is charged only its input at admission,
so without the settle a free daily allowance could be overrun by output the
estimate never saw. A response without both counters leaves the estimate in
place.

#### Scenario: Generated tokens count against a free daily allowance

WHEN a leg's `tpd` is 10,000, a request is admitted on a 1,000-token estimate,
and the upstream reports 1,000 input and 8,000 output tokens
THEN the window holds 9,000 tokens, and a 2,000-token request skips the leg
until the window has room.

#### Scenario: Request larger than a free leg's token allowance

WHEN a leg with `billing = "free"` carries a fixed `tokens` window with
`max = 1000` and its window is empty, and a free-only request needs 2000
tokens
THEN the request is refused with zero attempts, the upstream is not called,
and the same request against a billed leg with the same window is admitted.

### Requirement: Quota-expiry-first priority

Among eligible deployments the gateway SHALL order by:

1. Quota that expires: sooner expiry first, since unused allowance is lost.
2. Refill period: shorter refill cycles before longer ones.
3. Free before paid when the above are equal.

#### Scenario: Expiring quota preferred

WHEN deployment A's quota expires in 1 hour and deployment B's resets daily
THEN A is tried first.

A deployment MAY declare `priority_boost` (default `0`) with
`priority_boost_until` (an RFC 3339 timestamp) to rank by a quota deadline
the provider cannot report: while the timestamp is in the future the
deployment competes at its boost value instead of `priority`; once it passes
the deployment reverts to `priority` and stays eligible. `priority_boost`
without `priority_boost_until` SHALL be rejected at parse.

#### Scenario: Deadline boost promotes then reverts

WHEN a priority-1 deployment boosts to -1 until a future timestamp
THEN it outranks a priority-0 deployment until that time
AND reverts to the configured order afterward.

### Requirement: Remaining-amount scoring

The gateway SHALL score expiring-quota deployments by remaining amount
relative to time until expiry, not expiry time alone.

#### Scenario: Nearly empty quota deprioritized

WHEN a deployment expires soon but has almost no quota left
THEN a fuller deployment with a slightly later expiry may outrank it.

### Requirement: Cache-aware spread across same-level routes

Within one effective priority level, the gateway SHALL spread distinct cache
keys across the eligible deployments instead of concentrating all traffic on
one leg. The same cache key SHALL start at the same deployment while it remains
eligible, so repeated or prefix-sharing requests keep warm provider caches;
different cache keys spread across the same-level deployments. A cache key is
built from the hashed end user or client-key fingerprint when present plus
stable prompt/session material such as system instructions, never the changing
conversation tail alone; unparsable formats fall back to stable leading body
bytes. When no cache key exists, same-level deployments SHALL rotate so traffic
still spreads. Eligibility, quota, cooldown, quality, and free-before-paid ordering still outrank affinity: a saturated or degraded
deployment spills to the next eligible same-level deployment before any lower
level is considered.

#### Scenario: Prompt-prefix affinity within a spread group

WHEN two deployments at the same effective priority can serve a model
THEN requests sharing a cache key start at the same deployment while it is eligible
AND requests with different cache keys spread across those deployments.

#### Scenario: Saturation overrides affinity

WHEN the cache-affine same-level deployment is cooling down or out of quota
THEN the request tries another eligible same-level deployment before falling
through to a lower-priority level.

### Requirement: Quality floor

The gateway SHALL deprioritize a deployment whose observed latency or error
rate degrades, even for the same model.

#### Scenario: Degraded deployment ranked lower

WHEN two deployments serve the same model and one's error rate rises
THEN the healthier deployment is preferred until the degraded one recovers.

### Requirement: Paid deployments last

The gateway SHALL use paid deployments only when free and subscription quota
is exhausted, and only within a configured cost cap.

#### Scenario: Paid fallback at the end

WHEN every free deployment is ineligible and a paid deployment remains
THEN the request goes to the paid deployment only if the cost cap allows.

### Requirement: Revenue-aware capacity

For deployments that also serve CheaperInference, the gateway SHALL preserve
quota for models that sell well instead of spending it on low-value traffic.

#### Scenario: High-selling model keeps quota

WHEN a deployment's quota is shared between a high-selling model and a
low-value one
THEN the low-value model is deprioritized first as quota runs low.

### Requirement: Selection phases are explicit

Deployment selection SHALL follow the `Select` → `Admit` → `Build` → `Gate` →
`Send` phases of `machine::State`; a cooldown that appears during `Build` SHALL
send the request back to `Select` without consuming an attempt.

When `Build` fails because credential material is unavailable, no request has
reached upstream. The gateway SHALL try at most one credential refresh, then
rebuild before `Gate`. An admission already held for that unsent build SHALL
be preserved across the refresh, so the same first upstream send is not
charged a second quota admission; a conversion deployment that has not yet
admitted still admits once after a successful build. A refresh after an
upstream send remains a new upstream send and SHALL re-enter admission. If the
refresh fails, or the credential still has no usable material after it, the
credential SHALL be treated as fatally unavailable for routing: it is disabled,
the candidate counts as unavailable rather than invalid input, and the request
considers the next candidate instead of returning an internal error.

#### Scenario: Cooldown set during build

WHEN a deployment enters cooldown while its request is being built
THEN `Gate` skips it without an attempt and the next candidate is considered.

#### Scenario: Build-time auth refresh recovers with one-request quota

WHEN building fails because credential material is unavailable, the credential
refreshes successfully, and the deployment has only one request of quota left
THEN the original unsent admission covers the first upstream send
AND the recovered deployment can serve without being rejected by a second
admission for the same send.

#### Scenario: Build-time auth failure falls back as unavailable

WHEN the refresh fails or credential material remains unavailable after it
THEN the credential is disabled, the candidate is unavailable, and the request
tries the next candidate rather than returning an internal error.

#### Scenario: Auth outage plus unsupported conversion is exhaustion

WHEN one candidate is unavailable after build-time auth failure and every
remaining candidate rejects the request as an unsupported conversion
THEN the gateway reports candidate exhaustion rather than invalid input.

### Requirement: Live Devin catalog

The gateway SHALL refresh `devin models` at most once per 60 seconds and cache
the last successful result. A failed refresh SHALL NOT discard a loaded catalog.
While no catalog has loaded, configured names SHALL be listed unchanged. Chat,
messages, and responses requests SHALL NOT wait on a refresh.

`GET /v1/models` SHALL omit a configured name or alias only when every
deployment of that model is `devin_acp` and none of their `upstream_model`
values are in a successfully loaded catalog. It SHALL NOT add an id that the
config does not name. A new public name appears only after import or a config
reload.

On the request path the gateway SHALL skip a `devin_acp` deployment whose
`upstream_model` is absent from a loaded catalog the same way it skips a cooled
deployment, so another deployment of the same model can run. It SHALL NOT
substitute a different model. If none remain, it SHALL return the existing
exhausted error.

#### Scenario: Stale Devin id omitted after a successful load

WHEN the catalog loads successfully and does not contain the only upstream id
of a `devin_acp` model
THEN that model and its aliases are absent from `GET /v1/models`
AND an id present only in the catalog is not listed.

#### Scenario: Failed load keeps configured names

WHEN the catalog has never loaded and a refresh fails
THEN `GET /v1/models` still lists every configured name and alias.

#### Scenario: Stale deployment skipped

WHEN a loaded catalog lacks a `devin_acp` deployment's upstream id
AND the same model has another deployment whose upstream id is in the catalog
THEN the request skips the stale deployment without invoking it
AND the other deployment can serve.

#### Scenario: All Devin deployments stale

WHEN every deployment of the requested model is a stale `devin_acp` deployment
THEN the gateway returns the existing exhausted error
AND does not route the request to a different model.

### Requirement: Adaptive free-leg advertising

A client key whose `key_policies` entry sets `free_only = true` SHALL, outside
its `billed_allow` exceptions, be
advertised a canonical model only while at least one usable free
(non-billed) deployment exists for it, and SHALL never have a request routed
to a billed leg.
A usable free deployment is non-fallback, zero-cost, able to serve OpenAI
chat, and able to admit the shared minimum-cost OpenAI chat request when the
list is built: its credential is not disabled, it is not expired or parked as
not-provisioned, its upstream id is not absent from a loaded live catalog,
its context window fits that minimum-cost request, and it is not held out by
cooldown, quota, or concurrency state. Zero cost is read from the leg's
`billing` class together with its `balance_consuming` marker: a leg marked
`free` whose marker says the provider's meter draws a prepaid balance is
money, not allowance, so it SHALL NOT be advertised to such a key, SHALL
NOT count as structural free supply for its admission, and SHALL NOT be
selected for its request. The advertisement, the pre-routing unknown-model
gate and the routing prefilter SHALL ask that one question, so no
deployment name is listed by hand. A model
whose every leg is billed, or whose free legs are all unusable by that rule,
SHALL NOT appear in that key's `/v1/models` list, while a model shared
between free and billed legs stays listed as long as a usable free leg
remains. "Free" covers any leg with zero per-request cost — promotional
free tiers and subscription/plan-covered legs alike — and advertising SHALL
be recomputed automatically whenever deployment or runtime eligibility
changes, never maintained by hand. Keys without the flag see every
configured name their policy allows.

Outside its billed exceptions, requests from such a key SHALL be admitted only for a requested name
(canonical or alias, never the catch-all) with at least one free,
non-fallback deployment that config keeps eligible — it has not expired and
its credential does not start disabled unless an admin override has
re-enabled it until the next reload. A free deployment states an allowance
when any one of these holds: its own quota carries a sliding `tpm` or `tpd`
token cap, an anchored fixed token cap, or a priced spend cap; its
credential's quota does; the shared group it draws on does; or the credit
pool it draws on states a `budget_micros`. A credit pool without a budget
states no allowance, and request-only `rpm`/`rpd` caps state no token or
spend allowance. The load-time unknown-allowance list, free-only routing
rank, and the doctor's inventory SHALL read the allowance from these same
places, so they never disagree about a free leg. `/v1/models` and request
admission SHALL NOT refuse a free leg merely because its allowance is
unknown. A free leg that states no allowance SHALL remain offered to
free-only traffic; when runtime admission otherwise permits it, free-only
routing SHALL rank it after otherwise comparable free legs whose allowance
is stated, regardless of configured priority. The unknown-allowance list
remains the operator's cue to add the missing cap or drop the `free` mark.
A free-limit ledger row with an `account_requirement` is stronger than an
unknown allowance: until that row confirms `account_eligible = true`, the
account has no confirmed free offer. Free-only routing and `/v1/models`
SHALL treat the ledger's free legs as no free supply rather than as
last-resort unknown-allowance supply; a leg with no ledger row follows the
ordinary stated/unknown-allowance rule. Any other name, including one that
would only reach the catch-all, SHALL get the unknown-model 404
`model_not_found` before any upstream call, so the requestable set matches
what `/v1/models` can ever advertise and recomputes on every config load.
The refusal SHALL still be written to the request log as a zero-attempt
`unknown_model` row so demand for unserved names stays measurable.
Runtime parking (cooldown, quota, not-provisioned, an admin-disabled
credential) SHALL NOT withdraw admission: the model leaves `/v1/models`
while parked, its requests stay retryable (429), and both return without
a config change once a free leg is usable again.

A free leg that states no allowance SHALL count for a free-only request's
context limit because free-only routing can use it. A free leg whose missing
or stale trusted credit input makes admission impossible until the operator
corrects that input SHALL NOT count for the context limit. A free-only
request too long for every eligible free leg SHALL still fail as
`context_length_exceeded` at the eligible legs' largest context (so a
client that allows middle-out truncation can shrink and retry), never as
all-candidates-exhausted merely because a wider leg would have fit it.

#### Scenario: Wider free leg without an allowance can serve

WHEN a free-only key requests 2000 tokens, one free leg with a stated
allowance has a 1000-token context and another free leg with no stated
allowance has a 10000-token context
THEN the request fails over to the wider unknown-allowance leg instead of
failing at the narrower stated leg, with or without middle-out allowed.

#### Scenario: Unconfirmed account requirement is not last-resort free supply

WHEN a free leg is metered by a ledger row that states an
`account_requirement` and that row has no confirmed `account_eligible = true`
THEN free-only routing does not call the leg, even when no confirmed free
sibling remains, and a confirmed account makes the leg free supply again.

The same rule SHALL cover the retry hint. A free leg with no stated
allowance is a recovery candidate by the same runtime rules as any other
eligible leg. When a stated free leg's allowance is spent and an
unknown-allowance sibling is idle, the request SHALL fail over to that
sibling rather than wait for the stated leg's reset. A parked
unknown-allowance free leg SHALL lend its park's end to the retry hint
because a retry at that instant can use it.

#### Scenario: Idle free leg without an allowance serves after the stated leg is spent

WHEN a free-only key's stated free leg has spent its fixed token allowance
and a free sibling with no stated allowance is idle
THEN the follow-up request is sent to the sibling instead of waiting for
the stated leg's reset.

#### Scenario: Parked free leg without an allowance waits for the park

WHEN a free-only key's only fitting free leg states no allowance and a
budget guard has parked it
THEN the request is exhausted with `attempts = 0` and a `retry_after` that
waits for the park's end, never as `context_length_exceeded` because the
billed legs are narrower, and a retry after the park ends can use the leg.

#### Scenario: Parked free leg with an allowance waits for the park

WHEN a free-only key's only fitting free leg states an allowance and a
budget guard has parked it until a reset an hour away
THEN the request is exhausted with `attempts = 0` and a `retry_after` that
waits for the park's end, and never as `context_length_exceeded` because
the billed legs are narrower.

#### Scenario: Billed-only model hidden from a free-only key

WHEN every deployment of a model is billed and the key has no exception for it
THEN a free-only key's `/v1/models` omits it and its requests get 404
`model_not_found` without an upstream call.

#### Scenario: A leg marked free that the meter prices is no free supply

WHEN a name has one leg marked `free` with `balance_consuming = true` and one
unmarked free leg
THEN a free-only key's `/v1/models` lists the name with only the unmarked leg
usable, its request never reaches the metered leg and the routing prefilter
records `free_only_balance_consuming` for it, and when the metered leg is the
name's only free leg the key gets 404 `model_not_found` whose record names the
candidate, while `billing = "included"` capacity still serves the key.

#### Scenario: Parked free leg keeps admission

WHEN a model's only free deployment is parked at runtime
THEN a free-only key's `/v1/models` omits it, its requests get a retryable
429, and both recover when the leg is usable again.

#### Scenario: One free leg keeps the model listed

WHEN a model has one free deployment alongside billed ones
THEN it stays advertised to a free-only key, and requests use the free leg
first.

#### Scenario: Expired plan leg stops counting

WHEN a model's only free deployment draws on a disabled credential
THEN the model drops out of a free-only key's `/v1/models` list until a
usable free leg returns.

#### Scenario: Free leg on a budgeted credit pool states an allowance

WHEN a model's only free deployment states no cap of its own and draws on a
credit pool that sets `budget_micros`
THEN it stays off the load-time unknown-allowance list, appears in a
free-only key's `/v1/models` list, and its requests reach the upstream.

#### Scenario: Free leg on an unbudgeted credit pool fails closed without becoming unknown

WHEN a model's only free deployment states no cap of its own and draws on a
credit pool with no `budget_micros`
THEN it is on the load-time unknown-allowance list and ranks below free legs
with a stated allowance, but the missing credit input still fails closed: it
does not appear in a free-only key's `/v1/models` list while unusable, and a
request gets the retryable credit refusal before any upstream call rather
than the unknown-model 404. That refusal carries no `Retry-After` hint from
the missing input itself, because time alone cannot correct it. A missing or
stale credit leg skipped before credit admission, for example by an ordinary
route cooldown, SHALL NOT lend that unrelated recovery instant as
`Retry-After` either.

#### Scenario: Exhausted free leg stops counting

WHEN a model's only free deployment cannot admit even a minimal request
because its quota or cooldown is active
THEN the model drops out of a free-only key's `/v1/models` list until that
leg or another usable free leg can admit again.

### Requirement: Billed-model exceptions for free-only keys

An exact, case-sensitive requested name in a free-only key's `billed_allow`
list SHALL be advertised and may route to billed legs when the name is
configured and has a billed deployment. Aliases SHALL require separate list
entries. Routing SHALL try eligible free legs before billed legs, preserving
priority within each group. The exception SHALL NOT override normal access rules or deployment
eligibility checks, allow the catch-all to match an unknown name, or opt the
key into owned-subscription legs. An explicit `x-llmux-free-only: true` SHALL
disable the exception for that request, including model listing.

#### Scenario: Only the explicitly listed billed name is admitted

WHEN a free-only key lists a configured billed-only name in `billed_allow`
THEN its `/v1/models` includes that name and a request may use its billed leg
AND the key does not gain billed access through an unlisted alias or a
request with `x-llmux-free-only: true`.

### Requirement: Owned subscription capacity behind free-only keys

A deployment MAY set `billing = "owned_subscription"` for capacity of a
flat-rate subscription the operator owns. Such a leg is not free: the
`x-llmux-free-only` header and a free-only key without the opt-in SHALL skip
it exactly like a billed leg, and `GET /v1/models` SHALL keep labelling a
model `billed` unless every non-fallback leg is `free`, so probes and sweeps
never spend the subscription. A free-only key whose policy sets
`owned_subscription = true` SHALL treat owned-subscription legs as usable for
routing and for adaptive free-leg advertising, unless the request itself
carries `x-llmux-free-only: true`: that explicit header SHALL override the
key's opt-in for both routing and `GET /v1/models`, and a `GET /v1/models`
carrying it SHALL list only models with a usable free leg, whatever the key.
On an OpenAI-compatible owned leg, the client spend knobs that free legs drop
(`models`, `plugins`, `provider`, `service_tier`, `web_search_options`,
`route`, and the whole `extra_body` object, whose nested `models` and `route`
reach an aggregator as the same knobs)
SHALL also be dropped. The same list SHALL be dropped on every
`billing = "free"` leg, top-level `route` and the whole `extra_body` object
included, so a nested fallback can never spend on a free deployment. The opt-in SHALL NOT change
which canonical model a leg serves: an owned leg configured under one model
never serves a request for another.

#### Scenario: Probe never reaches an owned leg

WHEN a model's only leg is `owned_subscription`
THEN a free-only key without the opt-in, and any request carrying
`x-llmux-free-only: true`, neither sees it in `/v1/models` nor reaches
upstream, while the opted-in key is advertised and served the model.

#### Scenario: Explicit free-only header overrides the opt-in

WHEN the opted-in key sends `x-llmux-free-only: true`
THEN an owned-only model is neither listed by `/v1/models` nor reaches
upstream; with the header absent or `false` the key's opt-in applies.

#### Scenario: Opt-in does not cross model identity

WHEN the opted-in key requests a model whose only leg is billed, while an
owned leg exists on a different version of that family
THEN the request fails without an upstream call.

#### Scenario: Nested spend knobs never reach a free upstream

WHEN a free, included or owned-subscription leg receives `route` or
`extra_body` with client fallback models
THEN the upstream body carries neither field, while an identically configured
billed leg keeps them.
