//! Daily internal-spend guard decision: pure, clock-injected, no I/O.
//!
//! An account allowance (for example Morph Ultra's $70/day at list price) is
//! shared by traffic this gateway never sees. The guard prices the account's
//! per-model usage for the current UTC day, drops the rows attributed to that
//! outside traffic, and parks the guarded legs until the next 00:00 UTC once
//! the remaining internal spend reaches its budget.

use llmux_config::{BudgetGuard, UsageFormat};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY_SECS: u64 = 86_400;

/// Token counts the account reports for one model on one UTC day.
/// `cached_input_tokens` is a subset of `input_tokens`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelUsage {
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// One UTC day of account usage, as `YYYY-MM-DD` plus per-model rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DailyUsage {
    pub date: String,
    pub models: Vec<ModelUsage>,
    /// The plan's own daily allowance for the same day, when the source
    /// reports one (Morph Ultra's `ultraDailyAllowance`). Amounts are USD at
    /// list price. `None` with a `MorphUltraAllowance` guard means the
    /// account reported no allowance — the key is not on the plan.
    pub allowance: Option<Allowance>,
}

/// A plan's daily allowance as the account reports it: the ceiling, what the
/// whole account has spent today (this gateway included), and when it
/// resets. `spent` may exceed `limit` by up to the 30-minute reporting lag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allowance {
    pub limit_usd_millis: u64,
    pub spent_usd_millis: u64,
    /// Unix seconds of the next reset; the source's `resetsAt`.
    pub resets_at_unix: u64,
}

impl Allowance {
    /// USD still available before the ceiling, floored at zero.
    pub fn remaining_usd(&self) -> f64 {
        self.limit_usd_millis.saturating_sub(self.spent_usd_millis) as f64 / 1_000.0
    }
}

/// Why the guard could not decide. Every variant is fail-open: no new park is
/// created, and a park already set for the current day stays until its reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// The usage source failed (network, status, timeout, or body shape).
    Fetch(String),
    /// The source returned no row for the current UTC day.
    MissingToday,
    /// An internal row with tokens has no configured price.
    Unpriced(String),
}

impl Unknown {
    pub fn log_key(&self) -> &'static str {
        match self {
            Self::Fetch(_) => "usage_fetch_failed",
            Self::MissingToday => "usage_missing_today",
            Self::Unpriced(_) => "usage_unpriced_model",
        }
    }
}

/// Why an allowance-reading guard could not serve traffic. Unlike
/// `Unknown`, every variant here fails closed: the legs stay parked until
/// the source answers again, because a leg on a plan the key does not have
/// would either bill per token or be refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoAllowance {
    /// The usage source failed (network, status, timeout, or body shape).
    Fetch(String),
    /// The source returned no allowance: the key is not on the plan
    /// (`ultraDailyAllowance: null`), or no row for today.
    Missing,
    /// The row's own reset instant is already in the past: the row is stale
    /// and its remaining amount says nothing about right now.
    Stale,
}

impl NoAllowance {
    pub fn log_key(&self) -> &'static str {
        match self {
            Self::Fetch(_) => "usage_fetch_failed",
            Self::Missing => "usage_allowance_missing",
            Self::Stale => "usage_allowance_stale",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Internal spend is below budget; leave routing as it is.
    Within { internal_usd: f64 },
    /// Internal spend reached the budget: park until `until` (next 00:00 UTC).
    Park {
        internal_usd: f64,
        until: SystemTime,
    },
    /// The plan allowance still has more than the reserve left.
    AllowanceWithin { remaining_usd: f64 },
    /// The plan allowance is at or below the reserve: park until the
    /// plan's reset, as the source reports it (00:00 UTC for Morph Ultra).
    AllowancePark {
        remaining_usd: f64,
        until: SystemTime,
    },
    /// Fail-closed for an allowance guard: no allowance is known, so the
    /// legs park until the next successful read.
    AllowanceUnknown(NoAllowance),
    /// Fail-open: the guard changes nothing.
    Unknown(Unknown),
}

/// Whether `verdict` says the guarded legs must not serve now.
///
/// A fail-closed park (`AllowanceUnknown`) lasts until the next 00:00 UTC
/// and never less than `min_park`, so a poll that stays unknown cannot let
/// the park lapse between two ticks (the caller passes at least its own poll
/// interval). A park with a provider reset keeps that instant.
pub fn parks_until(verdict: &Verdict, now: SystemTime, min_park: Duration) -> Option<SystemTime> {
    match verdict {
        Verdict::Park { until, .. } | Verdict::AllowancePark { until, .. } => Some(*until),
        Verdict::AllowanceUnknown(_) => Some(next_utc_midnight(now).max(now + min_park)),
        Verdict::Within { .. } | Verdict::AllowanceWithin { .. } | Verdict::Unknown(_) => None,
    }
}

/// When an allowance guard's legs park before the first read: fail-closed
/// from the moment routing state is published, until the first tick can
/// replace it with what the source says. The park has no expiry of its own
/// (`until_first_read`), so it cannot lapse between startup and the first
/// poll, whatever the clock says.
pub fn initial_allowance_park(guard: &BudgetGuard) -> Option<SystemTime> {
    matches!(guard.usage_format, UsageFormat::MorphUltraAllowance).then(until_first_read)
}

/// The instant a pre-read park carries: the latest instant the executor's
/// nanosecond clock can name (year 2554), so later than any real reset and
/// never reached by a tick's clock. The first read replaces it.
pub fn until_first_read() -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::MAX)
}

/// `YYYY-MM-DD` of `now` in UTC.
pub fn utc_date(now: SystemTime) -> String {
    let days = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / DAY_SECS;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The first 00:00 UTC strictly after `now`.
pub fn next_utc_midnight(now: SystemTime) -> SystemTime {
    let days = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / DAY_SECS;
    UNIX_EPOCH + Duration::from_secs((days + 1) * DAY_SECS)
}

/// Howard Hinnant's days-to-civil conversion for the proleptic Gregorian
/// calendar, restricted to dates on or after 1970-01-01.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// List-price USD spent today by rows that are not attributed to outside
/// traffic, or the reason it cannot be known.
pub fn internal_spend(guard: &BudgetGuard, usage: &DailyUsage) -> Result<f64, Unknown> {
    let mut total = 0.0;
    for row in &usage.models {
        if guard.external_models.contains(&row.model) {
            continue;
        }
        // The same split decides "has tokens" and prices them, so a row the
        // formula would bill is never skipped as empty.
        let cached = row.cached_input_tokens;
        let uncached = row.input_tokens.saturating_sub(cached);
        let Some(price) = guard.prices.get(&row.model) else {
            if uncached == 0 && cached == 0 && row.output_tokens == 0 {
                continue;
            }
            return Err(Unknown::Unpriced(row.model.clone()));
        };
        total += (uncached as f64 * price.input
            + cached as f64 * price.cached_input
            + row.output_tokens as f64 * price.output)
            / 1_000_000.0;
    }
    Ok(total)
}

/// Decide for the UTC day containing `now`. `usage` is the source's answer
/// for that day; an `Err` is the source's failure description. A guard with
/// the `MorphUltraAllowance` format reads the plan allowance; every other
/// guard prices the per-model rows.
pub fn evaluate(guard: &BudgetGuard, now: SystemTime, usage: Result<&DailyUsage, &str>) -> Verdict {
    if guard.usage_format == UsageFormat::MorphUltraAllowance {
        return evaluate_allowance(guard, now, usage);
    }
    let usage = match usage {
        Ok(usage) => usage,
        Err(error) => return Verdict::Unknown(Unknown::Fetch(error.to_owned())),
    };
    if usage.date != utc_date(now) {
        return Verdict::Unknown(Unknown::MissingToday);
    }
    match internal_spend(guard, usage) {
        Err(unknown) => Verdict::Unknown(unknown),
        Ok(internal_usd) if internal_usd >= guard.internal_budget_usd => Verdict::Park {
            internal_usd,
            until: next_utc_midnight(now),
        },
        Ok(internal_usd) => Verdict::Within { internal_usd },
    }
}

/// Park once the plan's remaining allowance is at or below the guard's
/// `internal_budget_usd`, read as the reserve to keep for the rest of the
/// day. The park lasts until the allowance's own reset; a row whose reset
/// is already in the past is stale, and stale rows fail closed (`Stale`)
/// rather than trusting an amount that describes a closed day.
fn evaluate_allowance(
    guard: &BudgetGuard,
    now: SystemTime,
    usage: Result<&DailyUsage, &str>,
) -> Verdict {
    let usage = match usage {
        Ok(usage) => usage,
        Err(error) => return Verdict::AllowanceUnknown(NoAllowance::Fetch(error.to_owned())),
    };
    let Some(allowance) = usage
        .allowance
        .as_ref()
        .filter(|_| usage.date == utc_date(now))
    else {
        return Verdict::AllowanceUnknown(NoAllowance::Missing);
    };
    let until = UNIX_EPOCH + Duration::from_secs(allowance.resets_at_unix);
    if until <= now {
        return Verdict::AllowanceUnknown(NoAllowance::Stale);
    }
    let remaining_usd = allowance.remaining_usd();
    if remaining_usd <= guard.internal_budget_usd {
        Verdict::AllowancePark {
            remaining_usd,
            until,
        }
    } else {
        Verdict::AllowanceWithin { remaining_usd }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmux_config::{ModelPrice, UsageFormat};
    use std::collections::HashMap;

    /// 2026-11-29T12:00:00Z
    const NOON: u64 = 1_795_953_600;
    /// Any poll interval; the park must not depend on it.
    const MIN_PARK: Duration = Duration::from_secs(600);

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn guard(budget: f64) -> BudgetGuard {
        BudgetGuard {
            id: "morph-internal".into(),
            credential: "morph".into(),
            deployments: Box::new([]),
            usage_url: "https://usage.example/api/v1/account/usage"
                .parse()
                .unwrap(),
            usage_format: UsageFormat::Morph,
            internal_budget_usd: budget,
            external_models: Box::new(["DeepSeek V4.1 Flash".into()]),
            prices: HashMap::from([
                (
                    "Kimi K3.1 Pro".to_owned(),
                    ModelPrice {
                        input: 2.5,
                        cached_input: 0.29,
                        output: 14.0,
                    },
                ),
                (
                    "DeepSeek V4.1 Flash Abliterated".to_owned(),
                    ModelPrice {
                        input: 0.3,
                        cached_input: 0.03,
                        output: 1.2,
                    },
                ),
            ]),
            poll_interval: Duration::from_secs(600),
        }
    }

    fn row(model: &str, input: u64, cached: u64, output: u64) -> ModelUsage {
        ModelUsage {
            model: model.into(),
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
        }
    }

    fn day(date: &str, models: Vec<ModelUsage>) -> DailyUsage {
        DailyUsage {
            date: date.into(),
            models,
            allowance: None,
        }
    }

    #[test]
    fn utc_calendar_math_matches_known_dates() {
        assert_eq!(utc_date(at(0)), "1970-01-01");
        assert_eq!(utc_date(at(NOON)), "2026-11-29");
        assert_eq!(utc_date(at(951_782_400)), "2000-02-29");
        assert_eq!(utc_date(at(1_798_761_599)), "2026-12-31");
        assert_eq!(utc_date(at(1_798_761_600)), "2027-01-01");
        // 2026-11-30T00:00:00Z, strictly after noon and after the exact boundary.
        assert_eq!(next_utc_midnight(at(NOON)), at(1_795_996_800));
        assert_eq!(next_utc_midnight(at(1_795_910_400)), at(1_795_996_800));
    }

    #[test]
    fn internal_spend_excludes_external_rows_and_prices_cache_reads() {
        // Kimi: 1M uncached * 2.5 + 2M cached * 0.29 + 0.5M out * 14 = 10.08
        let usage = day(
            "2026-11-29",
            vec![
                row("DeepSeek V4.1 Flash", 900_000_000, 800_000_000, 15_000_000),
                row("Kimi K3.1 Pro", 3_000_000, 2_000_000, 500_000),
            ],
        );
        let spend = internal_spend(&guard(10.0), &usage).unwrap();
        assert!((spend - 10.08).abs() < 1e-9, "{spend}");
    }

    #[test]
    fn rows_are_counted_by_the_tokens_the_price_formula_bills() {
        // A source that breaks the cached-is-a-subset invariant still reports
        // billable cache reads: an unpriced row of them is unknown, not zero,
        // and a priced one bills every reported cached token.
        let unpriced = day("2026-11-29", vec![row("Unlisted", 0, 7, 0)]);
        assert_eq!(
            internal_spend(&guard(10.0), &unpriced),
            Err(Unknown::Unpriced("Unlisted".into()))
        );
        let priced = day("2026-11-29", vec![row("Kimi K3.1 Pro", 0, 1_000_000, 0)]);
        let spend = internal_spend(&guard(10.0), &priced).unwrap();
        assert!((spend - 0.29).abs() < 1e-9, "{spend}");
    }

    #[test]
    fn reaching_the_internal_budget_parks_until_next_utc_midnight() {
        let usage = day(
            "2026-11-29",
            vec![
                row("DeepSeek V4.1 Flash", 900_000_000, 800_000_000, 15_000_000),
                row("Kimi K3.1 Pro", 3_000_000, 2_000_000, 500_000),
            ],
        );
        match evaluate(&guard(10.0), at(NOON), Ok(&usage)) {
            Verdict::Park {
                internal_usd,
                until,
            } => {
                assert!((internal_usd - 10.08).abs() < 1e-9);
                assert_eq!(until, at(1_795_996_800));
            }
            other => panic!("expected park, got {other:?}"),
        }
    }

    #[test]
    fn external_traffic_alone_never_parks() {
        // Heavy outside (ci) traffic and $0.45 internal: the guard stays open.
        let usage = day(
            "2026-11-29",
            vec![
                row(
                    "DeepSeek V4.1 Flash",
                    5_000_000_000,
                    4_000_000_000,
                    80_000_000,
                ),
                row(
                    "DeepSeek V4.1 Flash Abliterated",
                    2_000_000,
                    1_000_000,
                    100_000,
                ),
            ],
        );
        let verdict = evaluate(&guard(10.0), at(NOON), Ok(&usage));
        let Verdict::Within { internal_usd } = verdict else {
            panic!("expected within, got {verdict:?}")
        };
        assert!((internal_usd - 0.45).abs() < 1e-9, "{internal_usd}");
    }

    #[test]
    fn unknown_inputs_fail_open() {
        let g = guard(10.0);
        assert_eq!(
            evaluate(&g, at(NOON), Err("timeout")),
            Verdict::Unknown(Unknown::Fetch("timeout".into()))
        );
        // Yesterday's row right after the reset is not today's spend.
        let stale = day("2026-11-28", vec![row("Kimi K3.1 Pro", 50_000_000, 0, 0)]);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&stale)),
            Verdict::Unknown(Unknown::MissingToday)
        );
        let unpriced = day("2026-11-29", vec![row("Kimi K4", 1, 0, 1)]);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&unpriced)),
            Verdict::Unknown(Unknown::Unpriced("Kimi K4".into()))
        );
        // A listed-but-idle unpriced model costs nothing and decides nothing.
        let idle = day("2026-11-29", vec![row("Kimi K4", 0, 0, 0)]);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&idle)),
            Verdict::Within { internal_usd: 0.0 }
        );
        assert_eq!(Unknown::MissingToday.log_key(), "usage_missing_today");
        assert_eq!(
            Unknown::Fetch(String::new()).log_key(),
            "usage_fetch_failed"
        );
        assert_eq!(
            Unknown::Unpriced(String::new()).log_key(),
            "usage_unpriced_model"
        );
    }

    /// The 2026-12-04 dashboard baseline: "Used today $2.13 of $70.00, resets
    /// 00:00 UTC". Amounts travel as integer millis so the arithmetic never
    /// depends on float parsing of the provider's decimal strings.
    fn ultra_guard(reserve_usd: f64) -> BudgetGuard {
        BudgetGuard {
            usage_format: UsageFormat::MorphUltraAllowance,
            prices: HashMap::new(),
            external_models: Box::new([]),
            internal_budget_usd: reserve_usd,
            ..guard(reserve_usd)
        }
    }

    fn with_allowance(
        date: &str,
        limit_millis: u64,
        spent_millis: u64,
        resets_at_unix: u64,
    ) -> DailyUsage {
        DailyUsage {
            date: date.into(),
            models: Vec::new(),
            allowance: Some(Allowance {
                limit_usd_millis: limit_millis,
                spent_usd_millis: spent_millis,
                resets_at_unix,
            }),
        }
    }

    #[test]
    fn allowance_remaining_is_limit_minus_spent_and_the_reserve_parks() {
        let g = ultra_guard(10.0);
        // $70.00 limit, $2.13 spent: $67.87 remain, well above the $10 reserve.
        let rich = with_allowance("2026-11-29", 70_000, 2_130, 1_795_996_800);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&rich)),
            Verdict::AllowanceWithin {
                remaining_usd: 67.87
            }
        );
        // $61.00 spent leaves $9.00: at or below the reserve, park until the
        // provider's reset (the row's own resetsAt, not a guessed midnight).
        let low = with_allowance("2026-11-29", 70_000, 61_000, 1_795_996_800);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&low)),
            Verdict::AllowancePark {
                remaining_usd: 9.0,
                until: at(1_795_996_800)
            }
        );
        // Exactly the reserve parks too; one milli-dollar above it does not.
        let edge = with_allowance("2026-11-29", 70_000, 60_000, 1_795_996_800);
        assert!(matches!(
            evaluate(&g, at(NOON), Ok(&edge)),
            Verdict::AllowancePark { .. }
        ));
        let above = with_allowance("2026-11-29", 70_000, 59_999, 1_795_996_800);
        assert!(matches!(
            evaluate(&g, at(NOON), Ok(&above)),
            Verdict::AllowanceWithin { .. }
        ));
        // The 30-minute reporting lag can report spent above limit; remaining
        // floors at zero rather than going negative.
        let over = with_allowance("2026-11-29", 70_000, 70_500, 1_795_996_800);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&over)),
            Verdict::AllowancePark {
                remaining_usd: 0.0,
                until: at(1_795_996_800)
            }
        );
        assert_eq!(
            parks_until(&Verdict::AllowanceWithin { remaining_usd: 1.0 }, at(NOON), MIN_PARK),
            None
        );
    }

    #[test]
    fn allowance_guards_fail_closed_on_null_stale_or_unreadable_usage() {
        let g = ultra_guard(10.0);
        // `ultraDailyAllowance: null` — the key is not on the plan. No free
        // leg may be advertised, so the legs park until a read succeeds.
        let none = DailyUsage {
            date: "2026-11-29".into(),
            models: Vec::new(),
            allowance: None,
        };
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&none)),
            Verdict::AllowanceUnknown(NoAllowance::Missing)
        );
        // A row whose reset already passed is stale: its amount describes a
        // closed day, so the legs park (fail-closed) until a fresh read.
        let stale = with_allowance("2026-11-29", 70_000, 0, NOON - 1);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&stale)),
            Verdict::AllowanceUnknown(NoAllowance::Stale)
        );
        assert!(
            parks_until(&evaluate(&g, at(NOON), Ok(&stale)), at(NOON), MIN_PARK).is_some(),
            "a stale row parks"
        );
        assert_eq!(NoAllowance::Stale.log_key(), "usage_allowance_stale");
        // Yesterday's allowance says nothing about today's.
        let yesterday = with_allowance("2026-11-28", 70_000, 0, 1_795_996_800);
        assert_eq!(
            evaluate(&g, at(NOON), Ok(&yesterday)),
            Verdict::AllowanceUnknown(NoAllowance::Missing)
        );
        assert_eq!(
            evaluate(&g, at(NOON), Err("status 401")),
            Verdict::AllowanceUnknown(NoAllowance::Fetch("status 401".into()))
        );
        for verdict in [
            evaluate(&g, at(NOON), Ok(&none)),
            evaluate(&g, at(NOON), Err("timeout")),
        ] {
            // One second before midnight the park still reaches past
            // midnight: it waits for a successful read, not the day's end.
            let park = parks_until(&verdict, at(1_795_996_799), MIN_PARK).unwrap();
            assert!(
                park > at(1_795_996_800),
                "an unknown allowance stays parked across midnight: {verdict:?}"
            );
        }
        assert_eq!(NoAllowance::Missing.log_key(), "usage_allowance_missing");
        assert_eq!(
            NoAllowance::Fetch(String::new()).log_key(),
            "usage_fetch_failed"
        );
    }
}
