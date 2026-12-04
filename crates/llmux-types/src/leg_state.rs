//! One runtime leg state file: the discovery process writes it and the
//! server reads it at startup and on `/admin/reload`, so a park, a recovery
//! or a free-correction candidate changes routing without a redeploy. Config
//! `disabled = true` (credential or leg) is not in this file and always wins:
//! the file can park a leg but can never enable anything the config disables.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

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
#[serde(deny_unknown_fields)]
pub struct FreeQuotaLedger {
    pub cap: u64,
    pub unit: LedgerUnit,
    pub reset: LedgerReset,
    /// When the offer stops being free; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "rfc3339_opt")]
    pub free_until: Option<SystemTime>,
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
    /// `free_until` has passed.
    Expired,
    /// A 402 without a subscription marker: the balance ran out.
    #[serde(rename = "balance_402")]
    Balance402,
    /// A 402 whose body says the model needs a subscription.
    SubscriptionOnly,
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
            Self::Expired => RecoverySignal::LaterFreeUntil,
            Self::Balance402 => RecoverySignal::CredentialRecheck,
            Self::SubscriptionOnly => RecoverySignal::Operator,
            Self::Allowance => RecoverySignal::Operator,
            Self::Manual => RecoverySignal::Operator,
            // Candidates are not parked; nothing "revives" them, adoption
            // is a reviewed decision.
            Self::CorrectionToFree | Self::OutOfSubstitutionRange => RecoverySignal::Operator,
        }
    }
}

/// One `[[leg]]` row.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LegRow {
    pub id: String,
    pub state: LegState,
    /// Why the leg is in `state`; omitted for an active leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ParkReason>,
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
    #[serde(with = "rfc3339")]
    pub observed_at: SystemTime,
}

impl LegRow {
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
            parked_until: until,
            free_until: None,
            free_until_source: None,
            upstream_model: None,
            observed_at,
        }
    }

    /// A leg seen but not adopted.
    pub fn candidate(id: impl Into<String>, reason: ParkReason, observed_at: SystemTime) -> Self {
        Self {
            id: id.into(),
            state: LegState::Candidate,
            reason: Some(reason),
            parked_until: None,
            free_until: None,
            free_until_source: None,
            upstream_model: None,
            observed_at,
        }
    }
}

/// The whole file.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LegStateFile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leg: Vec<LegRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger: Vec<LedgerRow>,
}

/// One `[[ledger]]` row: a free limit G6/F4 enforce.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LedgerRow {
    /// Deployment or credential id the limit belongs to.
    pub id: String,
    #[serde(flatten)]
    pub ledger: FreeQuotaLedger,
    /// What has been consumed of `cap` so far.
    pub used: u64,
}

impl LegStateFile {
    /// Parse the file; unknown keys are an error so a typo cannot silently
    /// un-park a leg.
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// Read the file at `path`. A missing file is an empty state (no park,
    /// no ledger); any other read or parse error is returned so the caller
    /// decides whether to refuse the load.
    ///
    /// Callers that build an executor want [`Self::read_strict`] instead:
    /// it names the file in the error and its `String` error cannot be
    /// dropped by `.ok()` without the result being `Option`, which is how
    /// a malformed file once became a silent "no park".
    pub fn load(path: &std::path::Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Parse and read a file, rejecting unknown keys. An unreadable or
    /// malformed file is an error rather than a silent "no park": a typo
    /// must not un-park a leg.
    pub fn read_strict(path: &std::path::Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|err| format!("{}: {err}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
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
        toml::to_string(self).expect("leg state serialises")
    }

    /// The row for `id`, if the file has one.
    pub fn leg(&self, id: &str) -> Option<&LegRow> {
        self.leg.iter().find(|row| row.id == id)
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

    /// Add `row` to the file at `path` without losing what is already
    /// there: the file is read again, the row is upserted, and the result
    /// replaces the file atomically. A missing file starts an empty state;
    /// a file that does not parse is an error, never overwritten. A row
    /// that is already present unchanged writes nothing.
    pub fn write_leg(path: &std::path::Path, row: LegRow) -> std::io::Result<()> {
        let mut file = Self::load(path)?;
        if file.leg(&row.id) == Some(&row) {
            return Ok(());
        }
        file.upsert_leg(row);
        crate::persist::atomic_write(path, file.to_toml().as_bytes())
    }

    /// Like [`Self::write_leg`], for a park the gateway re-records on every
    /// spent-balance answer: the row's `parked_until` never moves earlier
    /// than the one already in the file, so a longer park an operator or a
    /// provider reset hint set stays, and the file is not rewritten when
    /// only `observed_at` would change.
    pub fn extend_park(path: &std::path::Path, mut row: LegRow) -> std::io::Result<()> {
        let mut file = Self::load(path)?;
        if let Some(existing) = file.leg(&row.id) {
            if existing.state == row.state && existing.reason == row.reason {
                row.parked_until = existing.parked_until.max(row.parked_until);
                if existing.parked_until == row.parked_until
                    && existing.upstream_model == row.upstream_model
                {
                    return Ok(());
                }
                row.observed_at = existing.observed_at.max(row.observed_at);
            }
        }
        file.upsert_leg(row);
        crate::persist::atomic_write(path, file.to_toml().as_bytes())
    }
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
            (ParkReason::SubscriptionOnly, RecoverySignal::Operator),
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
            ledger: vec![LedgerRow {
                id: "100milionseek".into(),
                ledger: FreeQuotaLedger {
                    cap: 100_000_000,
                    unit: LedgerUnit::Tokens,
                    reset: LedgerReset::DailyUtc,
                    free_until: Some(free_until),
                },
                used: 12_000,
            }],
        };
        let text = file.to_toml();
        assert!(text.contains("state = \"parked\""));
        assert!(text.contains("reason = \"quota_90\""));
        assert!(text.contains("state = \"candidate\""));
        assert!(text.contains("reason = \"correction_to_free\""));
        assert!(text.contains("unit = \"tokens\""));
        assert_eq!(LegStateFile::parse(&text).unwrap(), file);
        assert_eq!(file.leg("morph-kimi").unwrap().parked_until, Some(until));
        assert_eq!(file.leg("kilo-beam").unwrap().parked_until, None);
        assert!(file.leg("unknown").is_none());
    }

    #[test]
    fn unknown_keys_are_rejected_so_a_typo_cannot_unpark() {
        // "parked_untill" is a typo: the file must fail to load, not load
        // with the row read as a timed park or an active leg.
        let typo = r#"
[[leg]]
id = "kilo-beam"
state = "parked"
reason = "gone"
parked_untill = 2026-12-11T00:00:00Z
observed_at = 2026-12-04T00:00:00Z
"#;
        let err = LegStateFile::parse(typo).unwrap_err();
        assert!(format!("{err}").contains("parked_untill"), "{err}");

        let bad_state = r#"
[[leg]]
id = "kilo-beam"
state = "park"
observed_at = 2026-12-04T00:00:00Z
"#;
        assert!(LegStateFile::parse(bad_state).is_err());

        let bad_ledger = r#"
[[ledger]]
id = "x"
cap = 1
unit = "tokens"
reset = "daily_utc"
used = 0
capx = 2
"#;
        assert!(LegStateFile::parse(bad_ledger).is_err());
    }

    #[test]
    fn an_empty_or_missing_file_is_no_park() {
        assert_eq!(LegStateFile::parse("").unwrap(), LegStateFile::default());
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
            ledger: Vec::new(),
        };
        let text = file.to_toml();
        assert!(text.contains(r#"upstream_model = "tencent/hy3""#), "{text}");
        let parsed = LegStateFile::parse(&text).unwrap();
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
        let parsed = LegStateFile::parse(old).unwrap();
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
            ledger: Vec::new(),
        };
        assert!(!plain.to_toml().contains("upstream_model"));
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
            format!(
                "[[leg]]\nid = \"other\"\nstate = \"parked\"\nreason = \"gone\"\nobserved_at = \"2026-12-04T00:00:00Z\"\n\n[[ledger]]\nid = \"other\"\ncap = 1\nunit = \"requests\"\nreset = \"none\"\nused = 0\n"
            ),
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
    fn free_until_source_and_weekly_reset_round_trip() {
        let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let mut row = LegRow::parked("runcrate", ParkReason::Allowance, None, observed);
        row.free_until_source = Some("free_allowance.paused".into());
        let file = LegStateFile {
            leg: vec![row],
            ledger: vec![LedgerRow {
                id: "runcrate".into(),
                ledger: FreeQuotaLedger {
                    cap: 6,
                    unit: LedgerUnit::Requests,
                    reset: LedgerReset::WeeklyUtc { weekday: 1 },
                    free_until: None,
                },
                used: 0,
            }],
        };
        assert_eq!(LegStateFile::parse(&file.to_toml()).unwrap(), file);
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
}
