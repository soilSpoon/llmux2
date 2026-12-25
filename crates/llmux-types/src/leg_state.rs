//! One runtime leg state file: the discovery process writes it and the
//! server reads it at startup and on `/admin/reload`, so a park, a recovery
//! or a free-correction candidate changes routing without a redeploy. Config
//! `disabled = true` (credential or leg) is not in this file and always wins:
//! the file can park a leg but can never enable anything the config disables.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};
use time::OffsetDateTime;

mod rfc3339 {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        at: &SystemTime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let since = at
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let stamp = time::OffsetDateTime::from_unix_timestamp(
            since.as_secs().try_into().unwrap_or(i64::MAX),
        )
        .map_err(serde::ser::Error::custom)?
            + time::Duration::nanoseconds(i64::from(since.subsec_nanos()));
        let text = stamp
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(serde::ser::Error::custom)?;
        text.parse::<toml::value::Datetime>()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SystemTime, D::Error> {
        parse_stamp(toml::value::Datetime::deserialize(deserializer)?)
    }

    /// An RFC 3339 TOML datetime as a `SystemTime`. The error type is the
    /// caller's so the optional and the required form share one parser.
    pub(super) fn parse_stamp<E: serde::de::Error>(
        stamp: toml::value::Datetime,
    ) -> Result<SystemTime, E> {
        let parsed = time::OffsetDateTime::parse(
            &stamp.to_string(),
            &time::format_description::well_known::Rfc3339,
        )
        .map_err(E::custom)?;
        let seconds: u64 = parsed.unix_timestamp().try_into().map_err(E::custom)?;
        Ok(SystemTime::UNIX_EPOCH + Duration::new(seconds, parsed.nanosecond()))
    }
}

/// Same as [`rfc3339`] for an optional stamp: absent on the wire when
/// `None`.
mod rfc3339_opt {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        at: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match at {
            Some(at) => rfc3339::serialize(at, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        let stamp = Option::<toml::value::Datetime>::deserialize(deserializer)?;
        stamp.map(rfc3339::parse_stamp).transpose()
    }
}

/// What a leg's free allowance counts.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerUnit {
    Tokens,
    Requests,
    UsdMicros,
}

/// When a free allowance fills up again.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerReset {
    /// Every day at 00:00 UTC.
    DailyUtc,
    /// Every week at 00:00 UTC on `weekday` (1 = Monday, 7 = Sunday).
    WeeklyUtc { weekday: u8 },
    /// First day of each month at 00:00 UTC.
    MonthlyUtc,
    /// One fixed instant; no repeat.
    At(#[serde(with = "rfc3339")] SystemTime),
    /// The allowance never resets.
    None,
}

/// A free limit attached to one leg or credential. G6 (the free-limit
/// ledger) fills the behaviour; this PR fixes the shape.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct FreeQuotaLedger {
    pub cap: u64,
    pub unit: LedgerUnit,
    pub reset: LedgerReset,
    /// When the offer stops being free; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub free_until: Option<SystemTime>,
    /// What the account must have for the offer to apply (for example
    /// "Apinex: $7 or more in lifetime top-ups"). An account-level fact:
    /// it is recorded on the account's ledger row, never on a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_requirement: Option<String>,
    /// Whether the account meets `account_requirement`. `None` means not
    /// confirmed: the cap is then not enforced (fail closed, like an
    /// unpublished cap) and the account's legs are not advertised free
    /// until it is. `Some(true)` enforces the cap; `Some(false)` leaves
    /// the offer closed for this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_eligible: Option<bool>,
    /// Whether the account must check in every day for that day's
    /// allowance to be active (an account without a subscription). The
    /// check-in itself is never automated: the API route and the top-up
    /// decision come first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub daily_checkin_required: bool,
    /// Ceiling on the usage of any one clock hour, in the ledger's unit.
    /// Large inputs cluster into a few hours (the measured opendesign
    /// traffic: 65% of a day's input in three hours), and a day cap alone
    /// lets those hours take the whole day. `None` means one eighth of
    /// `cap`, so a day of eight busy hours exactly spends it; `Some(0)`
    /// turns the hourly ceiling off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hourly_cap: Option<u64>,
}

impl FreeQuotaLedger {
    /// The hourly ceiling in force: the stated one, else one eighth of the
    /// day cap, rounded up so a metered cap always has one. `0` only when
    /// there is no cap to share (nothing is metered), or when the operator
    /// states `Some(0)` to turn it off: truncating a small cap to 0 would
    /// silently do the same and leave a busy hour free to take the day.
    ///
    /// The default is the gateway's own: the Google Free Tier publishes no
    /// RPM or RPD figure (project-scoped, reset at Pacific midnight), so a
    /// Google free leg keeps the default cap and this ceiling, and no
    /// number is invented from the document. An unknown cap stays `0`
    /// (not enforced) rather than a guess that would park supply.
    pub fn effective_hourly_cap(&self) -> u64 {
        match self.hourly_cap {
            Some(stated) => stated,
            None => self.cap.div_ceil(8),
        }
    }
}

/// Routing state of one leg.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LegState {
    /// Eligible for selection.
    Active,
    /// Never selected until its recovery signal arrives.
    Parked,
    /// Seen by discovery but not adopted: a free-correction candidate or a
    /// new free variant outside the allowed substitution range. A candidate
    /// row is not a park and changes no routing; it is a marker a later,
    /// reviewed step (G2-d) asserts on.
    Candidate,
}

/// Why a leg is parked or a candidate. The variant alone decides which
/// signal revives it (see [`ParkReason::recovery_signal`]).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ParkReason {
    /// The id is gone from the provider catalog.
    Gone,
    /// The price is no longer zero.
    PaidNow,
    /// The free ledger reached 90% of its cap.
    #[serde(rename = "quota_90")]
    Quota90,
    /// The free ledger reached its ceiling for the current clock hour; a
    /// busy hour takes no more than its share, and the leg reopens at the
    /// next hour with the day's remainder intact.
    #[serde(rename = "hourly_cap")]
    HourlyCap,
    /// `free_until` has passed.
    Expired,
    /// A 402 without a subscription marker: the balance ran out.
    #[serde(rename = "balance_402")]
    Balance402,
    /// A 402 whose body carries the free-tier quota metric: the free tier
    /// does not serve this model on this key, or its free allowance there
    /// is spent. A verdict about one model on one key, not a spent
    /// balance, so the doctor and the state file name it apart from
    /// [`ParkReason::Balance402`]; the credential's other legs keep
    /// serving.
    #[serde(rename = "free_tier_refused")]
    FreeTierRefused,
    /// A 402 whose body says the model needs a subscription.
    SubscriptionOnly,
    /// A free leg answered 5xx again and again: parked for a fixed time,
    /// then a candidate again.
    #[serde(rename = "server_5xx")]
    Server5xx,
    /// A free leg answered "this model is not here" again and again: a
    /// plain HTTP 404 without the explicit `model_not_found` code, which
    /// the classifier files as `provider_rejected`. Parked for a fixed
    /// time, then a candidate again. The runtime writes this park without
    /// a `reason`, the way it writes the 5xx park: the row's `state` and
    /// `parked_until` alone park the leg until the same instant in every
    /// build, so no older reader meets a value it cannot parse.
    #[serde(rename = "model_missing")]
    ModelMissing,
    /// The credential's key answered a fatal auth error (401, or a 403 that
    /// speaks about the key). Parked in this file, not switched off in
    /// config: a redeploy keeps the park, and one auth success ends it.
    /// The cause of the rejection is not recorded here, because the
    /// response body is not logged (R3 logs it without the key).
    Auth,
    /// The account has not checked in for the current day; the day's free
    /// allowance is closed until it does.
    CheckinRequired,
    /// A free leg's successful answer named a model other than the upstream
    /// id the leg is registered as: the alias now serves something else. The
    /// buyer still got that answer; the leg parks until an operator reviews
    /// it, because no timer and no provider signal revives an alias whose
    /// meaning changed by hand.
    #[serde(rename = "canonical_drift")]
    CanonicalDrift,
    /// A USD allowance guard (not the free ledger) closed the leg.
    Allowance,
    /// An operator parked it by hand.
    Manual,
    /// A billed row that discovery now sees at price 0: a free-correction
    /// candidate, not a park.
    CorrectionToFree,
    /// A new free variant whose version numbers differ from the canonical
    /// model: a candidate only, never adopted by name alone.
    OutOfSubstitutionRange,
}

impl ParkReason {
    /// The reasons the oldest reader this file supports (main `d056690`,
    /// before `park_cause` existed) would refuse in `reason`: it has every
    /// other value this build writes. A park row must not name one of these
    /// in `reason`; the writer moves it to `park_cause`, which `d056690`
    /// ignores and the current base/main (`0e80104`/`352c14b0`) reads as the
    /// same closed list, because that list has all four. `canonical_drift`
    /// is newer than both lists, so it goes in [`LegRow::drift_cause`]
    /// instead (see [`LegStateFile::to_toml`]).
    pub const REFUSED_BY_OLDER_BUILD: &'static [ParkReason] = &[
        ParkReason::HourlyCap,
        ParkReason::FreeTierRefused,
        ParkReason::Auth,
        ParkReason::CheckinRequired,
    ];

    /// Whether an older build would refuse the file for this `reason`.
    pub fn refused_by_older_build(self) -> bool {
        Self::REFUSED_BY_OLDER_BUILD.contains(&self)
    }
}

/// The event that makes a parked leg eligible again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySignal {
    /// The id is listed again in the provider catalog.
    CatalogRelisted,
    /// The price is 0 again.
    PriceZeroAgain,
    /// The ledger's reset time was reached.
    LedgerReset,
    /// A periodic per-credential re-check (G6) succeeded.
    CredentialRecheck,
    /// A later `free_until` appeared.
    LaterFreeUntil,
    /// The park's own `parked_until` passed: the leg is a candidate again
    /// by itself, with no signal from outside the leg.
    ParkExpired,
    /// The account checked in for the current day.
    CheckinConfirmed,
    /// A request on the credential was authenticated (one success).
    AuthSucceeded,
    /// Nothing revives it automatically; an operator or a config change
    /// must.
    Operator,
}

impl ParkReason {
    /// Which signal revives this reason. One row per variant; the test
    /// `every_reason_has_a_recovery_signal` keeps the table exhaustive.
    pub const fn recovery_signal(&self) -> RecoverySignal {
        match self {
            Self::Gone => RecoverySignal::CatalogRelisted,
            Self::PaidNow => RecoverySignal::PriceZeroAgain,
            Self::Quota90 => RecoverySignal::LedgerReset,
            Self::HourlyCap => RecoverySignal::LedgerReset,
            Self::Expired => RecoverySignal::LaterFreeUntil,
            Self::Balance402 => RecoverySignal::CredentialRecheck,
            Self::FreeTierRefused => RecoverySignal::CredentialRecheck,
            Self::Auth => RecoverySignal::AuthSucceeded,
            Self::SubscriptionOnly => RecoverySignal::Operator,
            Self::Server5xx => RecoverySignal::ParkExpired,
            Self::ModelMissing => RecoverySignal::ParkExpired,
            Self::CheckinRequired => RecoverySignal::CheckinConfirmed,
            Self::CanonicalDrift => RecoverySignal::Operator,
            Self::Allowance => RecoverySignal::Operator,
            Self::Manual => RecoverySignal::Operator,
            // Candidates are not parked; nothing "revives" them, adoption
            // is a reviewed decision.
            Self::CorrectionToFree | Self::OutOfSubstitutionRange => RecoverySignal::Operator,
        }
    }

    /// Whether a request that served the leg is this park's recovery signal.
    ///
    /// Only the parks this leg's own traffic wrote end that way: an automatic
    /// missing-model or 5xx park (a success is the next outcome), and a
    /// refusal the same traffic met (a free-tier 402, a spent balance), whose
    /// re-check a served request satisfies. Every other park waits for the
    /// fact that wrote it (a price, a catalog listing, a ledger reset, a
    /// credential, a person), and a success must not take it away: the
    /// quarantine marker is this rule's, the park merged onto it is not.
    pub const fn ends_on_a_served_request(self) -> bool {
        match self {
            Self::ModelMissing | Self::Server5xx | Self::FreeTierRefused | Self::Balance402 => true,
            Self::Gone
            | Self::PaidNow
            | Self::Quota90
            | Self::HourlyCap
            | Self::Expired
            | Self::Auth
            | Self::SubscriptionOnly
            | Self::CheckinRequired
            | Self::CanonicalDrift
            | Self::Allowance
            | Self::Manual
            | Self::CorrectionToFree
            | Self::OutOfSubstitutionRange => false,
        }
    }
}

/// One `[[leg]]` row.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LegRow {
    pub id: String,
    pub state: LegState,
    /// Why the leg is in `state`; omitted for an active leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ParkReason>,
    /// The park this build added to the closed list, in a key an older
    /// build ignores with a warning instead of refusing the file for a
    /// `reason` value it cannot parse. Written in place of `reason` by
    /// [`LegStateFile::to_toml`] for the reasons named in
    /// [`ParkReason::REFUSED_BY_OLDER_BUILD`]; a row read back keeps the
    /// value here and `reason` empty, and [`LegRow::park_reason`] names
    /// the park for either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub park_cause: Option<ParkReason>,
    /// A park newer than the `park_cause` list: the current base/main
    /// reads `park_cause` as the same closed enum and refuses a value it
    /// does not know there, but ignores a key it does not know with a
    /// warning and parks the leg by `state` alone. Written in place of
    /// `reason` by [`LegStateFile::to_toml`] for
    /// [`ParkReason::CanonicalDrift`]; a row read back keeps the value
    /// here and [`LegRow::park_reason`] names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_cause: Option<ParkReason>,
    /// When the park ends by itself; omitted means "until the recovery
    /// signal" (see [`crate::leg_state`]'s runtime counterpart, which
    /// stores that as a far-future instant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "rfc3339_opt")]
    pub parked_until: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "rfc3339_opt")]
    pub free_until: Option<SystemTime>,
    /// Where `free_until` came from (`expiration_date`, `retires_on`,
    /// announcement, ...); omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_until_source: Option<String>,
    /// The upstream model id the deployment sends under, when it differs
    /// from `id` (a deployment id). Written by the gateway so a reader that
    /// knows model ids, not deployment ids, can match the row. Omitted by
    /// older files and by rows whose id already is the model id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// The credential an auth park is about: the key it names was refused.
    /// Omitted by every other reason, by a nameless leg (which has no
    /// credential id) and by older files. A redeploy that puts another
    /// credential on the same leg id must not inherit the park, so a
    /// reader applies an auth row only while this is absent or names the
    /// leg's current credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// This row is a quarantine: an automatic park of the leg's missing-model
    /// family that a later automatic park repeated with no success between the
    /// two. It names no end because only a real success ends it, and it is
    /// exempted for the probe traffic that can produce one, so the leg is
    /// hidden from buyers rather than closed for everyone. A build that does
    /// not know this key ignores it with a warning and reads the row as an
    /// untimed park, which keeps the dead leg out.
    #[serde(default, skip_serializing_if = "is_false")]
    pub quarantine: bool,
    /// The automatic park this timed row records came from the missing-model
    /// family, not from the 5xx one. Both write one shape in the file (no
    /// reason, one end), so without this key a reader that turns a row back
    /// into repeat evidence cannot tell a transient 5xx park from a model the
    /// upstream does not know. A file written before the key existed, or by a
    /// build that does not write it, reads `false`: the evidence then waits
    /// for this build to observe the next park itself, which keeps a live leg
    /// visible instead of closing it on another family's outcome.
    #[serde(default, skip_serializing_if = "is_false")]
    pub missing_model_park: bool,
    #[serde(with = "rfc3339")]
    pub observed_at: SystemTime,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl LegRow {
    /// The reason of this row's park as this build names it. A row this
    /// build wrote for a reason an older build refuses carries that reason
    /// in `park_cause`, or in `drift_cause` for the reason the base build
    /// cannot parse there, and leaves `reason` empty, so they are never
    /// both set.
    pub fn park_reason(&self) -> Option<ParkReason> {
        self.reason.or(self.park_cause).or(self.drift_cause)
    }

    /// A parked leg is not selected; `parked_until = None` parks it until
    /// its recovery signal arrives.
    pub fn parked(
        id: impl Into<String>,
        reason: ParkReason,
        until: Option<SystemTime>,
        observed_at: SystemTime,
    ) -> Self {
        Self {
            id: id.into(),
            state: LegState::Parked,
            reason: Some(reason),
            park_cause: None,
            drift_cause: None,
            parked_until: until,
            free_until: None,
            free_until_source: None,
            upstream_model: None,
            credential: None,
            quarantine: false,
            missing_model_park: false,
            observed_at,
        }
    }

    /// A quarantine row: the automatic missing-model park that a later one
    /// repeated with no success between the two. It names no end, no reason
    /// and the upstream model it was observed on, and only a real success
    /// removes it.
    pub fn quarantined(
        id: impl Into<String>,
        upstream_model: impl Into<String>,
        observed_at: SystemTime,
    ) -> Self {
        Self {
            id: id.into(),
            state: LegState::Parked,
            reason: None,
            park_cause: None,
            drift_cause: None,
            parked_until: None,
            free_until: None,
            free_until_source: None,
            upstream_model: Some(upstream_model.into()),
            credential: None,
            quarantine: true,
            missing_model_park: false,
            observed_at,
        }
    }

    /// A leg seen but not adopted.
    pub fn candidate(id: impl Into<String>, reason: ParkReason, observed_at: SystemTime) -> Self {
        Self {
            id: id.into(),
            state: LegState::Candidate,
            reason: Some(reason),
            park_cause: None,
            drift_cause: None,
            parked_until: None,
            free_until: None,
            free_until_source: None,
            upstream_model: None,
            credential: None,
            quarantine: false,
            missing_model_park: false,
            observed_at,
        }
    }
}

/// One `[[auth]]` row: a credential-auth park, stored apart from the
/// leg's own park row so auth recovery cannot erase a cooldown or another
/// park of the same leg.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AuthRow {
    /// Deployment id the row closes while its credential is on that leg.
    pub id: String,
    /// The credential whose key was refused. Omitted for a nameless leg
    /// and by older writers; a row naming another credential is not this
    /// leg's park after a redeploy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// The upstream model id the deployment sends under, when it differs
    /// from `id`. Kept for the same readers as the leg rows' field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// When the auth park ends by itself; omitted means until its
    /// recovery signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "rfc3339_opt")]
    pub parked_until: Option<SystemTime>,
    #[serde(with = "rfc3339")]
    pub observed_at: SystemTime,
    /// How many of this credential's auth park windows were renewed after
    /// their previous end had already lapsed. A refusal inside an open
    /// window repeats it and does not count; each lapsed-window refusal
    /// proves the key was tried again and refused again. Zero for a first
    /// refusal and for a row written by a build that has no such field.
    /// Reaching [`AUTH_PARK_RECHECK_LIMIT`] leaves the row with no
    /// `parked_until`, so it waits for its recovery signal instead of
    /// ending by time.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rechecks: u32,
}

/// How many auth park windows a credential may be refused in before the
/// park stops ending by itself: the first refusal, then this many renewals
/// after a lapsed window. Two renewals mean three consecutive windows
/// refused, a key that has been dead across at least two full re-check
/// intervals. One renewal is not enough (a window can lapse while a slow
/// re-check is still in flight) and more would keep a dead free leg in the
/// buyer's list for weeks, because the weekly sweep is the only thing that
/// tries it.
pub const AUTH_PARK_RECHECK_LIMIT: u32 = 2;

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl AuthRow {
    pub fn parked(
        id: impl Into<String>,
        until: Option<SystemTime>,
        observed_at: SystemTime,
    ) -> Self {
        Self {
            id: id.into(),
            credential: None,
            upstream_model: None,
            parked_until: until,
            observed_at,
            rechecks: 0,
        }
    }
}

/// The whole file.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LegStateFile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leg: Vec<LegRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<AuthRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger: Vec<LedgerRow>,
}

/// One `[[ledger]]` row: a free limit G6/F4 enforce.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LedgerRow {
    /// Deployment or credential id the limit belongs to.
    pub id: String,
    #[serde(flatten)]
    pub ledger: FreeQuotaLedger,
    /// What has been consumed of `cap` so far.
    pub used: u64,
    /// When the window that `used` belongs to started, as epoch seconds.
    /// Absent or in the past relative to a reset that has since passed
    /// means the usage is from a window that is over.
    #[serde(default)]
    pub window_start: Option<u64>,
    /// The window (epoch seconds of its start) the account's last confirmed
    /// check-in belongs to; `None` when it has not checked in for the open
    /// window. Only read for a ledger that requires a daily check-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_in_window: Option<u64>,
}

impl LegStateFile {
    /// Parse the file and report its unknown keys. An unknown key is
    /// ignored and named in one warning per row (`[[leg]]` and `[[ledger]]`
    /// rows by id, a top-level key by file), so a file a newer or older
    /// version wrote still loads and every known key keeps its value. A
    /// syntax error, or a known key with a value that does not parse, is
    /// still an error: a malformed file must never load as "no park".
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), toml::de::Error> {
        // Two reads of one text. The typed read is the one that decides what
        // a known key means and refuses a value that does not parse; it goes
        // through the string deserializer so a TOML datetime stays a
        // datetime (a `toml::Value` hands a flattened row its datetimes as
        // strings). The untyped read only lists the keys this version does
        // not know.
        let file: Self = toml::from_str(text)?;
        // One row per leg: with two, the build would apply the last one
        // and a later poll the first, so an unchanged file could reverse
        // the routing after startup.
        let mut seen = std::collections::HashSet::new();
        for (index, row) in file.leg.iter().enumerate() {
            if !seen.insert(row.id.as_str()) {
                return Err(<toml::de::Error as serde::de::Error>::custom(format!(
                    "leg row {} repeats the deployment id `{}`",
                    index + 1,
                    row.id
                )));
            }
        }
        let mut seen_auth = std::collections::HashSet::new();
        for (index, row) in file.auth.iter().enumerate() {
            if !seen_auth.insert(row.id.as_str()) {
                return Err(<toml::de::Error as serde::de::Error>::custom(format!(
                    "auth row {} repeats the deployment id `{}`",
                    index + 1,
                    row.id
                )));
            }
        }
        let warnings = match toml::from_str::<toml::Value>(text)? {
            toml::Value::Table(table) => unknown_keys(&table),
            _ => Vec::new(),
        };
        Ok((file, warnings))
    }

    /// Read the file at `path`. A missing file is an empty state (no park,
    /// no ledger); any other read or parse error is returned so the caller
    /// decides whether to refuse the load. The second item names the
    /// unknown keys the file carried, one line per row (see [`Self::parse`]).
    ///
    /// Callers that build an executor want [`Self::read_strict`] instead:
    /// it names the file in the error and its `String` error cannot be
    /// dropped by `.ok()` without the result being `Option`, which is how
    /// a malformed file once became a silent "no park".
    pub fn load(path: &std::path::Path) -> std::io::Result<Self> {
        Self::load_with_warnings(path).map(|(file, _)| file)
    }

    /// [`Self::load`] with the unknown-key warnings kept for the caller.
    pub fn load_with_warnings(path: &std::path::Path) -> std::io::Result<(Self, Vec<String>)> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok((Self::default(), Vec::new()))
            }
            Err(err) => Err(err),
        }
    }

    /// Parse and read a file. An unreadable or malformed file is an error
    /// rather than a silent "no park". Unknown keys are tolerated and
    /// returned as warnings, one per row, for the caller to report.
    pub fn read_strict(path: &std::path::Path) -> Result<(Self, Vec<String>), String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|err| format!("{}: {err}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok((Self::default(), Vec::new()))
            }
            Err(err) => Err(format!("{}: {err}", path.display())),
        }
    }

    /// The file path next to the active config: `llmux-leg-state.toml` in
    /// its directory, unless the config sets `server.leg_state_path`.
    pub fn default_path(config_path: &std::path::Path) -> std::path::PathBuf {
        config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("llmux-leg-state.toml")
    }

    pub fn to_toml(&self) -> String {
        let mut copy = self.clone();
        for row in &mut copy.leg {
            let Some(reason) = row.reason else {
                continue;
            };
            if reason == ParkReason::CanonicalDrift {
                // The base/main reader parses `park_cause` as the same
                // closed enum and has no `canonical_drift`, so the value
                // there refuses the whole file after a rollback. A key the
                // base does not know is ignored with a warning, and the
                // row still parks the leg by `state` alone.
                row.reason = None;
                row.drift_cause = Some(reason);
            } else if reason.refused_by_older_build() {
                // An older build refuses the whole file for a `reason`
                // value it cannot parse and does not start after a
                // rollback. The row parks the leg by its `state` and
                // `parked_until` alone in that build, and this build
                // reads the cause back from `park_cause`.
                row.reason = None;
                row.park_cause = Some(reason);
            }
        }
        toml::to_string(&copy).expect("leg state serialises")
    }

    /// The row for `id`, if the file has one.
    pub fn leg(&self, id: &str) -> Option<&LegRow> {
        self.leg.iter().find(|row| row.id == id)
    }

    /// The auth park row for `id`, if the file has one.
    pub fn auth(&self, id: &str) -> Option<&AuthRow> {
        self.auth.iter().find(|row| row.id == id)
    }

    /// Replace the `[[auth]]` row whose id is `row.id`, or append `row`.
    pub fn upsert_auth(&mut self, row: AuthRow) {
        match self.auth.iter_mut().find(|existing| existing.id == row.id) {
            Some(existing) => *existing = row,
            None => self.auth.push(row),
        }
    }

    /// Replace the `[[leg]]` row whose id is `row.id`, or append `row`.
    /// Other rows and every `[[ledger]]` row are kept. Rows are compared
    /// whole, so writing an unchanged row changes nothing.
    pub fn upsert_leg(&mut self, row: LegRow) {
        match self.leg.iter_mut().find(|existing| existing.id == row.id) {
            Some(existing) => *existing = row,
            None => self.leg.push(row),
        }
    }

    /// Record a park the gateway re-records on every spent-balance answer
    /// in the file at `path`, without losing what is already there: the
    /// file is read again, the row is upserted (same id means replaced,
    /// other rows kept), and the result replaces the file atomically. A
    /// missing file starts an empty state, so the first park creates it; a
    /// file that does not parse is an error, never overwritten. The row's
    /// `parked_until` never moves earlier than the one already in the file,
    /// so a longer park an operator or a provider reset hint set stays, and
    /// the file is not rewritten when nothing would change.
    ///
    /// Two parks recorded at the same time for different legs (two
    /// requests, each answered 402) each read the file and write it back:
    /// under one exclusive lock on `path.lock` (load, upsert, write), so
    /// neither write can replace the other's row.
    pub fn extend_park(path: &std::path::Path, row: LegRow) -> std::io::Result<()> {
        Self::extend_park_all(path, vec![row])
    }

    /// Drop the rows named in `ids` from the file at `path`: a dropped row
    /// is a recovery (the leg is active again, with no park and no free
    /// window). One lock, one read, one write; nothing is written when no
    /// named row is there. A file that does not parse is an error, never
    /// overwritten.
    pub fn drop_legs(path: &std::path::Path, ids: &[String]) -> std::io::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let _lock = park_lock(path)?;
        let mut file = Self::load(path)?;
        let before = file.leg.len();
        file.leg.retain(|row| !ids.iter().any(|id| id == &row.id));
        let dropped = before - file.leg.len();
        if dropped > 0 {
            crate::persist::atomic_write(path, file.to_toml().as_bytes())?;
        }
        Ok(dropped)
    }

    /// Drop every auth park row that names `credential` from the file at
    /// `path`: an admin re-enabled the credential, so the rows must not
    /// park it again after a redeploy. Rows of other reasons, rows with no
    /// credential (older files) and other credentials' rows stay. One lock,
    /// one read, one write; nothing is written when no such row is there.
    /// A file that does not parse is an error, never overwritten.
    pub fn drop_auth_rows_of(path: &std::path::Path, credential: &str) -> std::io::Result<usize> {
        let _lock = park_lock(path)?;
        let mut file = Self::load(path)?;
        let before = file.leg.len() + file.auth.len();
        file.auth
            .retain(|row| row.credential.as_deref() != Some(credential));
        file.leg.retain(|row| {
            !(row.state == LegState::Parked
                && row.park_reason() == Some(ParkReason::Auth)
                && row.credential.as_deref() == Some(credential))
        });
        let dropped = before - (file.leg.len() + file.auth.len());
        if dropped > 0 {
            crate::persist::atomic_write(path, file.to_toml().as_bytes())?;
        }
        Ok(dropped)
    }

    /// Drop the automatic park row of one leg and one upstream model: the
    /// evidence a real success ended. A row this build wrote for an automatic
    /// cause is either a quarantine (the marker) or a reasonless timed row,
    /// so the pair (leg id, upstream model) names it; a row with a reason and
    /// no marker is a person's decision and stays, and so does a row naming
    /// another model (a retired target's outcome). A marker row that also
    /// carries a park another fact wrote keeps that park: the success answers
    /// the marker, not a price or a catalog listing. The absence of the row is
    /// the release every build understands, which is why a success removes it
    /// instead of writing a new state only this build can read.
    /// One lock, one read, one write; nothing is written when no row matches.
    pub fn drop_automatic_row_of(
        path: &std::path::Path,
        id: &str,
        upstream_model: &str,
    ) -> std::io::Result<usize> {
        let _lock = park_lock(path)?;
        let mut file = Self::load(path)?;
        // Only a row this rule's own family wrote is ended: a quarantine
        // (the marker) or a timed automatic park (the end). A quarantine
        // row is the marker whatever sits on it, because a refusal the probe
        // met is merged onto the marker rather than onto a row of its own;
        // the marker is this rule's, so a success on its target answers it.
        // A reasonless row with no end and no marker is an operator's
        // decision about the leg, and a row that names a reason and carries
        // no marker is a person's; both stay.
        let mut rows = std::mem::take(&mut file.leg);
        let mut ended = 0;
        rows.retain_mut(|row| {
            let own_family =
                row.quarantine || (row.park_reason().is_none() && row.parked_until.is_some());
            if !(row.id == id
                && row.state == LegState::Parked
                && own_family
                && row.upstream_model.as_deref() == Some(upstream_model))
            {
                return true;
            }
            // A success ends the marker and the parks this leg's own traffic
            // wrote. A park another fact wrote recovers only on its own
            // signal: the marker goes and the park stays, with its reason and
            // its end, because a success proves the leg serves, not that its
            // price returned to zero or that its id is listed again.
            if row.quarantine
                && row
                    .park_reason()
                    .is_some_and(|reason| !reason.ends_on_a_served_request())
            {
                ended += 1;
                row.quarantine = false;
                row.missing_model_park = false;
                return true;
            }
            ended += 1;
            // The success ends the park, not the provider's own free-offer
            // deadline: this row also carries when the scan saw the leg stop
            // being free, and it is the only record routing has of that.
            // Clear the park and keep the leg as an active row instead of
            // deleting the deadline with it.
            if row.free_until.is_none() && row.free_until_source.is_none() {
                return false;
            }
            row.state = LegState::Active;
            row.reason = None;
            row.park_cause = None;
            row.drift_cause = None;
            row.parked_until = None;
            row.quarantine = false;
            row.missing_model_park = false;
            row.credential = None;
            true
        });
        file.leg = rows;
        if ended > 0 {
            crate::persist::atomic_write(path, file.to_toml().as_bytes())?;
        }
        Ok(ended)
    }

    /// Drop the auth history a request at `served_at` proved stale: the
    /// credential served a request, so every row naming it that still ended
    /// by time was a refusal before that success, and its renewal count
    /// belongs to a window that is over. Rows waiting for their recovery
    /// signal (no `parked_until`) stay: only a person ends those. A row
    /// observed after the success is a newer refusal and stays too, so a
    /// refusal the routing saw after this write cannot be erased by it.
    /// `credential` names the key; `None` is a nameless leg, whose own row
    /// is the only one the success proves. One lock, one read and one
    /// write; nothing is written when no row matches, and a file that does
    /// not parse is an error, never overwritten.
    pub fn drop_lapsed_auth_rows_of(
        path: &std::path::Path,
        id: &str,
        credential: Option<&str>,
        served_at: SystemTime,
    ) -> std::io::Result<usize> {
        let _lock = park_lock(path)?;
        let mut file = Self::load(path)?;
        let before = file.auth.len() + file.leg.len();
        let same_key = |row_credential: Option<&str>, row_id: &str| match credential {
            Some(credential) => row_credential == Some(credential),
            None => row_credential.is_none() && row_id == id,
        };
        file.auth.retain(|row| {
            !(same_key(row.credential.as_deref(), &row.id)
                && row.parked_until.is_some()
                && row.observed_at <= served_at)
        });
        file.leg.retain(|row| {
            !(row.state == LegState::Parked
                && row.park_reason() == Some(ParkReason::Auth)
                && same_key(row.credential.as_deref(), &row.id)
                && row.parked_until.is_some()
                && row.observed_at <= served_at)
        });
        let dropped = before - (file.auth.len() + file.leg.len());
        if dropped > 0 {
            crate::persist::atomic_write(path, file.to_toml().as_bytes())?;
        }
        Ok(dropped)
    }

    /// Record credential-auth park rows in the file at `path`, apart from
    /// the legs' own rows. One lock, one read and one write; a new row
    /// never shortens the auth park already in the file. Returns the row the
    /// file now holds for each input row, in input order: a caller that
    /// owns the leg's runtime auth slot applies the merged end from here,
    /// so a park with no end closes the running leg without waiting for a
    /// poll that may be turned off.
    pub fn extend_auth_park_all(
        path: &std::path::Path,
        rows: Vec<AuthRow>,
    ) -> std::io::Result<Vec<AuthRow>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let _lock = park_lock(path)?;
        let mut file = Self::load(path)?;
        let mut changed = false;
        let mut merged = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row.id.clone();
            changed |= Self::merge_auth_park(&mut file, row.clone());
            merged.push(file.auth(&id).cloned().unwrap_or(row));
        }
        if changed {
            crate::persist::atomic_write(path, file.to_toml().as_bytes())?;
        }
        Ok(merged)
    }

    /// The merge `extend_auth_park_all` performs. The latest failure names
    /// the credential and model, and while the window is open the park end
    /// only moves later. A refusal that arrives while the previous window is
    /// still open repeats the park and is not a new window. A refusal that
    /// arrives after the window lapsed proves the credential was tried again
    /// and refused again, so it counts a renewal; at
    /// [`AUTH_PARK_RECHECK_LIMIT`] renewals the row stops ending by itself
    /// and waits for its recovery signal, the row's removal (the admin
    /// re-enable that clears the credential, or an operator dropping it).
    ///
    /// The row's key is the deployment, not the credential, and a deployment
    /// can be given another credential without any code change. When both
    /// rows name a credential and they differ, the existing row is the
    /// previous key's history: it is replaced by the new row as given (first
    /// window, its own end), never merged into it. A row with no credential
    /// keeps its meaning and is merged as before.
    fn merge_auth_park(file: &mut LegStateFile, mut row: AuthRow) -> bool {
        if let Some(existing) = file.auth(&row.id) {
            // A deployment's id is the row's key, but a deployment can be
            // given another credential without any code change. A row that
            // names a different credential than the failure names is that
            // key's history, not this key's: the new key starts its first
            // window, with its own end, and inherits neither the count nor an
            // end that was dropped. Rows without a credential (an older file,
            // a nameless leg) keep their meaning and are merged as before.
            let renamed = match (&existing.credential, &row.credential) {
                (Some(old), Some(new)) => old != new,
                _ => false,
            };
            if !renamed {
                match existing.parked_until {
                    // Already waiting on its recovery signal: a later refusal
                    // is the same state, never a new window to count, and the
                    // new park must not put an end back on it.
                    None => {
                        row.rechecks = existing.rechecks;
                        row.parked_until = None;
                    }
                    // The window is still open, so this refusal repeats it.
                    Some(end) if end > row.observed_at => {
                        row.rechecks = existing.rechecks;
                        row.parked_until = later_end(existing.parked_until, row.parked_until);
                    }
                    // The window had lapsed before this refusal: the key was
                    // tried again after the park, and refused again.
                    Some(_) => {
                        row.rechecks = existing.rechecks.saturating_add(1);
                        if row.rechecks >= AUTH_PARK_RECHECK_LIMIT {
                            row.parked_until = None;
                        }
                    }
                }
                row.observed_at = existing.observed_at.max(row.observed_at);
                if existing == &row {
                    return false;
                }
            }
        }
        file.upsert_auth(row);
        true
    }

    /// [`extend_park`](Self::extend_park) for several rows at once: one
    /// lock, one read, one write. The rows are merged in the order given.
    pub fn extend_park_all(path: &std::path::Path, rows: Vec<LegRow>) -> std::io::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        Self::replace_locked(path, |mut file| {
            for row in rows {
                Self::merge_park(&mut file, row);
            }
            (file, ())
        })
    }

    /// Replace the whole file under the same writer lock used for gateway
    /// park updates. The current file is read only after the lock is held,
    /// the caller transforms that latest state, and the result is written
    /// atomically before the lock is released. Expensive outside input, such
    /// as a discovery catalog read, belongs before this call rather than in
    /// the transformation.
    pub fn replace_locked<T>(
        path: &std::path::Path,
        replace: impl FnOnce(Self) -> (Self, T),
    ) -> std::io::Result<T> {
        // The lock lives as long as this binding, through the write.
        let _lock = park_lock(path)?;
        let current = Self::load(path)?;
        let (next, output) = replace(current);
        crate::persist::atomic_write(path, next.to_toml().as_bytes())?;
        Ok(output)
    }

    /// The merge `extend_park` performs, once the file is loaded, for a
    /// caller that holds the whole next state in memory. The discovery
    /// overlay in `llmux-import` writes the file from one provider's scan
    /// and applies this same rule to the park it records.
    ///
    /// A new park never shortens the one in the file and never forgets the
    /// leg's free window. The end is compared under [`later_end`]: no end
    /// (until the recovery signal) is later than any end.
    ///
    /// | Existing row | New row | End written | Reason written |
    /// | --- | --- | --- | --- |
    /// | parked, any reason, end E | parked, any reason, end N | `later_end(E, N)` | the reason of the row whose end was kept; the new one when the ends are equal |
    /// | not parked (`active`, `candidate`) | parked | the new row's | the new row's |
    ///
    /// "The reason" is [`LegRow::park_reason`]: a row read from the file
    /// may carry it in `park_cause` (see [`LegStateFile::to_toml`]), and it
    /// is kept whole, in whichever field it is in.
    /// | any, with a free window | the same, without one | unchanged | unchanged |
    pub fn merge_park(file: &mut LegStateFile, mut row: LegRow) {
        if let Some(existing) = file.leg(&row.id) {
            // Compared as this build names the park: a row read back
            // carries an auth park in `park_cause`, the new row in
            // `reason`, and the two are the same park.
            let same_park =
                existing.state == row.state && existing.park_reason() == row.park_reason();
            let existing_is_parked = existing.state == LegState::Parked;
            // A quarantine is one target's evidence and it names no end. It
            // must never lend that open end to another cause's park, which
            // would turn it into a park only a person can lift. Any row that
            // is not the same reasonless automatic park on the same target
            // replaces it outright; the same-target repeat keeps the marker,
            // because the new timed park is the evidence the quarantine
            // already holds.
            if existing.quarantine {
                if existing.upstream_model == row.upstream_model {
                    // Same target: the marker stays, because a quarantine
                    // ends only on a real success and every other row of this
                    // target is a different park, not that success. A
                    // reasonless automatic repeat is the marker itself and
                    // names no end; a reasoned park keeps its own end, so the
                    // probe the quarantine lets through is gated for that
                    // refusal's lifetime while buyers stay out either way.
                    row.quarantine = true;
                    if row.park_reason().is_none() {
                        row.parked_until = None;
                        row.missing_model_park = false;
                    }
                    let free_until = existing.free_until;
                    let free_until_source = existing.free_until_source.clone();
                    if row.free_until.is_none() {
                        row.free_until = free_until;
                        row.free_until_source = free_until_source;
                    }
                    file.upsert_leg(row);
                    return;
                }
                let free_until = existing.free_until;
                let free_until_source = existing.free_until_source.clone();
                if row.free_until.is_none() {
                    row.free_until = free_until;
                    row.free_until_source = free_until_source;
                }
                file.upsert_leg(row);
                return;
            }
            // The end of the park is a property of the leg, so a park of
            // another reason keeps the longer end and the reason that
            // goes with it.
            let keep_existing_reason = existing_is_parked
                && !same_park
                && existing.parked_until != row.parked_until
                && later_end(existing.parked_until, row.parked_until) == existing.parked_until;
            if keep_existing_reason {
                row.reason = existing.reason;
                row.park_cause = existing.park_cause;
                row.drift_cause = existing.drift_cause;
                // The credential belongs to the reason kept: an auth park
                // kept over a new park of another reason keeps its name,
                // and a new auth park over an older park names the
                // credential that was refused now.
                row.credential = existing.credential.clone();
            }
            if row.park_reason() != Some(ParkReason::Auth) {
                row.credential = None;
            }
            // An automatic park (a reasonless row) is an outcome of the
            // upstream target that produced it, not of the leg id: a timed row
            // that names another model than this one is a retired target's
            // park, and its later end must not be written under the new
            // model's name. Only two timed, reasonless parks for two named
            // models are outcomes of different targets: a row that carries its
            // own reason, or one without an end, is a decision about the leg
            // and keeps the longer end (no end being the longest), as it did.
            let another_automatic_target = existing_is_parked
                && existing.park_reason().is_none()
                && row.park_reason().is_none()
                && existing.parked_until.is_some()
                && row.parked_until.is_some()
                && matches!(
                    (&existing.upstream_model, &row.upstream_model),
                    (Some(retired), Some(current)) if retired != current
                );
            if existing_is_parked && !another_automatic_target {
                row.parked_until = later_end(existing.parked_until, row.parked_until);
            }
            if row.free_until.is_none() {
                // The free window is a fact about the leg, not about this
                // park: a spent-balance park must not forget when the leg
                // stops being free.
                row.free_until = existing.free_until;
                row.free_until_source = existing.free_until_source.clone();
            }
            if same_park
                && existing.parked_until == row.parked_until
                && existing.upstream_model == row.upstream_model
                && existing.free_until == row.free_until
                && existing.free_until_source == row.free_until_source
                && existing.credential == row.credential
                && existing.quarantine == row.quarantine
                && existing.missing_model_park == row.missing_model_park
            {
                return;
            }
            row.observed_at = existing.observed_at.max(row.observed_at);
        }
        file.upsert_leg(row);
    }
}

/// The later of two park ends, where no end (parked until the recovery
/// signal) is later than any end.
fn later_end(a: Option<SystemTime>, b: Option<SystemTime>) -> Option<SystemTime> {
    match (a, b) {
        (None, _) | (_, None) => None,
        (Some(a), Some(b)) => Some(a.max(b)),
    }
}

/// How long a writer waits for the leg state file's lock before giving
/// up. A request records a spent-balance park on its own path to the
/// client, so it must not queue behind a slow or stuck writer for long.
pub const PARK_LOCK_WAIT: Duration = Duration::from_millis(2_000);
const PARK_LOCK_RETRY: Duration = Duration::from_millis(20);

/// Take the exclusive lock that serializes writers of the leg state file
/// at `path`: `<path>.lock`, next to it, created when missing, held by the
/// returned file for as long as it lives. Other writers of the same file
/// family (the observed-model file beside it) use the same call on their
/// own path. The lock is polled without blocking; when another writer holds
/// it for longer than [`PARK_LOCK_WAIT`] this returns
/// [`std::io::ErrorKind::TimedOut`] and the file is left alone.
pub(crate) fn park_lock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    park_lock_within(path, PARK_LOCK_WAIT)
}

/// [`park_lock`] with its wait given by the caller (a test keeps it short).
fn park_lock_within(path: &std::path::Path, wait: Duration) -> std::io::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path(path))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::WouldBlock || std::time::Instant::now() >= deadline {
            return Err(match err.kind() {
                std::io::ErrorKind::WouldBlock => {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, err)
                }
                _ => err,
            });
        }
        std::thread::sleep(PARK_LOCK_RETRY.min(deadline - std::time::Instant::now()));
    }
}

/// How long a read-and-apply step waits for a writer commit to finish.
/// The lock covers only a file read and atomic write, never upstream input,
/// so this is short beside the leg-state poll cadence. It is bounded: a
/// writer that never releases the lock must never stop the poll forever.
const LEG_STATE_READ_LOCK_WAIT: Duration = Duration::from_millis(250);

/// Take the leg state file's writer lock for one read-and-apply step, so a
/// commit cannot land between the read and the apply. Returns `Ok(None)`
/// when a writer (or another reader applying) still holds it after the
/// bounded wait. The caller has not confirmed the file then: an older read
/// is not current state and must not be applied.
#[doc(hidden)]
pub fn leg_state_read_lock(path: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    match park_lock_within(path, LEG_STATE_READ_LOCK_WAIT) {
        Ok(lock) => Ok(Some(lock)),
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => Ok(None),
        Err(err) => Err(err),
    }
}

/// Where the writer lock of the leg state file at `path` lives.
fn lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    path.with_file_name(name)
}

impl LedgerReset {
    /// The first reset strictly after `now`. `None` never resets; `At`
    /// resets once and never again afterwards. A `WeeklyUtc` weekday must be
    /// 1..=7; anything else never resets so a bad row fails closed.
    ///
    /// Calendar arithmetic uses `time`'s date types only (no `Months` or
    /// `Duration::days`, which need features this crate does not enable):
    /// a day is 86,400 seconds, and a month is found by walking year and
    /// month numbers, which is exact and needs no leap rule of its own.
    pub fn next_reset(&self, now: SystemTime) -> Option<SystemTime> {
        const DAY: i64 = 86_400;
        let stamp = OffsetDateTime::from(now);
        // Seconds since the epoch at 00:00 UTC on `stamp`'s date.
        let today_secs = stamp.unix_timestamp()
            - i64::from(stamp.hour()) * 3_600
            - i64::from(stamp.minute()) * 60
            - i64::from(stamp.second());
        let at_secs = |secs: i64| {
            OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .map(SystemTime::from)
        };
        match self {
            Self::DailyUtc => at_secs(today_secs + DAY).filter(|next| *next > now),
            Self::WeeklyUtc { weekday } => {
                let target = match *weekday {
                    1..=7 => i64::from(*weekday) - 1,
                    _ => return None,
                };
                let today = i64::from(stamp.weekday().number_from_monday()) - 1;
                // The coming `weekday`, never today: a reset on the weekday
                // itself already happened at 00:00.
                let mut ahead = (target - today).rem_euclid(7);
                if ahead == 0 {
                    ahead = 7;
                }
                at_secs(today_secs + DAY * ahead).filter(|next| *next > now)
            }
            Self::MonthlyUtc => {
                let (year, month) = (stamp.year(), stamp.month() as u8);
                let (year, month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                let first =
                    time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, 1)
                        .ok()?;
                at_secs(first.midnight().assume_utc().unix_timestamp()).filter(|next| *next > now)
            }
            Self::At(at) => (at > &now).then_some(*at),
            Self::None => None,
        }
    }
}

/// One known free capacity: what a provider grants for free, in which unit,
/// when it fills up again, and the document that says so. The table
/// [`FREE_CAPS`] is the single place these facts live; a leg without a row
/// is not ledgered (no cap is invented).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreeCap {
    /// Ledger scope id: a credential id, or a `[[shared_quotas]]` family name.
    pub scope: &'static str,
    pub cap: u64,
    pub unit: LedgerUnit,
    pub reset: LedgerReset,
    /// When the offer stops being free; `None` when not announced.
    pub free_until: Option<SystemTime>,
    /// Where the cap comes from (provider document, measured response).
    pub source: &'static str,
    /// What the account must have for the offer to apply at all (a top-up
    /// total, a plan). An account-level fact, never a model fact: the
    /// ledger records whether the account meets it, and until it is
    /// confirmed the cap is not enforced and the account's legs are not
    /// advertised free. `None` when the offer needs nothing.
    pub account_requirement: Option<&'static str>,
}

/// Share of a cap at which a leg parks with `quota_90`.
pub const PARK_RATIO: u64 = 90;

/// The known free capacities, from the provider table of the supply-repair
/// work order (2026-12-04). A row is a fact with its source; the ledger
/// enforces it. Rows whose cap is a documented number are enforced to 90%;
/// rows whose cap is not public carry `source` saying so and are not
/// enforced until an operator sets a cap (fail-closed: no invented number).
pub const FREE_CAPS: &[FreeCap] = &[
    // "Free: 100,000,000 tokens per account per day", 00:00 UTC reset.
    FreeCap {
        scope: "100milionseek",
        cap: 100_000_000,
        unit: LedgerUnit::Tokens,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "100milionseek docs: Free 100,000,000 tokens per account per day, 00:00 UTC",
        account_requirement: None,
    },
    // New accounts: 50 requests/day, 00:00 UTC. After Rp10,000 of top-ups:
    // 1,000 requests/day and 10 rpm, same reset. One row per account grade.
    FreeCap {
        scope: "kenari-new",
        cap: 50,
        unit: LedgerUnit::Requests,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "Kenari pricing: free tier 50 requests/day for new accounts, 00:00 UTC",
        account_requirement: None,
    },
    FreeCap {
        scope: "kenari-topped-up",
        cap: 1_000,
        unit: LedgerUnit::Requests,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "Kenari pricing: after Rp10,000 top-ups 1,000 requests/day at 10 rpm, 00:00 UTC",
        account_requirement: None,
    },
    // "$0.01 per request" is a price, not a cap: 10,000 free requests a day
    // at that price, answered with 429 `daily_limit_reached` past it.
    FreeCap {
        scope: "cantrust",
        cap: 10_000,
        unit: LedgerUnit::Requests,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "CanTrust /api/models: tier=free models cost $0.01 per request; past the daily limit 429 daily_limit_reached",
        account_requirement: None,
    },
    // "25M free tokens daily — after $7 or more in top-ups" (banner). The
    // work order records 10M+10M for the free plan; the two add up, so the
    // enforced cap is their sum until the account's plan is known.
    FreeCap {
        scope: "apinex-free",
        cap: 20_000_000,
        unit: LedgerUnit::Tokens,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "Apinex banner: free tokens daily for accounts with $7 or more in top-ups; work order 2026-12-04 lists the free plan as 10M+10M",
        account_requirement: Some("Apinex: free daily tokens open only for accounts with $7 or more in lifetime top-ups; our account top-up total is unconfirmed (user checking)"),
    },
    // Google Free Tier RPM/RPD are not published per model; the ledger
    // fails closed: no cap is enforced until an operator supplies one.
    FreeCap {
        scope: "google-free-tier",
        cap: 0,
        unit: LedgerUnit::Requests,
        reset: LedgerReset::DailyUtc,
        free_until: None,
        source: "Google AI Studio Free Tier docs do not publish per-model RPM/RPD: no cap enforced (fail-closed, operator sets one)",
        account_requirement: None,
    },
];

/// The known free capacity for `scope`, if the table has one.
pub fn free_cap(scope: &str) -> Option<&'static FreeCap> {
    FREE_CAPS.iter().find(|cap| cap.scope == scope)
}

/// Whether a leg on this cap parks now: `false` for a cap of 0 (unknown,
/// not enforced) and true once `used` reaches [`PARK_RATIO`] percent of it.
pub fn at_park_threshold(cap: &FreeCap, used: u64) -> bool {
    cap_reached(cap.cap, used)
}

/// The same line for a bare cap and usage, so callers with only the two
/// numbers (a ledger row, a runtime ledger) need no `FreeCap`.
pub fn cap_reached(cap: u64, used: u64) -> bool {
    cap > 0 && used.saturating_mul(100) >= cap.saturating_mul(PARK_RATIO)
}

/// What the doctor knows about one leg, for the free-limit ledger table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegFact {
    pub id: String,
    /// The credential the leg draws on, if any.
    pub credential: Option<String>,
    /// The `[[shared_quotas]]` family the leg belongs to, if any.
    pub shared_quota: Option<String>,
    /// `disabled = true` in config, for the leg or its credential.
    pub config_disabled: bool,
    /// Parked in the leg state file at `now`.
    pub parked: bool,
}

/// One ledger as the doctor prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LedgerView {
    pub scope: String,
    pub cap: u64,
    pub unit: LedgerUnit,
    pub used: u64,
    /// Percent of the cap used; 0 for a cap of 0.
    pub percent: u64,
    pub reset: LedgerReset,
    /// The next reset after `now`, when there is one.
    pub next_reset: Option<SystemTime>,
    pub free_until: Option<SystemTime>,
    /// Whether the legs on this ledger must be parked now (past 90%).
    pub past_threshold: bool,
    /// The legs this ledger meters, by id.
    pub legs: Vec<String>,
    /// Legs past the 90% line that are still active: neither parked in the
    /// state file nor disabled in config. The doctor's failure condition.
    pub active_past_threshold: Vec<String>,
}

/// The keys of a `[[leg]]` row this version reads.
const LEG_ROW_KEYS: &[&str] = &[
    "id",
    "state",
    "reason",
    "park_cause",
    "drift_cause",
    "parked_until",
    "free_until",
    "free_until_source",
    "upstream_model",
    "credential",
    "quarantine",
    "missing_model_park",
    "observed_at",
];
/// The keys of a `[[ledger]]` row this version reads.
const LEDGER_ROW_KEYS: &[&str] = &[
    "id",
    "cap",
    "unit",
    "reset",
    "free_until",
    "used",
    "window_start",
];
/// The keys of an `[[auth]]` row this version reads.
const AUTH_ROW_KEYS: &[&str] = &[
    "id",
    "credential",
    "upstream_model",
    "parked_until",
    "observed_at",
    "rechecks",
];
/// The top-level keys of the file this version reads.
const FILE_KEYS: &[&str] = &["leg", "auth", "ledger"];

/// One warning per row that carries keys this version does not read. Keys
/// are named in alphabetical order (a `toml::Table` is a map, not the
/// file's order), so the warning text is stable. A row is named by its id;
/// the file itself by nothing.
fn unknown_keys(table: &toml::Table) -> Vec<String> {
    fn extra(known: &[&str], row: &toml::Table) -> Vec<String> {
        row.keys()
            .filter(|key| !known.contains(&key.as_str()))
            .cloned()
            .collect()
    }
    let mut warnings = Vec::new();
    for key in extra(FILE_KEYS, table) {
        warnings.push(format!(
            "leg state file: unknown top-level key {key} (ignored)"
        ));
    }
    for (kind, known) in [
        ("leg", LEG_ROW_KEYS),
        ("auth", AUTH_ROW_KEYS),
        ("ledger", LEDGER_ROW_KEYS),
    ] {
        let Some(rows) = table.get(kind).and_then(toml::Value::as_array) else {
            continue;
        };
        for row in rows.iter().filter_map(toml::Value::as_table) {
            let keys = extra(known, row);
            if keys.is_empty() {
                continue;
            }
            let id = row.get("id").and_then(toml::Value::as_str).unwrap_or("?");
            let (plural, keys) = match keys.as_slice() {
                [one] => ("key", one.clone()),
                _ => ("keys", keys.join(", ")),
            };
            warnings.push(format!(
                "leg state file: [[{kind}]] row \"{id}\" has unknown {plural} {keys} (ignored)"
            ));
        }
    }
    warnings
}

impl FreeQuotaLedger {
    /// The share of the cap `used` is, in whole percent; 0 for a cap of 0.
    pub fn percent(&self, used: u64) -> u64 {
        if self.cap == 0 {
            return 0;
        }
        (used.saturating_mul(100) / self.cap).min(100)
    }

    /// The legs of `facts` this ledger meters, in order: those whose
    /// credential or `shared_quota` family is `scope`, or whose own id is.
    /// This is the executor's rule too, so the doctor and routing agree.
    pub fn meters<'a>(&self, scope: &str, facts: &'a [LegFact]) -> Vec<&'a str> {
        facts
            .iter()
            .filter(|fact| {
                fact.id == scope
                    || fact.shared_quota.as_deref() == Some(scope)
                    || fact.credential.as_deref() == Some(scope)
            })
            .map(|fact| fact.id.as_str())
            .collect()
    }
}

/// Build the doctor's ledger table: one view per `[[ledger]]` row, with the
/// legs it meters and which of them are past the 90% line and still active.
pub fn ledger_views(rows: &[LedgerRow], facts: &[LegFact], now: SystemTime) -> Vec<LedgerView> {
    rows.iter()
        .map(|row| {
            let legs = row.ledger.meters(&row.id, facts);
            let past_threshold = cap_reached(row.ledger.cap, row.used);
            let active_past_threshold = if past_threshold {
                legs.iter()
                    .filter(|id| {
                        facts
                            .iter()
                            .any(|fact| fact.id == **id && !fact.parked && !fact.config_disabled)
                    })
                    .map(|id| (*id).to_owned())
                    .collect()
            } else {
                Vec::new()
            };
            LedgerView {
                scope: row.id.clone(),
                cap: row.ledger.cap,
                unit: row.ledger.unit,
                used: row.used,
                percent: row.ledger.percent(row.used),
                reset: row.ledger.reset.clone(),
                next_reset: row.ledger.reset.next_reset(now),
                free_until: row.ledger.free_until,
                past_threshold,
                legs: legs.iter().map(|id| (*id).to_owned()).collect(),
                active_past_threshold,
            }
        })
        .collect()
}

/// Whether a 402 body says the model needs a subscription rather than a
/// balance top-up: the word "subscription" anywhere in it, ignoring case.
/// A body without it is a balance 402.
pub fn subscription_only_402(body: &[u8]) -> bool {
    body.windows(b"subscription".len())
        .any(|window| window.eq_ignore_ascii_case(b"subscription"))
}

/// Whether a 402 or 429 body carries Google's free-tier quota metric
/// (`..._free_tier_input_token_count` and its siblings): the provider
/// refused this model on the free tier, or used up its free allowance.
/// That is a verdict about the model on the key, not about the key's
/// balance, so it parks that leg alone and is the tier verdict's evidence.
pub fn free_tier_metric(body: &[u8]) -> bool {
    body.windows(b"_free_tier_".len())
        .any(|window| window.eq_ignore_ascii_case(b"_free_tier_"))
}

/// The park instant for a reason with no timed end: ten years from now,
/// far enough that every comparison in the gateway treats the leg as parked
/// until a recovery signal clears the row. The real fact ("no signal, not
/// timed") lives in `reason`, which stays in the file.
pub fn until_recovery_signal() -> SystemTime {
    SystemTime::now() + Duration::from_secs(10 * 365 * 86_400)
}

/// The instant a parked leg comes back: the row's `parked_until`, or the
/// far-future recovery-signal instant when the park waits on a signal.
pub fn park_until(until: Option<SystemTime>) -> SystemTime {
    until.unwrap_or_else(until_recovery_signal)
}

/// Whether a new free variant may stand in for a canonical model id
/// (MODEL-IDENTITY-RULES §12: never pick a different version by name alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstitutionVerdict {
    /// Same version, only a speed or tier grade differs (`-fast`,
    /// `-ultrafast`): the candidate may be adopted after one probe.
    Allowed,
    /// The version numbers differ (1.2 vs 1.3): a candidate only.
    DifferentVersion,
}

/// Speed or tier suffixes that do not change a model's version.
const GRADE_SUFFIXES: &[&str] = &["-fast", "-ultrafast", "-mini", "-nano", "-lite"];

/// Judge a free variant `candidate` against the canonical id `canonical`.
/// Both are compared with grade suffixes removed, so `x-1.2-fast` and
/// `x-1.2-ultrafast` are the same version as `x-1.2`; any other difference
/// is a different version and stays a candidate.
pub fn judge_substitution(canonical: &str, candidate: &str) -> SubstitutionVerdict {
    fn strip(id: &str) -> &str {
        GRADE_SUFFIXES
            .iter()
            .find(|suffix| id.ends_with(*suffix))
            .map_or(id, |suffix| &id[..id.len() - suffix.len()])
    }
    if strip(canonical) == strip(candidate) {
        SubstitutionVerdict::Allowed
    } else {
        SubstitutionVerdict::DifferentVersion
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErrorKind, UpstreamError};
    use bytes::Bytes;

    #[test]
    fn every_reason_has_a_recovery_signal() {
        // Table-driven: one expected signal per variant, so a new variant
        // without a row fails here, not at runtime.
        let table = [
            (ParkReason::Gone, RecoverySignal::CatalogRelisted),
            (ParkReason::PaidNow, RecoverySignal::PriceZeroAgain),
            (ParkReason::Quota90, RecoverySignal::LedgerReset),
            (ParkReason::Expired, RecoverySignal::LaterFreeUntil),
            (ParkReason::Balance402, RecoverySignal::CredentialRecheck),
            (
                ParkReason::FreeTierRefused,
                RecoverySignal::CredentialRecheck,
            ),
            (ParkReason::Auth, RecoverySignal::AuthSucceeded),
            (ParkReason::SubscriptionOnly, RecoverySignal::Operator),
            (ParkReason::Server5xx, RecoverySignal::ParkExpired),
            (ParkReason::ModelMissing, RecoverySignal::ParkExpired),
            (
                ParkReason::CheckinRequired,
                RecoverySignal::CheckinConfirmed,
            ),
            (ParkReason::CanonicalDrift, RecoverySignal::Operator),
            (ParkReason::Allowance, RecoverySignal::Operator),
            (ParkReason::Manual, RecoverySignal::Operator),
            (ParkReason::CorrectionToFree, RecoverySignal::Operator),
            (ParkReason::OutOfSubstitutionRange, RecoverySignal::Operator),
        ];
        for (reason, signal) in table {
            assert_eq!(reason.recovery_signal(), signal, "{reason:?}");
        }
    }

    #[test]
    fn a_few_automatic_parks_end_on_a_served_request() {
        // Only the parks this leg's own traffic wrote end on a success; every
        // other park waits for the fact that wrote it. A variant that starts
        // or stops ending that way shows up in this row first.
        let table = [
            (ParkReason::ModelMissing, true),
            (ParkReason::Server5xx, true),
            (ParkReason::FreeTierRefused, true),
            (ParkReason::Balance402, true),
            (ParkReason::Gone, false),
            (ParkReason::PaidNow, false),
            (ParkReason::Quota90, false),
            (ParkReason::HourlyCap, false),
            (ParkReason::Expired, false),
            (ParkReason::Auth, false),
            (ParkReason::SubscriptionOnly, false),
            (ParkReason::CheckinRequired, false),
            (ParkReason::CanonicalDrift, false),
            (ParkReason::Allowance, false),
            (ParkReason::Manual, false),
            (ParkReason::CorrectionToFree, false),
            (ParkReason::OutOfSubstitutionRange, false),
        ];
        for (reason, ends) in table {
            assert_eq!(reason.ends_on_a_served_request(), ends, "{reason:?}");
        }
    }

    #[test]
    fn a_quarantine_survives_a_timed_park_of_the_same_target_and_is_replaced_by_another() {
        // The same target's next automatic park keeps the quarantine, and
        // writes no end: the evidence that ended the window is the repeat
        // the quarantine already records.
        let mut file = LegStateFile::default();
        let now = SystemTime::now();
        LegStateFile::merge_park(&mut file, LegRow::quarantined("leg", "m1", now));
        let timed = LegRow {
            parked_until: Some(now + std::time::Duration::from_secs(60)),
            quarantine: false,
            ..LegRow::quarantined("leg", "m1", now)
        };
        LegStateFile::merge_park(&mut file, timed);
        let row = file.leg("leg").expect("row");
        assert!(row.quarantine, "{row:?}");
        assert_eq!(row.parked_until, None, "the repeat writes no end: {row:?}");

        // Another target's timed automatic park replaces it outright: the
        // quarantine's open end must not swallow a park it does not explain.
        let mut file = LegStateFile::default();
        LegStateFile::merge_park(&mut file, LegRow::quarantined("leg", "m1", now));
        let mut other = LegRow::quarantined("leg", "m2", now);
        other.quarantine = false;
        other.parked_until = Some(now + std::time::Duration::from_secs(60));
        LegStateFile::merge_park(&mut file, other);
        let row = file.leg("leg").expect("row");
        assert!(!row.quarantine, "{row:?}");
        assert_eq!(row.upstream_model.as_deref(), Some("m2"), "{row:?}");
        assert!(row.parked_until.is_some(), "{row:?}");
    }

    #[test]
    fn a_quarantine_row_parses_without_a_warning_and_round_trips() {
        // A row this build writes is a reasonless untimed park plus the
        // marker, and this build knows the key, so reading it reports no
        // unknown key. A row without the marker still parses as `false`.
        let text = LegStateFile {
            leg: vec![LegRow::quarantined("leg", "m1", SystemTime::UNIX_EPOCH)],
            ..Default::default()
        }
        .to_toml();
        assert!(text.contains("quarantine = true"), "{text}");
        assert!(text.contains("state = \"parked\""), "{text}");
        assert!(!text.contains("reason"), "{text}");
        let (parsed, warnings) = LegStateFile::parse(&text).expect("parses");
        let row = parsed.leg("leg").expect("row");
        assert!(row.quarantine, "{row:?}");
        assert_eq!(row.parked_until, None, "{row:?}");
        assert!(warnings.is_empty(), "{warnings:?}");

        // No marker, no end, no reason: an operator's untimed park, read
        // exactly as every build before this one read it.
        let plain =
            "[[leg]]\nid = \"leg\"\nstate = \"parked\"\nobserved_at = 2026-12-04T00:00:00Z\n";
        let (parsed, warnings) = LegStateFile::parse(plain).expect("parses");
        let row = parsed.leg("leg").expect("row");
        assert!(!row.quarantine, "{row:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_timed_automatic_row_names_the_family_that_wrote_it() {
        // Both automatic families commit one reasonless timed row, so the timed
        // one names the family. This build knows the key, so it reads its own
        // file with no warning; a row from a file written before the key
        // existed reads false, and the repeat evidence then waits for this
        // build to observe the next park rather than borrowing another
        // family's outcome.
        let now = SystemTime::UNIX_EPOCH;
        let mut row = LegRow::parked(
            "leg",
            ParkReason::ModelMissing,
            Some(now + std::time::Duration::from_secs(60)),
            now,
        );
        row.reason = None;
        row.missing_model_park = true;
        let text = LegStateFile {
            leg: vec![row.clone()],
            ..Default::default()
        }
        .to_toml();
        assert!(text.contains("missing_model_park = true"), "{text}");
        assert!(!text.contains("reason"), "{text}");
        assert!(!text.contains("quarantine"), "{text}");
        let (parsed, warnings) = LegStateFile::parse(&text).expect("parses");
        assert_eq!(parsed.leg("leg"), Some(&row), "{text}");
        assert!(warnings.is_empty(), "{warnings:?}");

        // The same shape without the key: a 5xx park, or a file from before the
        // key. It is still a timed park, and it is not this family's evidence.
        let plain = "[[leg]]\nid = \"leg\"\nstate = \"parked\"\n\
parked_until = 2026-12-04T00:01:00Z\nupstream_model = \"m1\"\n\
observed_at = 2026-12-04T00:00:00Z\n";
        let (parsed, warnings) = LegStateFile::parse(plain).expect("parses");
        let old = parsed.leg("leg").expect("row");
        assert!(!old.missing_model_park, "{old:?}");
        assert!(old.parked_until.is_some(), "{old:?}");
        assert_eq!(old.park_reason(), None, "{old:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn park_until_none_is_a_far_future_instant() {
        let before = SystemTime::now();
        let far = park_until(None);
        // Ten years out, measured from now: an instant relative to the
        // Unix epoch would already be in the past and would be no park.
        assert!(far > before + Duration::from_secs(9 * 365 * 86_400));
        assert!(far < before + Duration::from_secs(11 * 365 * 86_400));
        let timed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(park_until(Some(timed)), timed);
    }

    #[test]
    fn file_round_trips_leg_and_ledger_rows() {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let free_until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_379_200);
        let file = LegStateFile {
            leg: vec![
                LegRow::parked("kilo-beam", ParkReason::Gone, None, observed),
                LegRow::parked("morph-kimi", ParkReason::Quota90, Some(until), observed),
                LegRow::candidate("runcrate-gpt-oss", ParkReason::CorrectionToFree, observed),
            ],
            auth: Vec::new(),
            ledger: vec![LedgerRow {
                id: "100milionseek".into(),
                ledger: FreeQuotaLedger {
                    cap: 100_000_000,
                    unit: LedgerUnit::Tokens,
                    reset: LedgerReset::DailyUtc,
                    free_until: Some(free_until),
                    account_requirement: None,
                    account_eligible: None,
                    daily_checkin_required: false,
                    hourly_cap: None,
                },
                used: 12_000,
                window_start: None,
                checked_in_window: None,
            }],
        };
        let text = file.to_toml();
        assert!(text.contains("state = \"parked\""));
        assert!(text.contains("reason = \"quota_90\""));
        assert!(text.contains("state = \"candidate\""));
        assert!(text.contains("reason = \"correction_to_free\""));
        assert!(text.contains("unit = \"tokens\""));
        assert_eq!(LegStateFile::parse(&text).unwrap().0, file);
        assert_eq!(file.leg("morph-kimi").unwrap().parked_until, Some(until));
        assert_eq!(file.leg("kilo-beam").unwrap().parked_until, None);
        assert!(file.leg("unknown").is_none());
    }

    #[test]
    fn a_leg_id_that_appears_twice_is_refused() {
        let text = r#"
[[leg]]
id = "dep0"
state = "parked"
reason = "gone"
observed_at = 2026-12-04T00:00:00Z

[[leg]]
id = "dep0"
state = "active"
observed_at = 2026-12-04T00:00:00Z
"#;
        let err = LegStateFile::parse(text).expect_err("a repeated leg id is an error");
        assert!(
            err.to_string().contains("repeats the deployment id `dep0`"),
            "{err}"
        );
    }

    #[test]
    fn unknown_keys_are_tolerated_with_one_warning_per_row() {
        // A typo in a key ("parked_untill") no longer refuses the file: a
        // newer writer may add a key this binary does not know, and the
        // file also holds operator rows that cannot be deleted. The known
        // keys keep their value and meaning; the row warns once.
        let typo = r#"
[[leg]]
id = "kilo-beam"
state = "parked"
reason = "gone"
parked_untill = 2026-12-11T00:00:00Z
observed_at = 2026-12-04T00:00:00Z
"#;
        let (file, warnings) = LegStateFile::parse(typo).unwrap();
        assert_eq!(
            warnings,
            [r#"leg state file: [[leg]] row "kilo-beam" has unknown key parked_untill (ignored)"#]
        );
        let row = file.leg("kilo-beam").unwrap();
        // The row is the park it says it is: a timed park is not invented
        // from the typo key.
        assert_eq!(row.state, LegState::Parked);
        assert_eq!(row.reason, Some(ParkReason::Gone));
        assert_eq!(row.parked_until, None);

        let bad_state = r#"
[[leg]]
id = "kilo-beam"
state = "park"
observed_at = 2026-12-04T00:00:00Z
"#;
        assert!(LegStateFile::parse(bad_state).is_err());

        // A ledger row with an extra key parses and keeps its known fields.
        let ledger = r#"
[[ledger]]
id = "x"
cap = 1
unit = "tokens"
reset = "daily_utc"
used = 0
capx = 2
"#;
        let (file, warnings) = LegStateFile::parse(ledger).unwrap();
        assert_eq!(
            warnings,
            [r#"leg state file: [[ledger]] row "x" has unknown key capx (ignored)"#]
        );
        assert_eq!(file.ledger.len(), 1);
        assert_eq!(file.ledger[0].id, "x");
        assert_eq!(file.ledger[0].ledger.cap, 1);
        assert_eq!(file.ledger[0].used, 0);

        // A top-level unknown key parses and warns once, naming the file.
        let top_level = r#"
future_table = "something"
[[leg]]
id = "kilo-beam"
state = "active"
observed_at = 2026-12-04T00:00:00Z
"#;
        let (file, warnings) = LegStateFile::parse(top_level).unwrap();
        assert_eq!(
            warnings,
            ["leg state file: unknown top-level key future_table (ignored)"]
        );
        assert_eq!(file.leg("kilo-beam").unwrap().state, LegState::Active);

        // Two unknown keys on one row give one warning naming both.
        let two = r#"
[[leg]]
id = "kilo-beam"
state = "active"
future_key = "kilo-beam-v2"
extra = 1
observed_at = 2026-12-04T00:00:00Z
"#;
        let (_, warnings) = LegStateFile::parse(two).unwrap();
        assert_eq!(
            warnings,
            [
                r#"leg state file: [[leg]] row "kilo-beam" has unknown keys extra, future_key (ignored)"#
            ]
        );

        // No unknown key: no warning.
        let clean = parked_file();
        let (_, warnings) = LegStateFile::parse(&clean.to_toml()).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn the_known_key_lists_match_the_row_fields() {
        // Enforced, not documented: a field added to a row without its key
        // here would make a real key warn as unknown. Each row is written
        // with every optional field set and read back with no warning.
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let mut leg = LegRow::parked("kilo-beam", ParkReason::Quota90, Some(observed), observed);
        leg.free_until = Some(observed);
        leg.free_until_source = Some("expiration_date".into());
        let ledger = LedgerRow {
            id: "kilo-beam".into(),
            ledger: FreeQuotaLedger {
                cap: 1,
                unit: LedgerUnit::Tokens,
                reset: LedgerReset::DailyUtc,
                free_until: Some(observed),
                account_requirement: None,
                account_eligible: None,
                daily_checkin_required: false,
                hourly_cap: None,
            },
            used: 0,
            window_start: Some(1),
            checked_in_window: None,
        };
        let file = LegStateFile {
            leg: vec![leg],
            auth: Vec::new(),
            ledger: vec![ledger],
        };
        let (_, warnings) = LegStateFile::parse(&file.to_toml()).unwrap();
        assert!(
            warnings.is_empty(),
            "a known key reported unknown: {warnings:?}"
        );
    }

    #[test]
    fn a_free_quota_ledger_with_an_extra_key_parses() {
        let text = r#"
cap = 5
unit = "requests"
reset = "daily_utc"
spent_at = 2026-12-04T00:00:00Z
"#;
        let ledger: FreeQuotaLedger = toml::from_str(text).unwrap();
        assert_eq!(ledger.cap, 5);
        assert_eq!(ledger.unit, LedgerUnit::Requests);
        assert_eq!(ledger.free_until, None);
    }

    #[test]
    fn a_syntax_error_or_a_bad_value_for_a_known_key_is_still_refused() {
        // Malformed TOML: refused exactly as before.
        let syntax = "[[leg]\nid = \"kilo-beam\"\n";
        assert!(LegStateFile::parse(syntax).is_err());

        // A wrong value for a known key: refused. Only unknown keys changed.
        let bad_value = r#"
[[leg]]
id = "kilo-beam"
state = "parked"
parked_until = "not-a-date"
observed_at = 2026-12-04T00:00:00Z
"#;
        let err = LegStateFile::parse(bad_value).unwrap_err();
        assert!(format!("{err}").contains("parked_until"), "{err}");

        let bad_state = r#"
[[leg]]
id = "kilo-beam"
state = "park"
observed_at = 2026-12-04T00:00:00Z
"#;
        let err = LegStateFile::parse(bad_state).unwrap_err();
        assert!(format!("{err}").contains("state"), "{err}");
    }

    fn parked_file() -> LegStateFile {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        LegStateFile {
            leg: vec![LegRow::parked(
                "kilo-beam",
                ParkReason::Gone,
                None,
                observed,
            )],
            auth: Vec::new(),
            ledger: Vec::new(),
        }
    }

    /// WO-SUPPLY-REPAIR (1): a credential whose key answered a fatal auth
    /// error is parked in the state file with reason `auth`, so a redeploy
    /// does not reopen it. The row says why and when it was seen, which a
    /// config `disabled = true` never could. The reason is written in
    /// `park_cause`, not `reason`: main's build refuses the file for
    /// `reason = "auth"` (see [`LegStateFile::to_toml`] and the rollback
    /// test below).
    #[test]
    fn an_auth_park_is_recorded_with_its_reason_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let until = seen + Duration::from_secs(6 * 3_600);
        let mut row = LegRow::parked("openrouter-gemma-26b", ParkReason::Auth, Some(until), seen);
        row.upstream_model = Some("google/gemma-4-26b-a4b-it:free".into());
        LegStateFile::extend_park(&path, row).unwrap();
        // A redeploy is a new process reading the same file.
        let (loaded, warnings) = LegStateFile::load_with_warnings(&path).unwrap();
        // This build reads the file back: it knows `park_cause`, so for
        // it the file has no unknown key and no warning.
        assert!(warnings.is_empty(), "{warnings:?}");
        let row = loaded.leg("openrouter-gemma-26b").unwrap();
        assert_eq!(row.state, LegState::Parked);
        assert_eq!(row.park_reason(), Some(ParkReason::Auth));
        assert_eq!(
            row.reason, None,
            "main's build must be able to read this file"
        );
        assert_eq!(row.parked_until, Some(until));
        assert_eq!(row.observed_at, seen);
        // The reason names its recovery signal: one auth success.
        assert_eq!(
            row.park_reason().unwrap().recovery_signal(),
            RecoverySignal::AuthSucceeded
        );
    }

    fn auth_row(
        id: &str,
        credential: &str,
        until: Option<SystemTime>,
        observed_at: SystemTime,
    ) -> AuthRow {
        let mut row = AuthRow::parked(id, until, observed_at);
        row.credential = Some(credential.to_owned());
        row
    }

    /// Each refusal in a window that had already ended is a renewal: a
    /// credential refused in three consecutive windows stops ending its
    /// park by time and waits for its removal.
    #[test]
    fn a_credential_refused_in_lapsed_windows_stops_parking_by_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let window = Duration::from_secs(6 * 3_600);
        // The first refusal parks the leg for one re-check window.
        let end = seen + window;
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "dead-key", Some(end), seen)],
        )
        .unwrap();
        // Two more refusals, each at least one full window after the
        // previous end: the key was tried again after its park and refused
        // again both times.
        let refusals = [
            end + Duration::from_secs(1),
            end + window + Duration::from_secs(2),
        ];
        for (renewal, observed) in refusals.into_iter().enumerate() {
            LegStateFile::extend_auth_park_all(
                &path,
                vec![auth_row(
                    "dep",
                    "dead-key",
                    Some(observed + window),
                    observed,
                )],
            )
            .unwrap();
            let file = LegStateFile::load(&path).unwrap();
            let row = file.auth("dep").unwrap();
            let expected = renewal as u32 + 1;
            assert_eq!(row.rechecks, expected);
            assert_eq!(
                row.parked_until.is_some(),
                expected < AUTH_PARK_RECHECK_LIMIT,
                "renewal {expected}: {row:?}"
            );
        }
        let file = LegStateFile::load(&path).unwrap();
        let row = file.auth("dep").unwrap();
        assert_eq!(row.rechecks, AUTH_PARK_RECHECK_LIMIT);
        assert_eq!(
            row.parked_until, None,
            "a key refused in three windows waits for its recovery signal"
        );
    }

    /// A refusal inside the open window repeats the park; it is not a
    /// renewal, so it must not bring the untimed park one refusal closer.
    #[test]
    fn a_refusal_inside_the_open_auth_window_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let window = Duration::from_secs(6 * 3_600);
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "dead-key", Some(seen + window), seen)],
        )
        .unwrap();
        // While the window is open, the credential is refused again, and
        // the park extends from that refusal.
        let repeat = seen + Duration::from_secs(600);
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "dead-key", Some(repeat + window), repeat)],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(
            file.auth("dep").unwrap().rechecks,
            0,
            "a refusal inside the open window is the same window"
        );
        // One refusal after the window ended: still timed.
        let lapsed = repeat + window + Duration::from_secs(1);
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "dead-key", Some(lapsed + window), lapsed)],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.auth("dep").unwrap().rechecks, 1);
        assert!(
            file.auth("dep").unwrap().parked_until.is_some(),
            "one lapsed-window refusal is below the limit, so the park still ends by time: {:?}",
            file.auth("dep").unwrap()
        );
        // The second refusal after a lapsed window is the limit.
        let lapsed_again = lapsed + window + Duration::from_secs(1);
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row(
                "dep",
                "dead-key",
                Some(lapsed_again + window),
                lapsed_again,
            )],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.auth("dep").unwrap().rechecks, AUTH_PARK_RECHECK_LIMIT);
        assert_eq!(
            file.auth("dep").unwrap().parked_until,
            None,
            "two lapsed-window refusals reach the limit"
        );
    }

    /// The recovery signal of an untimed auth park is the row's removal,
    /// and a credential's clear removes no other credential's rows.
    #[test]
    fn only_the_removal_of_an_untimed_auth_row_recovers_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let window = Duration::from_secs(6 * 3_600);
        let mut dead = auth_row("dep", "dead-key", None, seen);
        dead.rechecks = AUTH_PARK_RECHECK_LIMIT;
        let live = auth_row("dep2", "live-key", None, seen);
        LegStateFile::extend_auth_park_all(&path, vec![dead.clone(), live.clone()]).unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.auth("dep"), Some(&dead));
        // A later refusal is the same state: no end comes back.
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row(
                "dep",
                "dead-key",
                Some(seen + window),
                seen + Duration::from_secs(3_600),
            )],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.auth("dep").unwrap().parked_until, None);
        assert_eq!(file.auth("dep").unwrap().rechecks, AUTH_PARK_RECHECK_LIMIT);
        // An admin re-enable of the dead key drops its rows only.
        assert_eq!(
            LegStateFile::drop_auth_rows_of(&path, "dead-key").unwrap(),
            1
        );
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.auth("dep"), None);
        assert_eq!(file.auth("dep2"), Some(&live));
    }

    /// A row written before the field existed loads with no renewals, and
    /// a row with none writes no key: the file an older build reads stays
    /// the file that build wrote.
    #[test]
    fn an_auth_row_without_rechecks_loads_as_zero_and_the_count_round_trips() {
        let old = r#"
[[auth]]
id = "dep"
credential = "dead-key"
observed_at = 2026-12-04T00:00:00Z
"#;
        let (parsed, warnings) = LegStateFile::parse(old).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let row = parsed.auth("dep").unwrap();
        assert_eq!(row.rechecks, 0);
        assert_eq!(row.parked_until, None, "no end means until recovery");
        assert!(!parsed.to_toml().contains("rechecks"));
        let mut counted = row.clone();
        counted.rechecks = AUTH_PARK_RECHECK_LIMIT + 1;
        let file = LegStateFile {
            leg: Vec::new(),
            auth: vec![counted.clone()],
            ledger: Vec::new(),
        };
        let text = file.to_toml();
        assert!(text.contains("rechecks = 3"), "{text}");
        let (parsed, warnings) = LegStateFile::parse(&text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(parsed.auth("dep"), Some(&counted));
    }

    /// A deployment can be given another credential without any code
    /// change. A row the previous credential left untimed is that key's
    /// history: the new key's first refusal must not become a park until
    /// the row's removal.
    #[test]
    fn a_credential_change_does_not_inherit_an_untimed_park() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let window = Duration::from_secs(6 * 3_600);
        let mut dead = auth_row("dep", "old-key", None, seen);
        dead.rechecks = AUTH_PARK_RECHECK_LIMIT;
        LegStateFile::extend_auth_park_all(&path, vec![dead]).unwrap();
        // The operator replaces the key on the same deployment; the new
        // key is refused once, inside its first window.
        let observed = seen + window;
        let end = observed + window;
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "new-key", Some(end), observed)],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.auth("dep").unwrap();
        assert_eq!(row.credential.as_deref(), Some("new-key"));
        assert_eq!(
            row.rechecks, 0,
            "a new key starts with its first window: {row:?}"
        );
        assert_eq!(
            row.parked_until,
            Some(end),
            "a new key keeps its own end: {row:?}"
        );
    }

    /// A lapsed row of the previous key counts that key's renewals, not the
    /// new key's first refusal: replacing a dead key must not hand the new
    /// key a park until the row's removal.
    #[test]
    fn a_credential_change_does_not_inherit_the_previous_renewal_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let window = Duration::from_secs(6 * 3_600);
        // The previous key had one renewal and its window lapsed.
        let mut lapsed = auth_row(
            "dep",
            "old-key",
            Some(seen - Duration::from_secs(3_600)),
            seen - window,
        );
        lapsed.rechecks = 1;
        LegStateFile::extend_auth_park_all(&path, vec![lapsed]).unwrap();
        let observed = seen;
        let end = observed + window;
        LegStateFile::extend_auth_park_all(
            &path,
            vec![auth_row("dep", "new-key", Some(end), observed)],
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.auth("dep").unwrap();
        assert_eq!(
            row.rechecks, 0,
            "the new key has no renewals of its own: {row:?}"
        );
        assert_eq!(
            row.parked_until,
            Some(end),
            "the new key keeps its own timed end: {row:?}"
        );
    }

    #[test]
    fn an_empty_or_missing_file_is_no_park() {
        assert_eq!(LegStateFile::parse("").unwrap().0, LegStateFile::default());
    }

    #[test]
    fn upstream_model_round_trips_and_an_old_row_without_it_still_parses() {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // A row the gateway writes for a spent balance: the deployment id
        // stays the key and the upstream model id rides along.
        let mut row = LegRow::parked(
            "cantrust-tencent-hy3",
            ParkReason::Balance402,
            None,
            observed,
        );
        row.upstream_model = Some("tencent/hy3".into());
        let file = LegStateFile {
            leg: vec![row],
            auth: Vec::new(),
            ledger: Vec::new(),
        };
        let text = file.to_toml();
        assert!(text.contains(r#"upstream_model = "tencent/hy3""#), "{text}");
        let (parsed, _warnings) = LegStateFile::parse(&text).unwrap();
        assert_eq!(parsed.leg("cantrust-tencent-hy3"), file.leg.first());
        assert_eq!(
            parsed.leg("cantrust-tencent-hy3").unwrap().upstream_model,
            Some("tencent/hy3".into())
        );

        // A row written before the field existed: no key, still loads, and
        // the field is absent rather than an error.
        let old = r#"
[[leg]]
id = "cantrust-tencent-hy3"
state = "parked"
reason = "balance_402"
observed_at = 2026-12-04T00:00:00Z
"#;
        let (parsed, _warnings) = LegStateFile::parse(old).unwrap();
        assert_eq!(
            parsed.leg("cantrust-tencent-hy3").unwrap().state,
            LegState::Parked
        );
        assert_eq!(
            parsed.leg("cantrust-tencent-hy3").unwrap().upstream_model,
            None
        );

        // A row with no upstream model does not write the key at all.
        let plain = LegStateFile {
            leg: vec![LegRow::parked(
                "kilo-beam",
                ParkReason::Gone,
                None,
                observed,
            )],
            auth: Vec::new(),
            ledger: Vec::new(),
        };
        assert!(!plain.to_toml().contains("upstream_model"));
    }

    #[test]
    fn two_parks_recorded_at_once_for_different_legs_are_both_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // Two requests, each answered a spent-balance 402 on its own leg,
        // record their park at the same time. Without the lock one read
        // would not see the other's row and the last write would drop it.
        let rows = [
            ("dep-a", "upstream-a"),
            ("dep-b", "upstream-b"),
            ("dep-c", "upstream-c"),
            ("dep-d", "upstream-d"),
        ];
        let handles = rows
            .iter()
            .map(|(id, upstream)| {
                let path = path.clone();
                let id = (*id).to_owned();
                let upstream = (*upstream).to_owned();
                std::thread::spawn(move || {
                    let mut row = LegRow::parked(id, ParkReason::Balance402, Some(t0), t0);
                    row.upstream_model = Some(upstream);
                    LegStateFile::extend_park(&path, row).unwrap();
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap();
        }
        let file = LegStateFile::load(&path).unwrap();
        let mut ids = file
            .leg
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["dep-a", "dep-b", "dep-c", "dep-d"]);
        for (id, upstream) in rows {
            assert_eq!(
                file.leg(id).unwrap().upstream_model.as_deref(),
                Some(upstream)
            );
        }
        // The lock file is next to the state file, not inside it.
        assert!(dir.path().join("llmux-leg-state.toml.lock").exists());
    }

    #[test]
    fn a_spent_balance_park_keeps_when_the_leg_stops_being_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let free_until = t0 + Duration::from_secs(86_400);
        // The leg was active, with a known end to its free window.
        let mut active = LegRow::parked("dep", ParkReason::Balance402, None, t0);
        active.state = LegState::Active;
        active.reason = None;
        active.free_until = Some(free_until);
        active.free_until_source = Some("expiration_date".into());
        let file = LegStateFile {
            leg: vec![active],
            auth: Vec::new(),
            ledger: Vec::new(),
        };
        std::fs::write(&path, file.to_toml()).unwrap();
        // A spent-balance 402 parks it: the park changes, the free window
        // is a fact about the leg and stays.
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Balance402, Some(t0), t0),
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(row.state, LegState::Parked);
        assert_eq!(row.reason, Some(ParkReason::Balance402));
        assert_eq!(row.free_until, Some(free_until));
        assert_eq!(row.free_until_source.as_deref(), Some("expiration_date"));
    }

    #[test]
    fn a_second_balance_park_after_the_first_expired_keeps_the_free_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let first_end = t0 + Duration::from_secs(3_600);
        let free_until = t0 + Duration::from_secs(86_400);
        // The leg was active with a known end to its free window.
        let mut active = LegRow::parked("dep", ParkReason::Balance402, None, t0);
        active.state = LegState::Active;
        active.reason = None;
        active.free_until = Some(free_until);
        active.free_until_source = Some("expiration_date".into());
        LegStateFile::extend_park(&path, active).unwrap();
        // The first spent-balance 402 parks it; the free window stays.
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Balance402, Some(first_end), t0),
        )
        .unwrap();
        // The park expires and the leg takes requests again; the gateway
        // parks it a second time, later. The row is already a balance_402
        // park, so this is the same-state, same-reason path.
        let second_end = first_end + Duration::from_secs(7_200);
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Balance402, Some(second_end), first_end),
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(row.parked_until, Some(second_end));
        assert_eq!(
            row.free_until,
            Some(free_until),
            "the free window is a fact about the leg"
        );
        assert_eq!(row.free_until_source.as_deref(), Some("expiration_date"));
    }

    #[test]
    fn a_shorter_park_keeps_the_drift_cause() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let mut existing = LegRow::parked("drift-dep", ParkReason::CanonicalDrift, None, t0);
        existing.reason = None;
        existing.drift_cause = Some(ParkReason::CanonicalDrift);
        let mut file = LegStateFile {
            leg: vec![existing],
            auth: Vec::new(),
            ledger: Vec::new(),
        };
        let mut shorter = LegRow::parked(
            "drift-dep",
            ParkReason::Server5xx,
            Some(t0 + Duration::from_secs(3_600)),
            t0,
        );
        shorter.reason = None;
        LegStateFile::merge_park(&mut file, shorter);
        let row = file.leg("drift-dep").unwrap();
        assert_eq!(row.park_reason(), Some(ParkReason::CanonicalDrift));
        assert_eq!(row.drift_cause, Some(ParkReason::CanonicalDrift));
        assert_eq!(row.parked_until, None);
    }

    #[test]
    fn extend_park_keeps_the_drift_cause_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        LegStateFile::extend_park(
            &path,
            LegRow::parked("drift-dep", ParkReason::CanonicalDrift, None, t0),
        )
        .unwrap();
        let mut shorter = LegRow::parked(
            "drift-dep",
            ParkReason::Server5xx,
            Some(t0 + Duration::from_secs(3_600)),
            t0,
        );
        shorter.reason = None;
        LegStateFile::extend_park(&path, shorter).unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("drift-dep").unwrap();
        assert_eq!(row.park_reason(), Some(ParkReason::CanonicalDrift));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("drift_cause = \"canonical_drift\""), "{text}");
        assert!(!text.contains("reason = \"server_5xx\""), "{text}");
    }

    #[test]
    fn an_untimed_park_is_not_shortened_by_a_timed_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // A manual park with no end: until the recovery signal, however
        // long that takes.
        let untimed = LegRow::parked("dep", ParkReason::Manual, None, t0);
        LegStateFile::extend_park(&path, untimed).unwrap();
        // A shorter, timed balance park arrives.
        let timed = t0 + Duration::from_secs(3_600);
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Balance402, Some(timed), t0),
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(
            row.parked_until, None,
            "an untimed park is the longest park: it must not become a timed one"
        );
    }

    #[test]
    fn a_shorter_balance_park_does_not_replace_a_longer_manual_park() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let manual_end = t0 + Duration::from_secs(86_400);
        let balance_end = t0 + Duration::from_secs(3_600);
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Manual, Some(manual_end), t0),
        )
        .unwrap();
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Balance402, Some(balance_end), t0),
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(row.parked_until, Some(manual_end), "the longer park stays");
        assert_eq!(
            row.reason,
            Some(ParkReason::Manual),
            "the row still says why it is parked until then"
        );
    }

    #[test]
    fn a_shorter_server_5xx_park_does_not_replace_a_longer_manual_park() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let manual_end = t0 + Duration::from_secs(86_400);
        let auto_end = t0 + Duration::from_secs(3_600);
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Manual, Some(manual_end), t0),
        )
        .unwrap();
        LegStateFile::extend_park(
            &path,
            LegRow::parked("dep", ParkReason::Server5xx, Some(auto_end), t0),
        )
        .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(
            row.parked_until,
            Some(manual_end),
            "a late 5xx answer must not shorten a manual park"
        );
        assert_eq!(
            row.reason,
            Some(ParkReason::Manual),
            "the row still says an operator parked it until then"
        );
    }

    /// What a build before the 5xx park had for `reason`: the
    /// `ParkReason` of main `cc51ef8`, copied verbatim. The gateway
    /// refuses to start on a value it cannot parse, so a file the 5xx
    /// park writes must load with this type too.
    #[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    enum ReasonBeforeThe5xxPark {
        Gone,
        PaidNow,
        #[serde(rename = "quota_90")]
        Quota90,
        Expired,
        #[serde(rename = "balance_402")]
        Balance402,
        SubscriptionOnly,
        Allowance,
        Manual,
        CorrectionToFree,
        OutOfSubstitutionRange,
    }

    /// A 5xx park as the gateway writes it (`state`, `parked_until`, no
    /// `reason`) loads in a build whose `ParkReason` has no `server_5xx`:
    /// a rollback after such a park starts and parks the leg until the
    /// same instant. The other rows and the ledger keep their values.
    #[test]
    fn a_5xx_park_row_loads_in_a_build_without_the_server_5xx_reason() {
        // The copy is the real definition of main cc51ef8: every value
        // today's `ParkReason` writes except `server_5xx` parses as the
        // copy, so a variant added without a row here fails, not a
        // rollback.
        for reason in [
            ParkReason::Gone,
            ParkReason::PaidNow,
            ParkReason::Quota90,
            ParkReason::Expired,
            ParkReason::Balance402,
            ParkReason::SubscriptionOnly,
            ParkReason::Allowance,
            ParkReason::Manual,
            ParkReason::CorrectionToFree,
            ParkReason::OutOfSubstitutionRange,
        ] {
            let wire = serde_json::to_string(&reason).unwrap();
            let parsed: ReasonBeforeThe5xxPark = serde_json::from_str(&wire)
                .unwrap_or_else(|err| panic!("{reason:?} is on the wire as {wire}: {err}"));
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                wire,
                "{reason:?} keeps its wire name"
            );
        }
        // The one value the older build lacks: this is the reason a 5xx
        // park row may not name.
        assert!(serde_json::from_str::<ReasonBeforeThe5xxPark>(
            &serde_json::to_string(&ParkReason::Server5xx).unwrap()
        )
        .is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let until = t0 + Duration::from_secs(7_200);
        // The writer's shape: a 5xx park names no reason.
        let mut park = LegRow::parked("kilo-dep", ParkReason::Server5xx, Some(until), t0);
        park.reason = None;
        park.upstream_model = Some("kilo/model".into());
        LegStateFile::extend_park(&path, park).unwrap();
        // An operator park and a ledger row ride along and must survive.
        LegStateFile::extend_park(
            &path,
            LegRow::parked(
                "other-dep",
                ParkReason::Manual,
                Some(t0 + Duration::from_secs(86_400)),
                t0,
            ),
        )
        .unwrap();
        let mut file = LegStateFile::load(&path).unwrap();
        file.ledger.push(LedgerRow {
            id: "kilo-dep".into(),
            ledger: FreeQuotaLedger {
                cap: 1,
                unit: LedgerUnit::Tokens,
                reset: LedgerReset::DailyUtc,
                free_until: None,
                account_requirement: None,
                account_eligible: None,
                daily_checkin_required: false,
                hourly_cap: None,
            },
            used: 10,
            window_start: Some(t0.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()),
            checked_in_window: None,
        });
        std::fs::write(&path, file.to_toml()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();

        // The older build's read of the same file.
        #[derive(Deserialize)]
        struct OlderRow {
            id: String,
            state: LegState,
            #[serde(default)]
            reason: Option<ReasonBeforeThe5xxPark>,
            #[serde(default, with = "rfc3339_opt")]
            parked_until: Option<SystemTime>,
        }
        #[derive(Deserialize)]
        struct OlderFile {
            #[serde(default)]
            leg: Vec<OlderRow>,
            #[serde(default)]
            ledger: Vec<toml::Value>,
        }
        let older: OlderFile =
            toml::from_str(&text).expect("a build without `server_5xx` must start on this file");
        let park = older.leg.iter().find(|row| row.id == "kilo-dep").unwrap();
        assert_eq!(park.state, LegState::Parked);
        assert_eq!(park.reason, None);
        assert_eq!(
            park.parked_until,
            Some(until),
            "the same park, until the same instant"
        );
        let manual = older.leg.iter().find(|row| row.id == "other-dep").unwrap();
        assert_eq!(manual.reason, Some(ReasonBeforeThe5xxPark::Manual));
        assert_eq!(older.ledger.len(), 1, "the ledger row survives a rollback");

        // This build reads the same park.
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("kilo-dep").unwrap();
        assert_eq!(
            (row.state, row.parked_until),
            (LegState::Parked, Some(until))
        );
        assert_eq!(row.upstream_model.as_deref(), Some("kilo/model"));
    }

    /// A canonical-drift park as this build writes it (`state`, no end, the
    /// cause in a key the base build does not know) loads in the base build
    /// `0e80104` (main `352c14b0`'s byte-identical copy): the typed read
    /// ignores the unknown key, the row parks by `state` alone, and the
    /// unknown-key pass names the key in one warning. The copy's `park_cause`
    /// is the same closed `ParkReason` enum the base reads, so the same
    /// `canonical_drift` value there refuses the whole file.
    #[test]
    fn a_canonical_drift_row_loads_in_the_base_build() {
        // The base copy: `ParkReason` without `CanonicalDrift`, and the row
        // fields the base reads, `park_cause` as the same closed enum.
        #[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
        #[serde(rename_all = "snake_case")]
        enum ReasonInTheBaseBuild {
            Gone,
            PaidNow,
            #[serde(rename = "quota_90")]
            Quota90,
            #[serde(rename = "hourly_cap")]
            HourlyCap,
            Expired,
            #[serde(rename = "balance_402")]
            Balance402,
            #[serde(rename = "free_tier_refused")]
            FreeTierRefused,
            SubscriptionOnly,
            #[serde(rename = "server_5xx")]
            Server5xx,
            Auth,
            CheckinRequired,
            Allowance,
            Manual,
            CorrectionToFree,
            OutOfSubstitutionRange,
        }
        #[allow(dead_code)]
        #[derive(Deserialize)]
        struct RowInTheBaseBuild {
            id: String,
            state: LegState,
            #[serde(default)]
            reason: Option<ReasonInTheBaseBuild>,
            #[serde(default)]
            park_cause: Option<ReasonInTheBaseBuild>,
            #[serde(default, with = "rfc3339_opt")]
            parked_until: Option<SystemTime>,
            #[serde(default, with = "rfc3339_opt")]
            free_until: Option<SystemTime>,
            #[serde(default)]
            free_until_source: Option<String>,
            #[serde(default)]
            upstream_model: Option<String>,
            #[serde(default)]
            credential: Option<String>,
            #[serde(with = "rfc3339")]
            observed_at: SystemTime,
        }
        #[derive(Deserialize)]
        struct FileInTheBaseBuild {
            #[serde(default)]
            leg: Vec<RowInTheBaseBuild>,
        }
        // The base's unknown-key pass (leg_state.rs `:1131-1166`): the row
        // keys it reads, one warning per row, keys in a stable order.
        const BASE_LEG_ROW_KEYS: &[&str] = &[
            "id",
            "state",
            "reason",
            "park_cause",
            "parked_until",
            "free_until",
            "free_until_source",
            "upstream_model",
            "credential",
            "observed_at",
        ];
        fn base_warnings(text: &str) -> Vec<String> {
            let toml::Value::Table(table) = toml::from_str(text).unwrap() else {
                return Vec::new();
            };
            let Some(rows) = table.get("leg").and_then(toml::Value::as_array) else {
                return Vec::new();
            };
            let mut warnings = Vec::new();
            for row in rows.iter().filter_map(toml::Value::as_table) {
                let keys: Vec<String> = row
                    .keys()
                    .filter(|key| !BASE_LEG_ROW_KEYS.contains(&key.as_str()))
                    .cloned()
                    .collect();
                if keys.is_empty() {
                    continue;
                }
                let id = row.get("id").and_then(toml::Value::as_str).unwrap_or("?");
                let (plural, keys) = match keys.as_slice() {
                    [one] => ("key", one.clone()),
                    _ => ("keys", keys.join(", ")),
                };
                warnings.push(format!(
                    "leg state file: [[leg]] row \"{id}\" has unknown {plural} {keys} (ignored)"
                ));
            }
            warnings
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let mut row = LegRow::parked("drift-dep", ParkReason::CanonicalDrift, None, t0);
        row.upstream_model = Some("xplabs/model".into());
        LegStateFile::extend_park(&path, row).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("\nreason = \"canonical_drift\""),
            "the reason never rides in `reason`: {text}"
        );
        assert!(
            !text.contains("park_cause = \"canonical_drift\""),
            "the base reads `park_cause` as the same closed enum: {text}"
        );

        // The base build's typed read of the same file.
        let base: FileInTheBaseBuild =
            toml::from_str(&text).expect("the base build must start on this file");
        let park = base.leg.iter().find(|row| row.id == "drift-dep").unwrap();
        assert_eq!(park.state, LegState::Parked);
        assert_eq!(park.reason, None);
        assert_eq!(park.park_cause, None);
        assert_eq!(
            park.parked_until, None,
            "no end: parked until an operator reviews it"
        );
        assert_eq!(park.upstream_model.as_deref(), Some("xplabs/model"));
        assert_eq!(
            base_warnings(&text),
            [r#"leg state file: [[leg]] row "drift-dep" has unknown key drift_cause (ignored)"#],
            "the base ignores the unknown key and only warns"
        );

        // Negative control: the same cause in `park_cause`, the key the base
        // knows as the same closed enum, refuses the whole file.
        let wrong_key = text.replace("drift_cause", "park_cause");
        let err = match toml::from_str::<FileInTheBaseBuild>(&wrong_key) {
            Err(err) => err,
            Ok(_) => panic!("the base must refuse canonical_drift in park_cause"),
        };
        assert!(
            err.to_string()
                .contains("unknown variant `canonical_drift`"),
            "{err}"
        );

        // This build reads the cause back.
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("drift-dep").unwrap();
        assert_eq!(row.park_reason(), Some(ParkReason::CanonicalDrift));
    }

    /// An auth park as this build writes it (`state`, `parked_until`, no
    /// `reason`, the cause in `park_cause`) loads in main's build, whose
    /// `ParkReason` has `server_5xx` and none of `hourly_cap`, `auth` or
    /// `checkin_required`: a rollback after such a park starts and parks
    /// the leg until the same instant. Same form as the 5xx park's test
    /// above. The reverse direction rides along: a 5xx park row main wrote
    /// loads in this build.
    #[test]
    fn an_auth_park_row_loads_in_a_build_without_the_auth_reason() {
        // The copy is the `ParkReason` of main d056690, whose reader a
        // rollback runs: every value it has parses as the copy.
        #[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
        #[serde(rename_all = "snake_case")]
        enum ReasonBeforeTheNewParks {
            Gone,
            PaidNow,
            #[serde(rename = "quota_90")]
            Quota90,
            Expired,
            #[serde(rename = "balance_402")]
            Balance402,
            SubscriptionOnly,
            #[serde(rename = "server_5xx")]
            Server5xx,
            Allowance,
            Manual,
            CorrectionToFree,
            OutOfSubstitutionRange,
        }
        for wire in [
            "gone",
            "paid_now",
            "quota_90",
            "expired",
            "balance_402",
            "subscription_only",
            "server_5xx",
            "allowance",
            "manual",
            "correction_to_free",
            "out_of_substitution_range",
        ] {
            let parsed: ReasonBeforeTheNewParks = serde_json::from_str(&format!("\"{wire}\""))
                .unwrap_or_else(|err| panic!("main d056690 names {wire}: {err}"));
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                format!("\"{wire}\"")
            );
        }
        // The values the older build lacks: these a park row may not name
        // in `reason`.
        for absent in [
            "hourly_cap",
            "auth",
            "checkin_required",
            "free_tier_refused",
        ] {
            assert!(
                serde_json::from_str::<ReasonBeforeTheNewParks>(&format!("\"{absent}\"")).is_err()
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let until = t0 + Duration::from_secs(7_200);
        // The gateway writer's shape for an auth park (`BalanceSpentWriter`):
        // the cause is not in `reason`.
        let mut auth = LegRow::parked("auth-dep", ParkReason::Auth, Some(until), t0);
        auth.upstream_model = Some("kilo/model".into());
        // As the gateway writes it: `to_toml` is what moves the cause.
        LegStateFile::extend_park(&path, auth).unwrap();
        // An operator park and a 5xx park main wrote ride along and keep
        // their meaning.
        LegStateFile::extend_park(
            &path,
            LegRow::parked(
                "other-dep",
                ParkReason::Manual,
                Some(t0 + Duration::from_secs(86_400)),
                t0,
            ),
        )
        .unwrap();
        let mut five_xx = LegRow::parked("five-dep", ParkReason::Server5xx, Some(until), t0);
        five_xx.reason = None;
        LegStateFile::extend_park(&path, five_xx).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\nreason = \"auth\""), "{text}");

        // The older build's read of the same file.
        #[derive(Deserialize)]
        struct OlderRow {
            id: String,
            state: LegState,
            #[serde(default)]
            reason: Option<ReasonBeforeTheNewParks>,
            #[serde(default, with = "rfc3339_opt")]
            parked_until: Option<SystemTime>,
        }
        #[derive(Deserialize)]
        struct OlderFile {
            #[serde(default)]
            leg: Vec<OlderRow>,
        }
        let older: OlderFile =
            toml::from_str(&text).expect("a build without the auth park must start on this file");
        let auth = older.leg.iter().find(|row| row.id == "auth-dep").unwrap();
        assert_eq!(auth.state, LegState::Parked);
        assert_eq!(auth.reason, None, "no value the older build refuses");
        assert_eq!(
            auth.parked_until,
            Some(until),
            "the same park, until the same instant"
        );
        let manual = older.leg.iter().find(|row| row.id == "other-dep").unwrap();
        assert_eq!(manual.reason, Some(ReasonBeforeTheNewParks::Manual));

        // The reverse direction and this build's read: a row main wrote
        // loads, and the auth park keeps its cause.
        let file = LegStateFile::load(&path).unwrap();
        let five = file.leg("five-dep").unwrap();
        assert_eq!(
            (five.state, five.parked_until),
            (LegState::Parked, Some(until))
        );
        let row = file.leg("auth-dep").unwrap();
        assert_eq!(row.park_reason(), Some(ParkReason::Auth), "{row:?}");
        assert_eq!(row.parked_until, Some(until));
    }

    #[test]
    fn extending_a_park_never_shortens_it_and_keeps_the_other_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let later = t0 + Duration::from_secs(3_600);
        let sooner = t0 + Duration::from_secs(60);
        std::fs::write(
            &path,
            "[[leg]]\nid = \"other\"\nstate = \"parked\"\nreason = \"gone\"\nobserved_at = 2026-12-04T00:00:00Z\n\n[[ledger]]\nid = \"other\"\ncap = 1\nunit = \"requests\"\nreset = \"none\"\nused = 0\n",
        )
        .unwrap();
        // No row yet: the park is written with its end and upstream model.
        let mut row = LegRow::parked("dep", ParkReason::Balance402, Some(later), t0);
        row.upstream_model = Some("upstream".into());
        LegStateFile::extend_park(&path, row.clone()).unwrap();
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.leg("dep").unwrap().parked_until, Some(later));
        assert_eq!(file.leg.len(), 2, "the other row is kept");
        assert_eq!(file.ledger.len(), 1, "the ledger row is kept");

        // A sooner answer for the same leg does not shorten the park, and
        // the file is not rewritten for it.
        let before = std::fs::read(&path).unwrap();
        let mut sooner_row = LegRow::parked("dep", ParkReason::Balance402, Some(sooner), t0);
        sooner_row.upstream_model = Some("upstream".into());
        LegStateFile::extend_park(&path, sooner_row).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "unchanged: not rewritten"
        );
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.leg("dep").unwrap().parked_until, Some(later));

        // A later answer moves the end later.
        let much_later = later + Duration::from_secs(86_400);
        let mut later_row = LegRow::parked("dep", ParkReason::Balance402, Some(much_later), t0);
        later_row.upstream_model = Some("upstream".into());
        LegStateFile::extend_park(&path, later_row).unwrap();
        assert_eq!(
            LegStateFile::load(&path)
                .unwrap()
                .leg("dep")
                .unwrap()
                .parked_until,
            Some(much_later)
        );

        // A file that does not parse is reported, never overwritten.
        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "[[leg]]\nid = 1\n").unwrap();
        let mut row = LegRow::parked("dep", ParkReason::Balance402, Some(later), t0);
        row.upstream_model = Some("upstream".into());
        assert!(LegStateFile::extend_park(&broken, row).is_err());
        assert_eq!(
            std::fs::read_to_string(&broken).unwrap(),
            "[[leg]]\nid = 1\n"
        );
    }

    #[test]
    fn an_automatic_park_of_another_model_does_not_extend_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let six_hours = t0 + Duration::from_secs(6 * 3_600);
        let two_hours = t0 + Duration::from_secs(2 * 3_600);
        // The retired model's six-hour automatic park is on disk when the leg
        // is switched to another model and earns a shorter automatic park.
        let mut retired = LegRow::parked("dep", ParkReason::ModelMissing, Some(six_hours), t0);
        retired.reason = None;
        retired.upstream_model = Some("retired-model".into());
        LegStateFile::extend_park(&path, retired).unwrap();
        let mut corrected = LegRow::parked(
            "dep",
            ParkReason::Server5xx,
            Some(two_hours),
            t0 + Duration::from_secs(120),
        );
        corrected.reason = None;
        corrected.upstream_model = Some("corrected-model".into());
        LegStateFile::extend_park(&path, corrected).unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(
            row.parked_until,
            Some(two_hours),
            "a retired model's longer park is not the corrected model's park"
        );
        assert_eq!(row.upstream_model.as_deref(), Some("corrected-model"));
    }

    #[test]
    fn an_untimed_park_of_the_leg_survives_an_automatic_park_for_a_new_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let six_hours = t0 + Duration::from_secs(6 * 3_600);
        // The operator parks the leg indefinitely: the retired model's
        // reasonless row loses its end, which parks until the recovery
        // signal instead of until a deadline.
        let mut retired = LegRow::parked("dep", ParkReason::ModelMissing, None, t0);
        retired.reason = None;
        retired.upstream_model = Some("retired-model".into());
        LegStateFile::extend_park(&path, retired).unwrap();
        // Before the next poll, the new model earns a timed automatic park.
        let mut corrected = LegRow::parked(
            "dep",
            ParkReason::Server5xx,
            Some(six_hours),
            t0 + Duration::from_secs(120),
        );
        corrected.reason = None;
        corrected.upstream_model = Some("corrected-model".into());
        LegStateFile::extend_park(&path, corrected).unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("dep").unwrap();
        assert_eq!(
            row.parked_until, None,
            "an untimed park is the operator's decision about the leg, not a retired target's timed park"
        );
    }

    #[test]
    fn free_until_source_and_weekly_reset_round_trip() {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let mut row = LegRow::parked("runcrate", ParkReason::Allowance, None, observed);
        row.free_until_source = Some("free_allowance.paused".into());
        let file = LegStateFile {
            leg: vec![row],
            auth: Vec::new(),
            ledger: vec![LedgerRow {
                id: "runcrate".into(),
                ledger: FreeQuotaLedger {
                    cap: 6,
                    unit: LedgerUnit::Requests,
                    reset: LedgerReset::WeeklyUtc { weekday: 1 },
                    free_until: None,
                    account_requirement: None,
                    account_eligible: None,
                    daily_checkin_required: false,
                    hourly_cap: None,
                },
                used: 0,
                window_start: None,
                checked_in_window: None,
            }],
        };
        assert_eq!(LegStateFile::parse(&file.to_toml()).unwrap().0, file);
    }

    #[test]
    fn a_new_free_variant_is_adopted_only_inside_the_substitution_range() {
        // Same version, a different speed grade: allowed.
        assert_eq!(
            judge_substitution("kilo/flint-v1.1", "kilo/flint-v1.1-fast"),
            SubstitutionVerdict::Allowed
        );
        assert_eq!(
            judge_substitution("kilo/flint-v1.1", "kilo/flint-v1.1-ultrafast"),
            SubstitutionVerdict::Allowed
        );
        // Different version numbers: a candidate only, never adopted by name.
        assert_eq!(
            judge_substitution("kilo/flint-v1.2", "kilo/flint-v1.3"),
            SubstitutionVerdict::DifferentVersion
        );
        assert_eq!(
            judge_substitution("kilo/flint-v1.2", "kilo/flint-v1.3-fast"),
            SubstitutionVerdict::DifferentVersion
        );
        // A candidate outside the range is recorded as a candidate, not parked.
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let row = LegRow::candidate(
            "kilo-flint-1-3",
            ParkReason::OutOfSubstitutionRange,
            observed,
        );
        assert_eq!(row.state, LegState::Candidate);
        assert_eq!(row.parked_until, None);
    }

    #[test]
    fn a_billed_row_discovery_now_sees_at_price_zero_is_a_free_correction_candidate() {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let row = LegRow::candidate(
            "runcrate-gpt-oss-120b",
            ParkReason::CorrectionToFree,
            observed,
        );
        // A distinct marker, not `paid_now` inverted: G2-d asserts on it.
        assert_eq!(row.state, LegState::Candidate);
        assert_eq!(row.reason, Some(ParkReason::CorrectionToFree));
        assert_ne!(row.reason, Some(ParkReason::PaidNow));
        assert_eq!(row.parked_until, None);
    }

    fn at(y: i32, m: time::Month, d: u8, h: u8, min: u8) -> SystemTime {
        SystemTime::from(
            time::Date::from_calendar_date(y, m, d)
                .unwrap()
                .with_hms(h, min, 0)
                .unwrap()
                .assume_utc(),
        )
    }

    #[test]
    fn every_free_cap_row_has_a_source_and_a_unique_scope() {
        // Table integrity: a row without a source is an invented number, and
        // two rows on one scope make the ledger pick one arbitrarily.
        let mut scopes = std::collections::HashSet::new();
        for cap in FREE_CAPS {
            assert!(!cap.source.is_empty(), "{} has no source", cap.scope);
            assert!(scopes.insert(cap.scope), "duplicate scope {}", cap.scope);
            // A cap of 0 is the explicit "not published" marker; its source
            // must say so, or a zero would silently disable a real cap.
            if cap.cap == 0 {
                assert!(
                    cap.source.contains("no cap enforced"),
                    "{} has cap 0 but its source does not say it is unenforced",
                    cap.scope
                );
            }
        }
        // Every provider of the work order's table has a row.
        for scope in [
            "100milionseek",
            "kenari-new",
            "kenari-topped-up",
            "cantrust",
            "apinex-free",
            "google-free-tier",
        ] {
            assert!(free_cap(scope).is_some(), "missing free cap row {scope}");
        }
    }

    #[test]
    fn a_cap_parks_at_ninety_percent_and_never_on_an_unknown_cap() {
        let cap = free_cap("100milionseek").unwrap();
        // 89,999,999 of 100,000,000 is 89.99%: not yet.
        assert!(!at_park_threshold(cap, 89_999_999));
        // 90,000,000 is exactly 90%: park.
        assert!(at_park_threshold(cap, 90_000_000));
        assert!(at_park_threshold(cap, 100_000_000));
        // A cap of 0 means "not published": nothing is enforced.
        let unknown = free_cap("google-free-tier").unwrap();
        assert_eq!(unknown.cap, 0);
        assert!(!at_park_threshold(unknown, 0));
        assert!(!at_park_threshold(unknown, 1_000_000));
    }

    #[test]
    fn daily_reset_is_the_next_utc_midnight() {
        let now = at(2026, time::Month::December, 4, 10, 30);
        assert_eq!(
            LedgerReset::DailyUtc.next_reset(now),
            Some(at(2026, time::Month::December, 5, 0, 0))
        );
        // Exactly at midnight the window has just reset: the next one is a
        // day later, so a leg recovers at this instant and is not re-parked.
        let midnight = at(2026, time::Month::December, 5, 0, 0);
        assert_eq!(
            LedgerReset::DailyUtc.next_reset(midnight),
            Some(at(2026, time::Month::December, 6, 0, 0))
        );
    }

    #[test]
    fn weekly_and_monthly_resets_land_on_utc_boundaries() {
        // 2026-12-04 is a Friday.
        let friday = at(2026, time::Month::December, 4, 12, 0);
        let monday = LedgerReset::WeeklyUtc { weekday: 1 };
        assert_eq!(
            monday.next_reset(friday),
            Some(at(2026, time::Month::December, 7, 0, 0))
        );
        // On the weekday itself the reset already happened at 00:00.
        let monday_noon = at(2026, time::Month::December, 7, 12, 0);
        assert_eq!(
            monday.next_reset(monday_noon),
            Some(at(2026, time::Month::December, 14, 0, 0))
        );
        // An invalid weekday never resets: fail closed.
        assert_eq!(
            LedgerReset::WeeklyUtc { weekday: 8 }.next_reset(friday),
            None
        );
        assert_eq!(
            LedgerReset::MonthlyUtc.next_reset(friday),
            Some(at(2027, time::Month::January, 1, 0, 0))
        );
    }

    #[test]
    fn at_and_none_resets_do_not_repeat() {
        let now = at(2026, time::Month::December, 4, 12, 0);
        let once = at(2026, time::Month::December, 11, 0, 0);
        assert_eq!(LedgerReset::At(once).next_reset(now), Some(once));
        // After the instant has passed it is not a reset any more.
        assert_eq!(LedgerReset::At(now).next_reset(now), None);
        assert_eq!(LedgerReset::None.next_reset(now), None);
    }

    fn fact(id: &str, credential: Option<&str>) -> LegFact {
        LegFact {
            id: id.to_owned(),
            credential: credential.map(str::to_owned),
            shared_quota: None,
            config_disabled: false,
            parked: false,
        }
    }

    #[test]
    fn the_doctor_table_names_the_legs_a_ledger_meters_and_the_ones_past_the_line() {
        // Credential "key" has two legs; "other" one; one leg on "key" is
        // parked by the state file and one is disabled in config.
        let mut parked = fact("leg-parked", Some("key"));
        parked.parked = true;
        let mut disabled = fact("leg-disabled", Some("key"));
        disabled.config_disabled = true;
        let facts = [
            fact("leg-live", Some("key")),
            parked,
            disabled,
            fact("leg-other", Some("other")),
        ];
        let rows = [LedgerRow {
            id: "key".into(),
            ledger: FreeQuotaLedger {
                cap: 1_000,
                unit: LedgerUnit::Tokens,
                reset: LedgerReset::DailyUtc,
                free_until: None,
                account_requirement: None,
                account_eligible: None,
                daily_checkin_required: false,
                hourly_cap: None,
            },
            used: 950,
            window_start: None,
            checked_in_window: None,
        }];
        let views = ledger_views(&rows, &facts, at(2026, time::Month::December, 4, 12, 0));
        assert_eq!(views.len(), 1);
        let view = &views[0];
        assert_eq!(view.percent, 95);
        assert!(view.past_threshold);
        assert_eq!(view.legs, ["leg-live", "leg-parked", "leg-disabled"]);
        // Only the live leg is a failure: parked and disabled legs are off.
        assert_eq!(view.active_past_threshold, ["leg-live"]);
        assert_eq!(
            view.next_reset,
            Some(at(2026, time::Month::December, 5, 0, 0))
        );
        // At 50% nothing is past the line.
        let rows = [LedgerRow {
            id: "key".into(),
            ledger: rows[0].ledger.clone(),
            used: 500,
            window_start: None,
            checked_in_window: None,
        }];
        let views = ledger_views(&rows, &facts, at(2026, time::Month::December, 4, 12, 0));
        assert!(!views[0].past_threshold);
        assert!(views[0].active_past_threshold.is_empty());
        // A `shared_quota` family row meters the legs of that family.
        let mut family = fact("leg-fam", Some("whoever"));
        family.shared_quota = Some("pool".to_owned());
        let rows = [LedgerRow {
            id: "pool".into(),
            ledger: rows[0].ledger.clone(),
            used: 0,
            window_start: None,
            checked_in_window: None,
        }];
        let views = ledger_views(&rows, &[family], at(2026, time::Month::December, 4, 12, 0));
        assert_eq!(views[0].legs, ["leg-fam"]);
    }

    #[test]
    fn a_402_body_names_subscription_only_by_its_word_anywhere() {
        assert!(subscription_only_402(
            b"{\"error\":{\"type\":\"Subscription_Required\"}}"
        ));
        assert!(subscription_only_402(
            br#"{"error":{"code":"model_requires_subscription","message":"This model requires an active subscription"}}"#
        ));
        // The verb is not the word: "subscribe" alone names no subscription.
        assert!(!subscription_only_402(b"subscribe"));
        assert!(!subscription_only_402(
            br#"{"error":{"code":"insufficient_balance","message":"Not enough credits"}}"#
        ));
        assert!(!subscription_only_402(b""));
    }

    #[test]
    fn the_free_tier_metric_is_found_in_a_body_and_nowhere_else() {
        let measured = br#"{"error":{"code":400,"message":"...gemini-3.1-pro-preview_free_tier_input_token_count, limit: 0"}}"#;
        assert!(free_tier_metric(measured));
        // Case does not matter; the leading underscore is part of the
        // metric's shape (`<model>_free_tier_...`).
        assert!(free_tier_metric(
            b"gemini-3.1-pro-preview_free_TIER_output_token_count"
        ));
        assert!(!free_tier_metric(b"free_TIER_output_token_count"));
        assert!(!free_tier_metric(b"insufficient balance"));
        assert!(!free_tier_metric(b""));
    }

    #[test]
    fn balance_spent_counts_as_quota_exhausted_and_names_subscription_only() {
        let spent = UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::new(),
        };
        let subscription = UpstreamError::BalanceSpent {
            subscription_only: true,
            body: Bytes::new(),
        };
        // Routing and logging treat a 402 like a spent quota: the leg is
        // not retried and the next candidate is tried.
        assert_eq!(spent.kind(), ErrorKind::QuotaExhausted);
        assert_eq!(subscription.kind(), ErrorKind::QuotaExhausted);
        // The flag is what decides revival: only the balance type is
        // re-checked by the ledger timer.
        assert!(!matches!(
            spent,
            UpstreamError::BalanceSpent {
                subscription_only: true,
                ..
            }
        ));
        assert!(matches!(
            subscription,
            UpstreamError::BalanceSpent {
                subscription_only: true,
                ..
            }
        ));
    }

    /// A dropped row is a recovery: the leg is active again. Rows not named
    /// stay, nothing is written when nothing matches, and a malformed file
    /// is never overwritten.
    #[test]
    fn dropping_a_leg_row_recovers_the_leg() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_342_400);
        LegStateFile::extend_park_all(
            &path,
            vec![
                LegRow::parked("numes-a", ParkReason::Gone, None, now),
                LegRow::parked("numes-b", ParkReason::Gone, None, now),
            ],
        )
        .unwrap();
        assert_eq!(
            LegStateFile::drop_legs(&path, &["numes-a".into()]).unwrap(),
            1
        );
        let (file, _) = LegStateFile::read_strict(&path).unwrap();
        assert_eq!(file.leg.len(), 1);
        assert_eq!(file.leg[0].id, "numes-b");
        // Nothing to drop: no row, no error, and the file is unchanged.
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            LegStateFile::drop_legs(&path, &["numes-a".into()]).unwrap(),
            0
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // A malformed file is an error and stays as it is.
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(LegStateFile::drop_legs(&path, &["numes-b".into()]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not = [toml");
    }

    /// The hourly ceiling is protection for every cap that is metered: a
    /// small day cap (1 to 7 in the ledger's unit) must not compute to 0,
    /// because 0 is the sentinel that turns the ceiling off. An operator
    /// who states `Some(0)` still gets it off.
    #[test]
    fn a_metered_cap_always_keeps_an_hourly_ceiling() {
        let mut ledger = FreeQuotaLedger {
            cap: 0,
            unit: LedgerUnit::Requests,
            reset: LedgerReset::DailyUtc,
            free_until: None,
            account_requirement: None,
            account_eligible: None,
            daily_checkin_required: false,
            hourly_cap: None,
        };
        // No cap to share: nothing is metered, so nothing is enforced.
        assert_eq!(ledger.effective_hourly_cap(), 0);
        for cap in [1u64, 2, 7, 8, 15, 56, 1_000, 100_000_000] {
            ledger.cap = cap;
            let hourly = ledger.effective_hourly_cap();
            assert!(hourly > 0, "cap {cap} keeps an hourly ceiling: {hourly}");
            assert!(hourly <= cap, "cap {cap}: the hour never exceeds the day");
            assert!(
                hourly * 8 >= cap,
                "cap {cap}: eight hours at the ceiling still cover the day"
            );
        }
        // The stated ceiling wins, including the explicit off switch.
        ledger.hourly_cap = Some(0);
        assert_eq!(ledger.effective_hourly_cap(), 0);
        ledger.hourly_cap = Some(3);
        assert_eq!(ledger.effective_hourly_cap(), 3);
    }
}
