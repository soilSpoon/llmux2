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

### Requirement: Provider signature catalog

Each adapter SHALL map its provider's exhaustion signatures to the classes
above. Current catalog, from observed traffic; rows marked legacy are retained
parser behavior rather than current provider evidence:

| Provider | Signature | Class | Reset |
| --- | --- | --- | --- |
| Cloudflare Workers AI | 429 with `errors[].code: 4006` | QuotaExhausted (account) | next UTC midnight |
| Gemini API | QuotaFailure `perDay` violations | QuotaExhausted | retryInfo delay / daily reset |
| Morph | 429 `ultra_daily_budget_exceeded` (Ultra daily allowance) | QuotaExhausted (account) | next UTC midnight |
| Legacy monthly-plan providers | "monthly quota exceeded" | QuotaExhausted (account) | next month UTC |
| Morph | "no API allowance" | NotProvisioned | config reload |
| Antigravity | 429 RESOURCE_EXHAUSTED | QuotaExhausted (family) | weekly window end |
| Credit relays | `insufficient_credits` / 402 credits | QuotaExhausted (account) | unknown; park to quota_max |
| IteraCompute | "capacity temporarily exhausted" | RateLimited | backoff |
| runcrate (free tier) | 429 code `free_allowance_used`, any case/separator | QuotaExhausted (workspace) | `error.free_tier.resets_at`, else next Monday 00:00 UTC |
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

### Requirement: Multi-account providers stay independent

Sibling credentials for one provider (gemini keys, antigravity accounts) SHALL
cool independently; exhausting one account never parks another.

#### Scenario: Five gemini keys

WHEN one gemini key hits its daily limit
THEN its legs cool while the other four keys keep serving identical
deployments.

### Requirement: Quota state is observable

Cooldown state SHALL expose scope and reset time (existing
`cooldown_ms` per deployment, plus the cooled family/credential) so monitoring
and alerting report "resets at T" rather than a generic failure.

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
