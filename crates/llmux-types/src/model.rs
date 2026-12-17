use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeploymentIdx(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProviderKind(pub Arc<str>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(pub Arc<str>);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaSpec {
    pub rpm: Option<u32>,
    pub rpd: Option<u32>,
    pub tpm: Option<u32>,
    pub tpd: Option<u32>,
    pub concurrent: Option<u32>,
    /// Fixed anchored windows, for provider allowances that reset at a
    /// wall-clock boundary rather than sliding: weekly antigravity windows,
    /// UTC-midnight daily allowances, calendar-style monthly caps. Unlike
    /// the sliding `rpd`/`tpd` windows the whole budget returns at the
    /// boundary, so a fresh window can be front-loaded — matching what the
    /// provider actually grants.
    pub fixed: Vec<FixedWindowSpec>,
    /// The share of a fixed window's `max` a leg may use before it is
    /// parked until the window resets. A provider's free allowance ends at
    /// its cap, but the request that crosses it is billed, so the ledger
    /// stops short: a leg written with `park_at_percent = 90` admits no
    /// request past 90 percent of the cap. The default is 100, which
    /// admits up to the cap as every fixed window did before the ledger;
    /// a leg whose crossing bills the account states its own level. A
    /// positive cap always parks at one unit at the least, whatever the
    /// percentage, as the routing spec requires.
    pub park_at_percent: u8,
}

impl Default for QuotaSpec {
    fn default() -> Self {
        Self {
            rpm: None,
            rpd: None,
            tpm: None,
            tpd: None,
            concurrent: None,
            fixed: Vec::new(),
            park_at_percent: 100,
        }
    }
}

impl QuotaSpec {
    /// The `max` a fixed window stops admitting at, given its full cap. A
    /// positive cap never parks at zero, whatever the percentage: a
    /// one-cent window at 90 percent rounds up to one cent, and a window at
    /// 0 percent parks one unit short of nothing, since the percentage is a
    /// floor to leave room and not a way to close a window that still has
    /// room. A zero cap parks at zero.
    pub fn park_at(&self, max: u32) -> u64 {
        let percent = u64::from(self.park_at_percent.min(100));
        let scaled = u64::from(max) * percent;
        let parked = scaled / 100 + u64::from(scaled % 100 != 0);
        if max > 0 {
            parked.max(1)
        } else {
            parked
        }
    }
}

/// What a fixed window meters.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FixedUnit {
    Requests,
    Tokens,
    /// Spend at the leg's list price, in US cents. The window needs the
    /// leg's price (`FixedWindowSpec::price`) to turn tokens into cents.
    UsdCents,
}

/// Price per million tokens that turns a leg's usage into the cents a
/// `usd_cents` window meters.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PricePerMtok {
    pub input: u32,
    pub output: u32,
}

/// One wall-clock-anchored fixed quota window: at most `max` units per
/// `span_secs`, counting only usage since the most recent boundary.
/// Boundaries are `anchor + k * span_secs` for every integer k, so the
/// anchor pins the phase (a weekly window starting Monday 00:00 UTC, a
/// daily allowance resetting at UTC midnight) rather than the first use.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FixedWindowSpec {
    pub unit: FixedUnit,
    pub max: u32,
    pub span_secs: u32,
    /// RFC 3339 timestamp of one window boundary; write it as a quoted
    /// string (`anchor = "2026-11-17T00:00:00Z"`).
    #[serde(deserialize_with = "parse_rfc3339", serialize_with = "format_rfc3339")]
    pub anchor: SystemTime,
    /// Price for a `usd_cents` window; required for that unit, refused
    /// for the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<PricePerMtok>,
}

/// Whether a quota states an allowance a free-only request can rely on: a
/// token cap or a priced spend cap, counted on the leg, its credential or
/// its shared group.
pub fn quota_states_an_allowance(quota: &QuotaSpec) -> bool {
    quota.tpm.is_some()
        || quota.tpd.is_some()
        || quota.fixed.iter().any(|window| match window.unit {
            FixedUnit::Requests => false,
            FixedUnit::Tokens => true,
            FixedUnit::UsdCents => window.price.is_some(),
        })
}

/// Where a leg's free allowance can be stated, in lookup order. One
/// predicate for every caller — the router's free-only rank, the load-time
/// unknown list and the doctor's inventory — so the request path and the
/// operator reports cannot disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllowanceSources<'a> {
    /// The leg's own quota.
    pub leg: &'a QuotaSpec,
    /// The quota of the credential the leg uses, when it names one.
    pub credential: Option<&'a QuotaSpec>,
    /// The quota of the shared group the leg draws on, when it names one.
    pub shared: Option<&'a QuotaSpec>,
    /// Whether the credit pool the leg draws on states a budget: `None`
    /// when the leg names no pool, `Some(false)` when the pool states none.
    pub pool_budget: Option<bool>,
}

/// Whether a free leg states an allowance, from the leg's quota, its
/// credential's, its shared group's, or the budget of the credit pool it
/// draws on. Expiry is the caller's: the router and the load-time list
/// already compare it separately.
pub fn leg_states_an_allowance(sources: AllowanceSources<'_>) -> bool {
    quota_states_an_allowance(sources.leg)
        || sources.credential.is_some_and(quota_states_an_allowance)
        || sources.shared.is_some_and(quota_states_an_allowance)
        || sources.pool_budget.is_some_and(|budget| budget)
}

fn parse_rfc3339<'de, D>(deserializer: D) -> Result<SystemTime, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    let parsed = time::OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
        .map_err(serde::de::Error::custom)?;
    let nanos = parsed.unix_timestamp_nanos();
    let magnitude = u64::try_from(nanos.unsigned_abs())
        .map_err(|_| serde::de::Error::custom("timestamp out of range"))?;
    Ok(if nanos >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_nanos(magnitude)
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_nanos(magnitude)
    })
}

fn format_rfc3339<S>(stamp: &SystemTime, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let nanos: i128 = match stamp.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    };
    let text = time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .map_err(serde::ser::Error::custom)?
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(serde::ser::Error::custom)?;
    serializer.serialize_str(&text)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub stream: bool,
    pub max_context: Option<u32>,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            stream: true,
            max_context: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChatRequestField {
    Seed,
    User,
    SafetyIdentifier,
    #[serde(rename = "reasoning.effort")]
    ReasoningEffort,
    Logprobs,
    TopLogprobs,
    Temperature,
    TopP,
    TopK,
    Models,
    Plugins,
    Provider,
    ServiceTier,
    WebSearchOptions,
    /// The whole nested `extra_body` object: aggregators read the client
    /// fallbacks and route hints inside it as the same spend knobs as the
    /// top-level fields.
    ExtraBody,
    /// A top-level routing hint an aggregator accepts as a fallback/spend
    /// knob.
    Route,
}

#[derive(Debug)]
pub struct Deployment {
    pub headers: http::HeaderMap,
    pub fallback: bool,
    pub idx: DeploymentIdx,
    pub id: Arc<str>,
    pub provider: ProviderKind,
    /// Empty for explicitly anonymous deployments.
    pub credential: Arc<str>,
    pub base_url: http::Uri,
    pub upstream_model: Arc<str>,
    pub strip_request_fields: Box<[ChatRequestField]>,
    pub priority: i32,
    pub quota: QuotaSpec,
    /// Named `[[shared_quotas]]` family this leg draws on: legs that name the
    /// same group share one set of windows within the group's scope — the
    /// credential, or provider plus base URL for anonymous legs.
    pub shared_quota: Option<Arc<str>>,
    pub timeout: Duration,
    /// Context window in tokens (prompt plus completion); `None` is unchecked.
    pub max_context: Option<u32>,
    /// Largest `max_output_tokens` a non-streaming request may ask of this
    /// leg; bigger non-stream requests are skipped because the upstream would
    /// reject them deterministically. Streaming and uncapped requests are
    /// unaffected. `None` is unchecked.
    pub nonstream_max_output_tokens: Option<u32>,
    /// When this deployment stops being eligible, for time-limited offers.
    /// `None` means it never expires.
    pub expires_at: Option<SystemTime>,
    /// When the provider said this leg's free offer ends, read from its
    /// metadata (`expiration_date`, `retires_on`, a promo end). Provenance
    /// only: it never gates routing by itself. The leg is gated by
    /// [`effective_expiry`], the earlier of this and `expires_at`. `None`
    /// means the provider gave no date (unknown), never "never".
    pub free_until: Option<SystemTime>,
    /// Where `free_until` came from (provider and metadata field, e.g.
    /// `kilo:expiration_date`). Required whenever `free_until` is set, so a
    /// date can always be traced to the signal that announced it.
    pub free_until_source: Option<Arc<str>>,
    /// Effective priority while `priority_boost_until` is in the future;
    /// promotes legs carrying quota that dies at a deadline. `None` leaves
    /// ordering to `priority` alone.
    pub priority_boost: Option<i32>,
    /// Deadline after which `priority_boost` stops applying. Unlike
    /// `expires_at` the leg stays eligible — it only loses its promotion.
    pub priority_boost_until: Option<SystemTime>,
    /// Whether probing this leg can spend money or quota; `Billed` is the
    /// safe default when the config does not say.
    pub billing: Billing,
    /// The provider's meter shows a price on this leg's rows even though
    /// the leg is marked `free`: each call draws down a prepaid balance
    /// (OpenDesign `glm-5.4`, `hy4-flash`: "Not counted toward Coding Plan
    /// quota", measured 2026-12-04) rather than an unlimited benefit. The
    /// free gate reads it through [`free_only_eligible`], so free-only
    /// traffic never spends a balance; ordering and advertisement go by the
    /// same answer. Read with the ledger cap, whose source is the dashboard
    /// reading time, as no API reports the balance.
    pub balance_consuming: bool,
}

/// The one instant after which a leg is no longer eligible: the earlier of
/// `expires_at` and `free_until`. `None` only when neither is known. Routing
/// must consult this rather than either field alone, so a provider-announced
/// free end parks the leg even when no `expires_at` was configured, and a
/// `free_until` can never extend a leg past its `expires_at`.
pub fn effective_expiry(dep: &Deployment) -> Option<SystemTime> {
    match (dep.expires_at, dep.free_until) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// The free offer's end as the runtime and the doctor must both see it:
/// the config's `free_until` when it states one (reviewed by hand), else
/// the leg state row's (written by the discovery overlay from the
/// provider's own `expiration_date`). `None` when neither is known.
///
/// One rule for every reader, so the gateway and `--verify-free` never
/// disagree about which instant closes a leg.
pub fn leg_free_until<'a>(
    dep: &'a Deployment,
    state_row: Option<&'a crate::LegRow>,
) -> Option<SystemTime> {
    leg_free_until_parts(
        dep.billing,
        dep.free_until,
        state_row.and_then(|row| row.free_until),
    )
}

/// [`leg_free_until`] from the three facts it reads, for a caller that
/// holds them apart from the deployment (a committed stream keeps its own
/// copy and re-reads the state file at the instant the error arrives).
pub fn leg_free_until_parts(
    billing: Billing,
    configured: Option<SystemTime>,
    state_free_until: Option<SystemTime>,
) -> Option<SystemTime> {
    // A state row's end is the end of a free offer the scan saw. It is no
    // expiry for a leg the operator routes as billed or included capacity:
    // that leg was never the free offer the row describes.
    if configured.is_some() {
        return configured;
    }
    if billing != Billing::Free {
        return None;
    }
    state_free_until
}

/// Whether a leg of a model can be called at no cost. `Billed` covers paid
/// providers, billed credentials, and quota-capped legs (Workers AI's daily
/// cap), and is the default for configs that carry no marker.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    #[default]
    Billed,
    Free,
    /// Capacity already paid for as a flat rate (a plan, a subscription, or a
    /// benefit allowance): one more request adds no cost, but the plan's own
    /// limits and expiry still apply. Free-only requests may use it like a
    /// free leg.
    Included,
    /// Capacity of a subscription the operator owns (a flat-rate plan, not
    /// metered spend). It is not free: probes and plain free-only requests
    /// never reach it. Only a free-only key that opts in with
    /// `owned_subscription = true` may route to it, and only under the
    /// account's `[[subscription_guards]]` entry.
    OwnedSubscription,
}

impl Billing {
    /// Whether one more request on a leg billed this way costs money. The
    /// one question routing asks of billing: order, advertisement and the
    /// free-only gate all go through here, so a class added to the enum is
    /// placed by its answer, never by a comparison left behind.
    pub fn spends_money(self) -> bool {
        match self {
            Self::Billed => true,
            // Already paid for as a flat rate: one more request adds no
            // cost, so an Included leg orders, advertises and passes the
            // free-only gate like a free leg. (The plan's own limits and
            // expiry still apply to it through its ledger and expiry.)
            Self::Free | Self::Included | Self::OwnedSubscription => false,
        }
    }

    /// Whether a leg billed this way may serve a request. Free-only requests
    /// see free and included legs, plus owned-subscription legs when their
    /// key opted in.
    pub fn eligible(self, free_only: bool, owned_subscription: bool) -> bool {
        match self {
            Self::Free | Self::Included => true,
            Self::Billed => !free_only,
            Self::OwnedSubscription => !free_only || owned_subscription,
        }
    }
}

/// Whether a leg is supply a free-only request could use: its billing class
/// must pass the free gate, and a leg the provider's meter prices although
/// it is marked free draws on a prepaid balance, so it is money rather than
/// an allowance and no free supply. Every reader of the free gate — the
/// router, the config's structural check and catalog, and the server's
/// catalog and billing label — asks this one question, so a new billing
/// class or a newly marked leg is placed by its answer, never by a
/// hand-written name list.
pub fn free_only_eligible(
    billing: Billing,
    balance_consuming: bool,
    owned_subscription: bool,
) -> bool {
    billing.eligible(true, owned_subscription) && !balance_consuming
}

/// Account-wide ceiling for an owned subscription, sized to one person's use:
/// every leg on the guarded credential shares one concurrency limit and one
/// set of per-minute, per-hour and per-day request windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionGuard {
    pub concurrent: u32,
    pub rpm: u32,
    pub rph: u32,
    pub rpd: u32,
    /// This many 429s from the account within a day park every leg on it
    /// for a day; the park then lifts on its own.
    pub trip_429s: u32,
    /// Durable trip marker. An account signal (a 403, an account warning in
    /// an error body, a failed token refresh) writes it and disables the
    /// credential; while it exists the credential starts disabled on every
    /// load, so only an operator who removes it reopens the account.
    pub trip_file: Option<Arc<str>>,
}

impl SubscriptionGuard {
    /// Whether the account's durable trip marker exists. The marker is the
    /// authority across executors, reloads, restarts and the admin API.
    pub fn tripped(&self) -> bool {
        self.trip_file
            .as_deref()
            .is_some_and(|path| std::path::Path::new(path).exists())
    }
}

/// Default for `trip_429s`: three rate limits in a day is no longer one
/// person's occasional burst.
pub const DEFAULT_TRIP_429S: u32 = 3;

/// What to do with a request that fits no deployment's context window.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum ContextOverflow {
    #[default]
    #[serde(rename = "reject")]
    Reject,
    /// Drop messages from the middle, keeping system prompts and the latest message.
    #[serde(rename = "middle-out")]
    MiddleOut,
}

impl ContextOverflow {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "reject" => Some(Self::Reject),
            "middle-out" => Some(Self::MiddleOut),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct CanonicalModel {
    pub name: Arc<str>,
    pub capabilities: Capabilities,
    pub context_overflow: ContextOverflow,
    /// Sorted by ascending priority.
    pub deployments: Box<[DeploymentIdx]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_window_anchor_roundtrips_as_rfc3339() {
        let json =
            r#"{"unit":"requests","max":200,"span_secs":604800,"anchor":"2026-11-17T00:00:00Z"}"#;
        let window: FixedWindowSpec = serde_json::from_str(json).unwrap();
        assert_eq!(window.unit, FixedUnit::Requests);
        assert_eq!(window.max, 200);
        assert_eq!(window.span_secs, 604800);
        assert_eq!(
            window
                .anchor
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_794_873_600
        );
        let out = serde_json::to_string(&window).unwrap();
        let reparsed: FixedWindowSpec = serde_json::from_str(&out).unwrap();
        assert_eq!(reparsed, window);
        assert!(out.contains("2026-11-17T00:00:00Z"), "{out}");

        assert!(serde_json::from_str::<FixedWindowSpec>(
            r#"{"unit":"requests","max":200,"span_secs":604800,"anchor":"not-a-date"}"#
        )
        .is_err());
    }

    #[test]
    fn quota_spec_defaults_to_no_fixed_windows() {
        let spec: QuotaSpec = serde_json::from_str("{}").unwrap();
        assert!(spec.fixed.is_empty());
        assert!(serde_json::from_str::<QuotaSpec>(r#"{"fixed":[{"unit":"requests"}]}"#).is_err());
    }

    /// The default park level is the full cap, so a fixed window that
    /// says nothing parks exactly at its cap as before the ledger. A leg
    /// whose crossing bills the account states `park_at_percent = 90`.
    #[test]
    fn quota_spec_parks_at_the_cap_by_default_and_short_when_told() {
        let spec = QuotaSpec::default();
        assert_eq!(spec.park_at_percent, 100);
        assert_eq!(spec.park_at(1_000), 1_000);
        assert_eq!(
            QuotaSpec {
                park_at_percent: 90,
                ..QuotaSpec::default()
            }
            .park_at(1_000),
            900
        );
        assert_eq!(
            QuotaSpec {
                park_at_percent: 150,
                ..QuotaSpec::default()
            }
            .park_at(1_000),
            1_000,
            "over 100 is capped at the full cap"
        );
        let parsed: QuotaSpec =
            serde_json::from_str(r#"{"fixed":[{"unit":"usd_cents","max":7000,"span_secs":86400,"anchor":"2026-12-01T00:00:00Z","price":{"input":1000,"output":2000}}]}"#)
                .unwrap();
        assert_eq!(parsed.fixed[0].unit, FixedUnit::UsdCents);
        assert_eq!(parsed.fixed[0].price.unwrap().output, 2_000);
        assert_eq!(parsed.park_at_percent, 100);
        let parked: QuotaSpec = serde_json::from_str(
            r#"{"park_at_percent":90,"fixed":[{"unit":"tokens","max":1000000,"span_secs":86400,"anchor":"2026-12-01T00:00:00Z"}]}"#,
        )
        .unwrap();
        assert_eq!(parked.park_at(1_000_000), 900_000);
    }

    /// A spend window of one cent parks at 90 percent of it: rounding the
    /// percentage down would give zero, closing a window that still has
    /// room.
    #[test]
    fn park_at_is_never_zero_while_the_cap_is_positive() {
        let spec = QuotaSpec {
            park_at_percent: 90,
            ..QuotaSpec::default()
        };
        assert_eq!(spec.park_at(1), 1, "90 percent of one cent rounds up");
        assert_eq!(spec.park_at(0), 0, "a zero cap parks at zero");
        assert_eq!(QuotaSpec::default().park_at(1), 1);
    }

    #[test]
    fn park_at_percent_zero_still_parks_at_one_while_the_cap_is_positive() {
        // The floor holds for every percentage, including one that scales
        // the cap to nothing: a positive cap always keeps room for the
        // last unit.
        let spec = QuotaSpec {
            park_at_percent: 0,
            ..QuotaSpec::default()
        };
        assert_eq!(spec.park_at(500), 1, "the park point is never zero");
        assert_eq!(
            spec.park_at(100),
            1,
            "zero percent of a positive cap is one unit, not none"
        );
        assert_eq!(spec.park_at(0), 0, "a zero cap parks at zero");
    }

    /// A free leg's allowance is stated by a token cap, a priced spend
    /// cap, or the budget of the credit pool it draws on, counted on the
    /// leg, its credential or its shared group. A free leg with none of
    /// them is an offer whose end is unknown, so free-only traffic ranks
    /// it below stated free legs.
    #[test]
    fn free_allowance_is_stated_by_a_cap_or_a_pool_budget() {
        let anchor = SystemTime::UNIX_EPOCH;
        let window = |unit, price| FixedWindowSpec {
            unit,
            max: 1_000,
            span_secs: 86_400,
            anchor,
            price,
        };
        let empty = QuotaSpec::default();
        let token_cap = QuotaSpec {
            fixed: vec![window(FixedUnit::Tokens, None)],
            ..QuotaSpec::default()
        };
        let sources = |leg, credential, shared, pool_budget| AllowanceSources {
            leg,
            credential,
            shared,
            pool_budget,
        };
        assert!(leg_states_an_allowance(sources(
            &token_cap, None, None, None
        )));
        let request_cap = QuotaSpec {
            fixed: vec![window(FixedUnit::Requests, None)],
            ..QuotaSpec::default()
        };
        assert!(
            !leg_states_an_allowance(sources(&request_cap, None, None, None)),
            "a request cap says nothing about tokens or spend"
        );
        let sliding_tpm = QuotaSpec {
            tpm: Some(400_000),
            ..QuotaSpec::default()
        };
        let sliding_tpd = QuotaSpec {
            tpd: Some(100_000_000),
            ..QuotaSpec::default()
        };
        for (sliding, field) in [(&sliding_tpm, "tpm"), (&sliding_tpd, "tpd")] {
            assert!(
                leg_states_an_allowance(sources(sliding, None, None, None)),
                "a sliding {field} cap states a token allowance"
            );
        }
        let sliding_requests = QuotaSpec {
            rpm: Some(30),
            rpd: Some(1_000),
            ..QuotaSpec::default()
        };
        assert!(
            !leg_states_an_allowance(sources(&sliding_requests, None, None, None)),
            "sliding request caps still say nothing about tokens or spend"
        );
        let priced = PricePerMtok {
            input: 1,
            output: 2,
        };
        let spend_cap = QuotaSpec {
            fixed: vec![window(FixedUnit::UsdCents, Some(priced))],
            ..QuotaSpec::default()
        };
        assert!(leg_states_an_allowance(sources(
            &spend_cap, None, None, None
        )));
        let unpriced = QuotaSpec {
            fixed: vec![window(FixedUnit::UsdCents, None)],
            ..QuotaSpec::default()
        };
        assert!(
            !leg_states_an_allowance(sources(&unpriced, None, None, None)),
            "a spend cap without a price cannot be metered"
        );
        assert!(
            !leg_states_an_allowance(sources(&empty, None, None, None)),
            "no cap at all"
        );
        assert!(
            leg_states_an_allowance(sources(&empty, Some(&token_cap), None, None)),
            "the credential's cap is the leg's allowance"
        );
        assert!(
            leg_states_an_allowance(sources(&empty, None, Some(&spend_cap), None)),
            "the shared group's cap is the leg's allowance"
        );
        assert!(
            leg_states_an_allowance(sources(&empty, None, None, Some(true))),
            "a budgeted pool is the leg's allowance"
        );
        assert!(
            !leg_states_an_allowance(sources(&empty, None, None, Some(false))),
            "a pool without a budget states no allowance"
        );
        assert!(
            !leg_states_an_allowance(sources(&empty, None, None, None)),
            "a leg that names no pool and states nothing is unknown"
        );
    }
}

#[cfg(test)]
mod free_until_tests {
    use super::{effective_expiry, Billing, Deployment, DeploymentIdx, ProviderKind};
    use std::time::SystemTime;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    fn deployment(expires_at: Option<SystemTime>, free_until: Option<SystemTime>) -> Deployment {
        Deployment {
            headers: http::HeaderMap::new(),
            fallback: false,
            idx: DeploymentIdx(0),
            id: "leg".into(),
            provider: ProviderKind("test".into()),
            credential: "".into(),
            base_url: "http://127.0.0.1:9/".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            priority: 0,
            quota: Default::default(),
            shared_quota: None,
            timeout: std::time::Duration::from_secs(1),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at,
            free_until,
            free_until_source: None,
            priority_boost: None,
            priority_boost_until: None,
            billing: super::Billing::Free,
            balance_consuming: false,
        }
    }

    #[test]
    fn effective_expiry_is_none_only_when_both_dates_are_unknown() {
        assert_eq!(effective_expiry(&deployment(None, None)), None);
    }

    #[test]
    fn effective_expiry_takes_the_earlier_date() {
        assert_eq!(
            effective_expiry(&deployment(Some(at(30)), Some(at(20)))),
            Some(at(20))
        );
        assert_eq!(
            effective_expiry(&deployment(Some(at(10)), Some(at(50)))),
            Some(at(10))
        );
        assert_eq!(
            effective_expiry(&deployment(Some(at(10)), None)),
            Some(at(10))
        );
        assert_eq!(
            effective_expiry(&deployment(None, Some(at(20)))),
            Some(at(20))
        );
    }

    #[test]
    fn effective_expiry_treats_equal_dates_as_one_instant() {
        assert_eq!(
            effective_expiry(&deployment(Some(at(20)), Some(at(20)))),
            Some(at(20))
        );
    }

    #[test]
    fn an_included_leg_costs_nothing_for_one_more_request() {
        // Included capacity is already paid for as a flat rate (a plan, a
        // subscription, a benefit allowance): one more request adds no
        // cost. If `spends_money` said otherwise, an Included leg would
        // sort below every free leg, never be drained before its expiry,
        // and be refused to free-only keys.
        assert!(
            !Billing::Included.spends_money(),
            "an Included leg costs nothing for one more request"
        );
    }

    #[test]
    fn a_state_row_free_end_is_not_a_billed_legs_expiry() {
        let mut row = crate::LegRow::parked("leg", crate::ParkReason::Gone, None, at(10));
        row.state = crate::LegState::Active;
        row.reason = None;
        row.free_until = Some(at(20));
        row.free_until_source = Some("expiration_date".into());

        let mut billed = deployment(None, None);
        billed.billing = super::Billing::Billed;
        assert_eq!(super::leg_free_until(&billed, Some(&row)), None);

        billed.free_until = Some(at(30));
        assert_eq!(super::leg_free_until(&billed, Some(&row)), Some(at(30)));

        let free = deployment(None, None);
        assert_eq!(super::leg_free_until(&free, Some(&row)), Some(at(20)));
    }
}
