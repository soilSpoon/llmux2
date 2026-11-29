# upstream-export

## Purpose

The `llmux export-upstream-quota` command produces a local, credential-free
JSON inventory of upstream supply for profitability and capacity monitoring.
It joins static config inventory, optional durable request-log demand, and an
optional `/admin/deployments` JSON snapshot without contacting production or
changing gateway state.

## Requirements

### Requirement: Offline export command

The CLI SHALL provide `export-upstream-quota --config PATH` with optional
`--request-log PATH`, `--runtime-deployments PATH`, `--now RFC3339`,
`--snapshot-at RFC3339`, and `--no-request-log` arguments. When `--request-log` is omitted and
`--no-request-log` is not set, the export SHALL use `server.request_log` from
the config when present. The command SHALL write one
JSON document to stdout and SHALL NOT write gateway state, call upstream
providers, or require admin authentication. The document SHALL identify input
file paths, modification times when locally available, and whether the request
log was provided, taken from config, absent, or disabled by flag.

#### Scenario: Offline export

WHEN the command receives a config, request log, runtime deployment snapshot,
and deterministic `--now`
THEN it prints rows keyed by canonical model name, with aliases contributing to
that model's demand totals.

### Requirement: Credential-free output

The export SHALL contain deployment ids, credential ids, provider names,
upstream model ids, priorities, billing classes, quota metadata, demand counts,
and availability explanations. It SHALL NOT contain credential values, secret
references, request bodies, client keys, or provider error bodies. Request-log
and input-file text outside the documented contract SHALL NOT be echoed: a
`client_key` that is not `key_<16 lowercase hex>` is exported as `invalid`, an
`error_kind` outside the request log's vocabulary as `unknown`, and JSON and
traffic-class mapping errors name only the file, position, and error category,
never the offending value or mapping key. Config validation matches the gateway
loader for base URLs: a deployment whose provider has no default endpoint SHALL
have a `base_url`.

#### Scenario: Secret-bearing config

WHEN the input config contains `env:` or `file:` credential references
THEN the export uses only non-secret inventory metadata and does not echo those
references.

#### Scenario: Credentials in a base URL

WHEN a deployment `base_url` carries userinfo, a query, or a fragment
THEN the export fails with the same validation error as the gateway's config
loader and writes neither the URL nor its credentials to stdout or stderr.

#### Scenario: Unknown shared quota

WHEN a deployment's `shared_quota` names no configured `[[shared_quotas]]` group
THEN the export fails with the gateway's `unknown shared_quota` error rather
than silently omitting that limit.

### Requirement: Unknown values are explicit

A value that cannot be derived from the supplied inputs SHALL be `null` (or an
empty array only when the input proves there were no events), and the row SHALL
explain the reason in `availability`. The exporter SHALL NOT estimate unobserved
provider capacity, invent paid marginal costs, or report zero as a free/membership
opportunity cost when the next-best use of the same quota is unknown.

#### Scenario: Runtime state supplied

WHEN a runtime deployment snapshot reports `disabled` for a leg
THEN that value supersedes the config `disabled` default.

#### Scenario: Snapshot cooldown

WHEN a runtime snapshot reports `cooldown_ms` (remaining at capture; the payload
carries no capture time)
THEN with `--snapshot-at` the expiry is capture time plus `cooldown_ms`: a leg
still cooling at the export timestamp is parked with that expiry in the leg's and
the row's `resetAt`, and an expired cooldown is ignored; without `--snapshot-at`
the leg's cooldown state, `parked`, and the leg's and row's combined `resetAt`
are `null`, with the reason in `availability`, rather than assuming capture at
export time; each quota window still reports its own `resetAt`. A
`--snapshot-at` later than `--now` is rejected, because state captured after
the reported instant cannot show what applied at it.

#### Scenario: Runtime state absent

WHEN no runtime deployment snapshot is supplied
THEN runtime-only parking and cooldown facts are `null` or listed as partial in
`availability`, while config-disabled credentials still mark their legs parked.

### Requirement: Quota usage reconstruction is coverage-bound

Request-denominated quota usage SHALL be reconstructed by counting upstream leg
sends in the request log inside each configured sliding or fixed window. A send
is attributed to its request's admission time, `ts_ms - latency_ms` (the log
writes `ts_ms` when routing finishes); the log has no per-leg send time, so a
failover leg admitted later in the same request is attributed to that start. A
sliding window ending at the export timestamp covers `(now - span, now]`, so a
send admitted exactly at the export timestamp counts; a fixed window covers
`[start, reset)`. A window's sends SHALL include every deployment that draws on the same executor
window: route-equivalent deployments (same provider, credential, base URL —
an omitted URL resolved to the provider default as the gateway does —
upstream model and quota) for route-local windows, the credential for
credential windows, and the shared-quota scope for shared windows. Sends
admitted after the export timestamp SHALL be ignored by quota windows, and
outcomes completed after it SHALL be ignored by demand and failure fields. Fixed
window boundaries SHALL be computed at sub-second precision from the anchor, and
fixed windows that differ only in anchor SHALL be reported separately.
`remainingUnits` for a window SHALL be emitted only when a leg send by a
deployment in that window's scope predates the window start; records of other
deployments do not establish coverage. Otherwise the window exposes observed
usage but null remaining units. The exporter SHALL keep memory bounded by the
configured windows and models rather than by the log's history: records for
names that are neither a configured model nor an alias are not retained, and
`medianFailureLatencyMs` comes from a log-linear histogram with 1 ms buckets
through 255 ms (so a median below 128 ms is exact), otherwise within 1/128 of
the observed median. Per configured model name or alias and traffic class, at
most 64 distinct fingerprints keep their own `trafficBreakdown` bucket, chosen
first-seen in log order; later new fingerprints are folded into one bucket with
`clientKeyFingerprint: "other"`, so counts are conserved. Token-denominated windows SHALL expose configured capacity but
null remaining units because the request-log contract does not preserve the
admission-time token estimate.

#### Scenario: Partial log window

WHEN a daily window starts at midnight but the first available log record is
from 09:00
THEN that window's `usedUnits` may be reported with partial coverage, while its
`remainingUnits` is `null` rather than overestimated.

### Requirement: Row-level capacity is conservative

Row-level `remainingUnits` SHALL be the largest fully reconstructable
request-unit remaining value available to a single leg that is not known to be
parked, not a sum across legs;
overlapping credential or shared-quota scopes are not double-counted.
`capacityUnitsPerWindow` and `capacitySaturation` SHALL describe the longest
request-denominated window on that same leg.

#### Scenario: Multiple independent legs

WHEN two legs each have ten remaining requests
THEN row-level `remainingUnits` is ten as a conservative lower bound rather
than twenty, because shared scopes cannot always be allocated exactly from the
export inputs.

### Requirement: Failure fields separate gateway and upstream signals

Demand and latency fields SHALL count buyer-visible request outcomes from the
request log, including `all_candidates_exhausted` in `lastErrorKind` and
failure latency. `recent429` SHALL count upstream leg outcomes of
`rate_limited` or `quota_exhausted`, including a limited leg later rescued by
failover, and SHALL NOT use gateway-level `all_candidates_exhausted` as an
upstream 429/402 observation.

#### Scenario: Failover after a leg limit

WHEN one leg returns `rate_limited` and another leg serves the request
THEN the row is counted as served and the leg limit still appears in
`recent429`.

### Requirement: Traffic classes stay separated

When request-log input is available, demand counts SHALL be emitted both as all-key totals and per `(trafficClass, clientKeyFingerprint)` buckets. Fingerprints SHALL use the gateway's non-secret `key_<16 hex>` form. Classification SHALL come from an explicit `--traffic-classes` mapping whose keys are such fingerprints and whose classes are `ci_buyer_shaped`, `synthetic_probe`, `internal`, or `unknown` (any other mapping is rejected); unmapped, missing, or invalid keys SHALL be `unknown`, not inferred by the exporter. Buyer-shaped, synthetic-probe, internal, and unknown traffic SHALL NOT be collapsed into one buyer-demand count.

#### Scenario: Probe traffic separated

WHEN one fingerprint is classified as `synthetic_probe` and another as `ci_buyer_shaped`
THEN `trafficBreakdown` exposes separate attempted, served, and zero-candidate counts for both, and the row-level aggregate remains visibly all-traffic rather than buyer-only.

### Requirement: Billing declaration is not plan truth

`billing` in config SHALL be emitted only as `billingDeclared`; legs carry no
plain `billing` field. Leg-level `freeOrMembership` SHALL carry `classificationSource` and `classificationConfidence`. Antigravity OAuth legs on `daily-cloudcode-pa.googleapis.com` SHALL be marked membership only as inferred provenance unless independently verified; unverified billed declarations SHALL remain unknown rather than being treated as proven paid supply.

#### Scenario: Antigravity subscription asset

WHEN an antigravity OAuth leg is declared `billed` in config but uses the subscription/free-quota host
THEN the export reports `billingDeclared=billed`, `freeOrMembership=membership`, and inferred provenance rather than trusting the config label.
