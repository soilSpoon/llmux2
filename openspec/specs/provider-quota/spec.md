# provider-quota

## Purpose

How llmux2 classifies upstream exhaustion, what scope a cooldown covers, and
how quota exhaustion differs from models a credential is not allowed to serve.
The goal: a credential or quota family that is exhausted parks itself until its
documented reset instead of burning attempts, and unrelated legs keep serving.

## Requirements

### Requirement: Three exhaustion classes

Upstream failures SHALL classify into three classes with distinct handling:

- `RateLimited` — transient per-model or per-minute limits; cools the
  deployment only, honoring a `Retry-After` hint else exponential backoff.
  An HTTP 200 whose body carries an error with an overload marker and no
  explicit status is rate limited; an explicit status in the body still wins.
- `QuotaExhausted` — a billing-period or quota-window exhaustion; cools the
  quota scope (below) until the reported or derived reset.
- `NotProvisioned` — the credential's plan does not cover the model (e.g.
  morph "no API allowance"); disables that deployment until config reload,
  never retries, and never cools the credential — other models on the same
  credential are unaffected.

#### Scenario: Per-minute vs per-day

WHEN a Google QuotaFailure reports a per-minute violation
THEN the deployment cools briefly; when it reports `perDay`, the quota scope
cools until the provider's reset.

#### Scenario: Not provisioned

WHEN morph answers "no API allowance" for an out-of-plan model
THEN that deployment stops receiving candidates immediately while the morph
credential keeps serving in-plan models.

### Requirement: Cooldown scope is (credential, quota family)

Exhaustion SHALL park the quota window that actually drained — identified by
credential plus the provider's quota family — not the whole credential and not
one deployment. Providers define families: antigravity reports per-family
weekly windows (`gemini_weekly`, `claude_gpt_weekly`, `argon_weekly`); a single
family's exhaustion leaves other families on the same account serving.

#### Scenario: Family isolation on antigravity

WHEN an antigravity account exhausts `gemini_weekly`
THEN its gemini legs cool until the weekly reset while its claude legs keep
serving on `claude_gpt_weekly` budget.

#### Scenario: Whole-account exhaustion

WHEN a provider's quota is account-wide (Cloudflare daily neurons, Morph
Ultra daily allowance)
THEN the family is the account itself and every leg on the credential cools.

A `QuotaExhausted` from a signature with no quota family (OrcaRouter's free
window) falls back to the credential scope, so the credential and every leg
sharing it — its other quota families and paid legs included — park until the
reset. A deployment only moves on to its next priority group when its
`fallback_on` lists the resulting error kind (here `QuotaExhausted`); the
default configuration is unchanged.

### Requirement: Authoritative resets may exceed the backoff cap

A provider-reported reset (`reset_at`, reset headers, or a documented fixed
boundary like Cloudflare's or Morph Ultra's UTC-midnight reset) SHALL be
honored up to `cooldown.quota_max_ms` (default ~32 days), independent of the
exponential backoff cap `cooldown.max` that governs unhinted 429s.

#### Scenario: Morph Ultra daily allowance

WHEN Morph reports 429 `ultra_daily_budget_exceeded` for the account-wide
Ultra daily allowance
THEN the credential's quota scope parks until the next 00:00 UTC instead of
cooling only one deployment as a transient rate limit.

#### Scenario: Runcrate weekly free allowance

WHEN Runcrate reports 429 `free_allowance_used` without an exact reset
THEN the credential's workspace quota scope parks until the next Monday
00:00 UTC; when `error.free_tier.resets_at` is present, that exact provider
reset is authoritative. A reset already in the past means the allowance is
immediately available again; a missing or malformed timestamp falls back to
the weekly boundary.

#### Scenario: Monthly quota

WHEN a provider reports monthly quota exhaustion
THEN the credential parks until the next monthly boundary instead of
re-probing every `cooldown.max`.

#### Scenario: OrcaRouter free window

WHEN OrcaRouter answers 429 `code: free_rate_limited` with
`metadata.reason: err_free_rate` and `retry_after_seconds` naming the seconds
left in a per-minute or UTC-daily free window
THEN the leg parks until exactly that instant, even when it lies beyond
`cooldown.max`, rather than retrying inside the still-closed window. Only
`metadata.retry_after_seconds` or a standard `Retry-After` ends that window;
generic reset hints (`x-ratelimit-reset`, `x-ratelimit-reset-requests`,
`x-ratelimit-reset-tokens`, `retry-after-ms`) describe a transient throttle and
never park the credential. A 429 with the same reason and no window-end value
is upstream free-capacity saturation and cools only that deployment, keeping
any generic hint as its backoff. `metadata.reason:
err_free_access_denied` parks only that leg as `NotProvisioned`, so the
credential's other quotas and paid legs keep serving, and
`metadata.reason: err_free_prompt_cap` on a 400 stays a non-retryable bad
request. An unknown `metadata.reason` keeps the generic 429/400 behaviour.

### Requirement: Provider signature catalog

Each adapter SHALL map its provider's exhaustion signatures to the classes
above. Current catalog, from observed traffic; rows marked legacy are retained
parser behavior rather than current provider evidence:

| Provider | Signature | Class | Reset |
| --- | --- | --- | --- |
| Cloudflare Workers AI | 429 with `errors[].code: 4006` | QuotaExhausted (account) | next UTC midnight |
| Gemini API | QuotaFailure `perDay` violations | QuotaExhausted | retryInfo delay / daily reset |
| Morph | 429 `ultra_daily_budget_exceeded` (Ultra daily allowance) | QuotaExhausted (account) | next UTC midnight |
| 100milionseek | 429 `daily_quota_exceeded` (daily free quota), any case/separator | QuotaExhausted (account) | `Retry-After` when present, else next UTC midnight |
| Legacy monthly-plan providers | "monthly quota exceeded" | QuotaExhausted (account) | next month UTC |
| Morph | "no API allowance" | NotProvisioned | config reload |
| Antigravity | 429 RESOURCE_EXHAUSTED | QuotaExhausted (family) | weekly window end |
| Credit relays | `insufficient_credits` / 402 credits | QuotaExhausted (account) | unknown; park to quota_max |
| IteraCompute | "capacity temporarily exhausted" | RateLimited | backoff |
| freemodel and other OpenAI-compatible | HTTP 200 whose body carries an error with an overload marker (`overloaded_error`, `empty_answer`) and no explicit status | RateLimited | backoff, following `Retry-After` when present |
| runcrate (free tier) | 429 code `free_allowance_used`, any case/separator | QuotaExhausted (workspace) | `error.free_tier.resets_at`, else next Monday 00:00 UTC |
| OrcaRouter (free tier) | 429 code `free_rate_limited`, `metadata.reason: err_free_rate`, plus `metadata.retry_after_seconds` or standard `Retry-After` | QuotaExhausted (free window) | stated seconds, up to `quota_max`; generic reset headers stay transient |
| OrcaRouter (free tier) | 429 code `free_rate_limited`, `metadata.reason: err_free_rate`, without either window-end value | RateLimited | backoff, keeping any generic reset hint |
| OrcaRouter (free tier) | 429 code `free_rate_limited`, `metadata.reason: err_free_access_denied` (`retryable: false`) | NotProvisioned | config reload |
| OrcaRouter (free tier) | 400 code `free_rate_limited`, `metadata.reason: err_free_prompt_cap` | BadRequest, never retried | n/a |
| Generic | `Retry-After`, `x-ratelimit-remaining{,-requests}: 0` + reset | RateLimited / QuotaExhausted | header |
| IETF window | `x-ratelimit-{limit,remaining,reset}` (AI Horde) | RateLimited / parked on `remaining: 0` | epoch or delta-seconds header |

When OpenAI-scoped and generic window headers are mixed, the generic
`x-ratelimit-remaining` SHALL be only the fallback request counter: an
explicit healthy `x-ratelimit-remaining-requests` must not be overridden, so
an exhausted scoped token window still selects `x-ratelimit-reset-tokens`.

New signatures SHALL be added here with the code change that parses them.

### Requirement: Daily internal-spend guard on shared allowances

When an account allowance is shared with traffic that bypasses the gateway
(for example a Morph Ultra key that cheaperinference also sells directly), a
`[[budget_guards]]` entry SHALL poll the account's per-model usage for the
current UTC day (free metadata, never inference), attribute the rows named in
`external_models` to the outside traffic, and price every other row at the
configured list prices (uncached input, cache-read input, output per 1M
tokens). Rows the provider bills outside the shared allowance (Morph
`includedInPlan: false`) SHALL NOT count. When that internal spend reaches
`internal_budget_usd`, every
deployment on the guard's credential plus its listed extra `deployments`
SHALL be skipped with reason `budget_parked` until the next 00:00 UTC, and
SHALL serve again at that instant without operator action. A park is never
shortened by a later decision on the same day and is never a removal.

The guard SHALL fail open: a failed fetch, a body without today's row, or an
internal row with tokens but no configured price creates no new park. A park
already decided for the current UTC day SHALL be re-applied on every poll,
including after `/admin/reload` rebuilds routing state. Errors and logs SHALL
NOT carry credential values.

#### Scenario: Outside traffic alone

WHEN today's usage is almost entirely the external `DeepSeek V4.1 Flash` row
and internal rows price below the budget
THEN the guarded legs keep serving.

#### Scenario: Personal Kimi use reaches the internal budget

WHEN internal rows such as `Kimi K3.1 Pro` price at or above
`internal_budget_usd`
THEN the Morph legs and the listed fallback legs skip as `budget_parked`
until 00:00 UTC, other legs on the fallback relay's credential keep serving,
and the next day's first poll below budget leaves them serving.

#### Scenario: Usage endpoint unavailable

WHEN the usage endpoint times out or answers non-200
THEN no new park is created, and a park decided earlier the same day stays.

### Requirement: Plan-allowance guard reads the provider's own remainder

When a plan's daily allowance is a dollar amount the provider reports
itself (Morph Ultra `ultraDailyAllowance`), a `[[budget_guards]]` entry with
`usage_format = "morph_ultra_allowance"` SHALL read the account's row for the
current UTC day — `limit`, `spent` as integer milli-dollars and the reset
instant — and treat `internal_budget_usd` as the reserve to keep: when
`limit - spent` is at or below the reserve, every deployment on the guard's
credential plus its listed extra `deployments` SHALL be skipped with reason
`budget_parked` until the provider's reset instant.

The guard SHALL fail closed. A `null` allowance (the key is not on the
plan), a failed fetch, a body that does not parse, a row for another day, or
a row whose reset instant has passed keeps the guarded legs closed until a
later poll reads a usable allowance. That park has no expiry of its own:
midnight does not lift it, and time passing does not either. A successful
read replaces it: an allowance above the reserve lifts the park at once, one
at or below the reserve parks the legs until the provider's reset instant.

Before the first read, routing state SHALL NOT offer the guarded legs: a
startup or `/admin/reload` that publishes an allowance guard parks its legs
until the first poll replaces that park.

#### Scenario: Reserve reached

WHEN the provider reports `$70.00` limit and `$61.00` spent with a reserve of `$10`
THEN the Morph legs skip as `budget_parked` until the reported reset, and the
first poll after the reset with a fresh row leaves them serving.

#### Scenario: Key not on the plan

WHEN the usage body says `ultraDailyAllowance: null`
THEN the Morph legs park, and stay parked across 00:00 UTC while the reads
keep failing, until a body with an allowance above the reserve lifts the
park without operator action.

#### Scenario: Restart before the first poll

WHEN the gateway starts or reloads with an allowance guard configured
THEN its legs skip as `budget_parked` until the first poll completes.

### Requirement: Multi-account providers stay independent

Sibling credentials for one provider (gemini keys, antigravity accounts) SHALL
cool independently; exhausting one account never parks another.

#### Scenario: Five gemini keys

WHEN one gemini key hits its daily limit
THEN its legs cool while the other four keys keep serving identical
deployments.

### Requirement: Quota state is observable

The admin deployment snapshot SHALL report, for every deployment, the
credential it serves and every bound quota window's span, unit, limit, live
spend, remaining headroom and reset time once used, alongside the cooled scope
and `cooldown_ms`. Shared windows SHALL appear on each deployment that draws on
them, matching their real scope. Monitoring and alerting then report "resets at
T" and "N left" instead of a generic failure.

### Requirement: No billed legs behind free-only paths

A credential whose plan covers only a subset SHALL declare the covered exact
upstream ids in `allowed_upstream_models`. Entries SHALL be nonempty, unique,
exact ids — never `*` — and llmux-config SHALL reject every deployment on that
credential whose `upstream_model` is absent from the list. Because the match is
exact and static, a catch-all deployment cannot use such a credential. Anything
out-of-plan relies on `NotProvisioned` only as a safety net, not as the primary
control. The `x-llmux-free-only` request flag SHALL keep excluding `billed`
legs.

#### Scenario: Morph plan boundary

WHEN the morph credential's reviewed Ultra scope is the DeepSeek plus Kimi
K3.1 subset — `morph-kimik31`, `morph-dsv41flash`, `morph-dsv41flash-1017`,
and privileged-access `morph-dsv41flash-abliterated` — rather than every id
Morph may mark with Ultra metadata
THEN a deployment on that credential naming `morph-kimik3`,
`morph-kimik3-fast`, `morph-kimik3-abliterated`, or any other out-of-scope
upstream model fails config validation, while the listed Kimi K3.1 and
DeepSeek ids load. Although the Ultra prose calls `morph-kimik3` a K3.1
alias, Morph's machine-readable catalog identifies it as `moonshotai/Kimi-K3`
rather than `moonshotai/Kimi-K3.1-Pro`; exact whitelisting SHALL prefer the
canonical `morph-kimik31` id over that ambiguous alias.

### Requirement: Included capacity is open to free-only paths

A deployment SHALL carry one of three billing classes. `free` is no-cost for
everyone. `included` is flat-rate capacity already paid for — a plan, a
subscription, or a benefit allowance — where one more request adds no cost
while the plan's own limits and expiry still apply. `billed` is metered
spend and keeps every rule it had under `x-llmux-free-only`. A free-only
request SHALL use free and included legs and never a billed one; it SHALL NOT
need a per-key opt-in for included legs. An included leg SHALL still follow
credential expiry, budget guards, and quota parking exactly as a billed leg
does, and after the plan parks it the request SHALL move on to its next
candidate as after any other quota park.

#### Scenario: Morph Ultra included models

WHEN the importer runs with the Morph Ultra opt-in on a keyed official Morph
connection
THEN it marks the legs for `morph-kimik31`, `morph-dsv41flash`, and
`morph-dsv41flash-1017` `billing = "included"`, keeps the metered
`morph-dsv41flash-abliterated` leg `billing = "billed"`, and orders the
included legs with the free ones ahead of billed legs.

### Requirement: Account guard for owned subscriptions

Every credential that an `owned_subscription` deployment uses SHALL have a
`[[subscription_guards]]` entry naming that `credential`, with positive
`concurrent`, `rpm`, `rph`, and `rpd`. Config SHALL reject an
`owned_subscription` deployment without a credential or without a guard for
its credential, a guard with a missing or zero field, a guard naming an
unknown credential, and a repeated credential. The guard SHALL bind every
deployment on the credential, whatever that deployment's own billing and
whichever key sent the request: they share one in-flight cap and one set of
hard sliding request windows per minute, hour, and day, and a refused
request SHALL NOT reach upstream. A rate limit returned by an
`owned_subscription` leg SHALL park every deployment on its credential until
the provider's `Retry-After` (capped by `cooldown.quota_max`) or, without a
hint, the strike backoff — never only the failing leg. This SHALL hold too
for a 429 that arrives inside a stream after the response committed; the
committed stream is never replayed.

#### Scenario: Concurrency belongs to the account

WHEN an owned subscription's guard sets `concurrent = 1` and one request is
in flight on one of its models
THEN a request for another model on the same credential is refused without
an upstream call.

#### Scenario: Hourly and daily ceilings

WHEN the guard's `rph` or `rpd` window is spent
THEN requests on any of the credential's deployments are refused until the
oldest admitted request leaves that window.

#### Scenario: A 429 parks the whole account

WHEN an owned-subscription leg returns 429 with `Retry-After: 120`
THEN a following request for a sibling model on the same credential is
refused without an upstream call, and served again after 120 seconds.

#### Scenario: A mid-stream 429 parks the whole account

WHEN an owned-subscription stream has sent content and then carries a 429
error frame
THEN a sibling model on the same credential is refused without an upstream
call until the response's `Retry-After` passes, or, without one, until the
strike backoff (starting at `cooldown.default_ms`) passes.

### Requirement: Account-wide concurrency from a credential quota

A credential's `quota` MAY declare a positive `concurrent` cap for providers
that limit in-flight requests per account (for example freemodel.in's 3).
Every deployment on the credential SHALL then share one in-flight counter:
when it is full a leg is refused without an upstream call and the request
falls back to the next eligible leg, whatever the leg's own billing or
model. Config SHALL reject a zero value. Where a `[[subscription_guards]]`
entry also caps the same credential, the tighter of the two caps SHALL
apply.

#### Scenario: Concurrency cap spans the account's models

WHEN a credential's `quota.concurrent` is 1 and one request is in flight on
one of its models
THEN a request for another model on the same credential is refused without
an upstream call, or served by a leg on another credential when one exists.

### Requirement: Account trips for owned subscriptions

An owned subscription is one person's account, so some upstream answers SHALL
stop all traffic to it. On any deployment whose credential has a
`[[subscription_guards]]` entry:

- A hard trip SHALL follow a fatal auth outcome (a 403, or a 401 whose token
  refresh fails) on a deployment that has not expired, or an error body that
  speaks about the account (`deactivated`, `suspended`, `banned`,
  `terms of service`, `terms of use`, `violat…`, `suspicious activity`,
  `unusual activity`, case-insensitive). Only the upstream's own words
  SHALL count: a JSON body's `error`, `errors`, `message`, `msg`, `detail`, `code`,
  `type`, `reason` and `error_description` strings (a non-JSON body as a
  whole), without spans quoted in `"…"`, `` `…` ``, or `'…'` (an apostrophe
  inside a word does not quote), so a request value the upstream quotes back
  cannot trip the account. A transient HTML firewall/WAF 403 page SHALL NOT
  count as the upstream's own account-warning evidence, even when its markup
  contains warning-shaped words. The credential SHALL be disabled at
  once, and when the guard names a `trip_file` the gateway SHALL write it
  with the credential id, a fixed reason label, and a timestamp, never
  upstream text or credential material; the label SHALL be `auth_failure` or
  `account_warning`. While that file exists the credential SHALL start
  disabled on every config load, so a reload, restart, or slot swap does not
  reopen it. Reopening SHALL take both steps: remove the file, then reload or
  restart. A trip seen by an executor (at load, at runtime, or as a marker
  that appeared after load) SHALL hold for that executor's lifetime, because startup builds no usable credential source
  for an account tripped at load.
- A soft trip SHALL follow the guard's `trip_429s`-th (default 3, positive)
  rate-limit or credential/account-wide quota answer within a sliding day:
  every deployment on the credential SHALL be parked for one day, after which
  it reopens without an operator, and the count SHALL restart. A
  deployment-scoped quota insufficiency SHALL NOT count toward the account
  trip because it does not prove the credential or its sibling deployments
  are exhausted.
- Each trip SHALL write one line to stderr naming the credential and the
  reason, for host alerting.

- The trip file SHALL be the authority while it exists, whoever wrote it:
  routing SHALL refuse the credential in every executor (including one
  loaded before the trip), the admin API SHALL refuse to re-enable it with
  409 `credential_tripped` naming the reload step (and the file only when
  the guard names a `trip_file`), and startup SHALL NOT contact the credential's
  OAuth token endpoint, so a revoked account cannot block the gateway.
- Errors inside an already committed stream SHALL count the same way: a
  rate-limit or credential/account-wide quota failure toward the soft trip, a
  fatal auth answer or account warning toward the hard trip. A fatal auth
  answer from a deployment that has expired SHALL NOT trip the account,
  inside a stream or not.

Config SHALL reject `trip_429s = 0` and an empty `trip_file`.

#### Scenario: A 403 trips the account across a restart

WHEN an owned-subscription leg returns 403 and the guard names a `trip_file`
THEN no key reaches any model on that credential, a gateway restarted from
the same config still refuses it without an upstream call, and after the
file is removed a restarted gateway serves it again.

#### Scenario: An ordinary bad request is not an account signal

WHEN an owned-subscription leg returns 400 for an unsupported parameter
THEN the credential stays enabled and no trip file is written.

#### Scenario: A quoted request value is not an account warning

WHEN an owned-subscription leg returns 400 with
`Unsupported parameter: 'banned_tools'`
THEN the credential stays enabled and no trip file is written.

#### Scenario: Firewall markup is not an account warning

WHEN an owned-subscription leg returns a transient HTML firewall/WAF 403
page whose markup mentions a rule violation or terms of service
THEN the credential stays enabled and no trip file is written.

#### Scenario: A trip without a trip file

WHEN a guard names no `trip_file`, its account trips, and an operator posts
`{"disabled": false}` for the credential
THEN the admin API answers 409 naming a reload or restart and no file.

#### Scenario: Three rate limits within a day

WHEN an owned subscription returns its third 429 within a day
THEN every model on the credential is refused without an upstream call for a
day, no trip file is written, and the account then serves again.

#### Scenario: Deployment-scoped insufficiency is not an account trip

WHEN an owned subscription repeatedly returns a quota refusal whose scope is
only the requesting deployment
THEN that deployment cools without counting those refusals toward `trip_429s`
or parking the whole credential, while credential-wide rate-limit and quota
answers still count.

#### Scenario: A revoked tripped account does not block startup

WHEN an owned subscription's trip file exists and its token endpoint refuses
every request
THEN the gateway starts without calling the token endpoint, and the account's
models are refused without an upstream call.

#### Scenario: The admin API cannot reopen a tripped account

WHEN the trip file exists and an operator posts `{"disabled": false}` for the
credential
THEN the admin API answers 409 and routing still refuses the credential.

#### Scenario: Limits inside committed streams

WHEN three streams on an owned subscription each commit text and then fail
with `usage_limit_reached` within a day
THEN every model on the credential is refused for a day.

#### Scenario: Rate limits spread over more than a day

WHEN three 429s arrive more than a day apart from the first
THEN the account is parked only until each `Retry-After`.

### Requirement: Codex plan usage limits

A 429 whose error `type` or `code` is `usage_limit_reached` (the ChatGPT Codex
backend's spent 5-hour or weekly plan window) SHALL be classified as quota
exhaustion, parked until the error's `resets_at` (unix seconds) when it lies
in the future and within the reset-hint cap, else until a retry hint or the
cooldown policy's estimate.
The same value inside a Responses stream's `response.failed` event, in
either `code` or `type`, SHALL be classified the same way.
### Requirement: Free-limit ledger

Each known free capacity SHALL be registered as data: scope (a credential id
or a `[[shared_quotas]]` family), cap, unit (`tokens`, `requests` or
`usd_micros`), reset (`daily_utc`, `weekly_utc`, `monthly_utc`, `at` or
`none`), optional `free_until`, and the source the number comes from.
A capacity whose cap is not published SHALL carry cap `0` and SHALL enforce
nothing; no cap SHALL be inferred.
A leg SHALL be metered by the `[[ledger]]` row whose id is the leg's own
id, else its `shared_quota` family, else its credential.
A request ledger SHALL charge one per completed request whatever its token
count; a token ledger SHALL charge the response's input plus output tokens,
counting cache counters only when no plain input count was reported.
WHEN usage reaches 90% of a ledger's cap THEN every leg the ledger meters
SHALL be parked with reason `quota_90` until the ledger's next reset, in
the same park slot the budget guard and the leg state file use.
WHEN the ledger's reset instant passes THEN the ledger's usage SHALL start
at zero and the `quota_90` park SHALL have lapsed with it.
WHEN the gateway restarts with a `[[ledger]]` row past 90% THEN the legs it
meters SHALL be parked from startup with reason `quota_90`, for one of three
durations:
WHEN the row has `window_start` and the reset that ends that window is still
ahead of now THEN the park SHALL last until that reset.
WHEN the row has `window_start` and that reset has already passed THEN the
park SHALL last one re-check interval and the first tick SHALL release it with
the usage it zeroes.
WHEN the row has no `window_start` THEN the window SHALL be taken as still
open: a ledger with a reset SHALL park until its next reset, and a ledger
without a reset SHALL park for one re-check interval
(`server.ledger_recheck_secs`). Keeping the cap comes before availability: a
restart just after a reset may then park the legs until the next one, which
costs availability and never an overage.
A leg the config disables SHALL never be enabled by the ledger: a park or
a lapsed park changes only the park slot.

#### Scenario: A token ledger parks both legs of a credential

WHEN credential `k` has legs A and B, its `[[ledger]]` row caps 1,000
tokens a day, and 900 have been used
THEN A and B are parked with `quota_90` until the next 00:00 UTC, a request
is served by a leg on another credential, and at 00:00 UTC usage is 0 and
A and B are eligible again.

#### Scenario: An unpublished cap enforces nothing

WHEN the `google-free-tier` row has cap 0 and its legs serve requests
THEN nothing is counted and no leg is parked on it.

#### Scenario: A request ledger ignores token counts

WHEN the `cantrust` row caps 10 requests a day and 9 have been served
THEN the next completed request parks its legs, whether that request used
10 or 900,000 tokens.

### Requirement: A 402 parks the credential by its kind

A 402 from an OpenAI-compatible upstream whose code, type or message says
the balance is spent SHALL be classified as `BalanceSpent` and count as
quota exhaustion for routing and logging. Any other 402 (a plan's quota, a
free-usage or daily allowance, a spend limit, a body that cannot be read)
SHALL keep the quota cooldown with its reset hint.

A free or included leg whose HTTP 402 is classified as quota exhaustion
without a reset SHALL also cool that leg for an estimated wait, starting at
`cooldown.default_ms` and doubling on consecutive refusals up to
`cooldown.max_ms`. The fourth refusal SHALL park the leg for six hours
instead, with skip reason `quota_402_parked`. This park SHALL exclude the
leg from the context limit only when middle-out truncation is enabled;
otherwise the park SHALL behave like an ordinary cooldown for context
validation. The additional wait SHALL
not extend any peer's ordinary credential cooldown and SHALL NOT be
persisted across config reloads. Only one request at a time SHALL probe
the leg after its wait, without background upstream calls. A further
reset-less 402 from that probe SHALL restart the six-hour timer; a
successful probe or other probe outcome SHALL clear the streak. An
in-flight request admitted before the last counted refusal SHALL NOT
change the streak or park. A response with a known reset SHALL keep the
existing cooldown policy.

WHEN the 402 body contains the word `subscription` (any field, ignoring
case) THEN the kind is subscription-only.
A balance 402 SHALL park every leg on the credential with reason
`balance_402` for the configured re-check period (`server.ledger_recheck_secs`,
6 hours by default); when that period passes the park SHALL lapse, which
releases the legs for one attempt, and a further 402 SHALL park them again.
A subscription-only 402 SHALL park every leg on the credential with reason
`subscription_only` until an operator revives it; no timer SHALL release it.
The re-check SHALL make no upstream call of its own: the released leg's
next ordinary request is the probe, and a success revives it.
A credential the config disables SHALL stay disabled across any park or
release.

#### Scenario: A balance 402 is re-checked

WHEN leg A on credential `k` answers 402 `insufficient_balance`
THEN A and its sibling B are parked for the re-check period, a request is
served by another credential, and after the period A is tried again.

#### Scenario: A subscription 402 is final

WHEN leg A answers 402 `model_requires_subscription`
THEN A and B are parked with `subscription_only` and remain parked well past
the re-check period, while a leg on another credential keeps serving.

### Requirement: The doctor shows the ledger table

`llmux-import --verify-free` SHALL report one row per `[[ledger]]` row of
the leg state file with scope, cap, unit, used, percent, next reset and
the legs it meters.
WHEN a ledger is past 90% of its cap and one of its legs is neither parked
in the state file nor disabled in config THEN the command SHALL exit
non-zero and name the ledger's scope.
The table SHALL be read from the config and the state file only; building
it SHALL make no upstream call.
