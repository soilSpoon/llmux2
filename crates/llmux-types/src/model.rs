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

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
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
}

/// What a fixed window meters.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FixedUnit {
    Requests,
    Tokens,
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
    match (dep.free_until, state_row.and_then(|row| row.free_until)) {
        (configured, _) if configured.is_some() => configured,
        (_, from_state) => from_state,
    }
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
}

#[cfg(test)]
mod free_until_tests {
    use super::{effective_expiry, Deployment, DeploymentIdx, ProviderKind};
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
}
