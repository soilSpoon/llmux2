//! Daily internal-spend guard decision: pure, clock-injected, no I/O.
//!
//! An account allowance (for example Morph Ultra's $70/day at list price) is
//! shared by traffic this gateway never sees. The guard prices the account's
//! per-model usage for the current UTC day, drops the rows attributed to that
//! outside traffic, and parks the guarded legs until the next 00:00 UTC once
//! the remaining internal spend reaches its budget.

use llmux_config::BudgetGuard;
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

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Internal spend is below budget; leave routing as it is.
    Within { internal_usd: f64 },
    /// Internal spend reached the budget: park until `until` (next 00:00 UTC).
    Park {
        internal_usd: f64,
        until: SystemTime,
    },
    /// Fail-open: the guard changes nothing.
    Unknown(Unknown),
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
/// for that day; an `Err` is the source's failure description.
pub fn evaluate(guard: &BudgetGuard, now: SystemTime, usage: Result<&DailyUsage, &str>) -> Verdict {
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

#[cfg(test)]
mod tests {
    use super::*;
    use llmux_config::{ModelPrice, UsageFormat};
    use std::collections::HashMap;

    /// 2026-11-29T12:00:00Z
    const NOON: u64 = 1_795_953_600;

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
}
