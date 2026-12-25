//! Polls each `[[budget_guards]]` account usage endpoint and parks the
//! guarded legs once the guarded budget is reached.
//!
//! The two usage formats fail in opposite directions:
//!
//! - Token-priced guards (`morph` and the default) fail open: when usage
//!   cannot be read or priced, no new park is created. A park already decided
//!   for the current UTC day is kept and re-applied every tick (so it
//!   survives `/admin/reload`), and lapses by itself at the next 00:00 UTC.
//! - Allowance guards (`morph_ultra_allowance`) fail closed: their legs are
//!   parked from the moment routing state is published, a failed or missing
//!   read keeps them parked without expiry (not even midnight releases
//!   them), and only a successful read opens them or parks them until the
//!   provider's reset.
//!
//! The provider's own exhaustion response still parks the credential
//! reactively (`ultra_daily_budget_exceeded`).

use crate::AppState;
use axum::body::Bytes;
use http::{header, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use llmux_config::{BudgetGuard, UsageFormat};
use llmux_core::budget_guard::{
    closed_until_read, evaluate, parks_until, utc_date, Allowance, DailyUsage, ModelUsage, Verdict,
};
use llmux_types::{AuthMaterial, HttpClient};
use serde::Deserialize;
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_USAGE_BYTES: usize = 1024 * 1024;

pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
}

pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub(crate) type UsageFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DailyUsage, String>> + Send + 'a>>;

/// Reads one UTC day of account usage. Errors are short descriptions that
/// never carry credential material.
pub(crate) trait UsageSource: Send + Sync {
    fn fetch<'a>(
        &'a self,
        guard: &'a BudgetGuard,
        auth: Option<AuthMaterial>,
        date: &'a str,
    ) -> UsageFuture<'a>;
}

/// Parks decided per guard id, tagged with the account they were measured
/// on. Kept outside the executor so a reload, which rebuilds the executor,
/// gets the same park back on the next tick; a reload that points the guard
/// id at another account drops it.
#[derive(Default)]
pub(crate) struct Parks {
    until: Mutex<HashMap<Arc<str>, (String, SystemTime)>>,
}

/// Close the legs of every allowance guard before routing state is
/// published, so no free Morph leg serves between startup (or a reload)
/// and the first usage read. The first tick replaces this with what the
/// source says: a park at the reset, or a lift.
pub(crate) fn close_allowance_guards(
    config: &llmux_config::RuntimeConfig,
    executor: &llmux_core::Executor,
) {
    for guard in config.budget_guards.iter() {
        if let Some(end) = llmux_core::budget_guard::initial_allowance_park(guard) {
            executor.park_budget_guard(guard, end);
        }
    }
}

/// The account a guard measures: its credential and usage endpoint.
fn account(guard: &BudgetGuard) -> String {
    format!("{}\n{}", guard.credential, guard.usage_url)
}

/// One guard's result for one tick, for logging and tests.
#[derive(Debug, PartialEq)]
pub(crate) struct TickReport {
    pub guard: Arc<str>,
    pub verdict: Verdict,
    /// End of the park applied this tick, if any (fresh or remembered).
    pub parked_until: Option<SystemTime>,
    /// Deployments this tick left parked. A read that opens the legs
    /// reports zero here and `parked_until: None`.
    pub parked_deployments: usize,
}

pub(crate) async fn tick(
    state: &AppState,
    parks: &Parks,
    clock: &dyn Clock,
    source: &dyn UsageSource,
) -> Vec<TickReport> {
    let active = state.active.load_full();
    let mut reports = Vec::with_capacity(active.config.budget_guards.len());
    for guard in active.config.budget_guards.iter() {
        let requested_at = clock.now();
        let date = utc_date(requested_at);
        let auth = active
            .guard_auth
            .get(&guard.credential)
            .and_then(|source| source.current().ok());
        let usage = source.fetch(guard, auth, &date).await;
        // Judge the row against the clock after the fetch, not before it:
        // a fetch that straddles the reset must not accept yesterday's row
        // as fresh.
        let now = clock.now();
        let verdict = evaluate(guard, now, usage.as_ref().map_err(String::as_str));
        let parked_until = {
            let mut until = parks.until.lock().expect("budget parks");
            let account = account(guard);
            if until
                .get(&guard.id)
                .is_some_and(|(measured, _)| *measured != account)
            {
                until.remove(&guard.id);
            }
            match &verdict {
                // A successful read decides this day's park. It replaces
                // what an earlier read remembered, including the closed
                // state a failed read left.
                Verdict::AllowancePark { until: reset, .. } => {
                    until.insert(guard.id.clone(), (account, *reset));
                }
                // A failed or missing read closes the legs. The closed
                // state is later than any reset, so it covers a park an
                // earlier read decided.
                Verdict::AllowanceUnknown(_) => {
                    until.insert(guard.id.clone(), (account, closed_until_read()));
                }
                // A fresh allowance read above the reserve supersedes an
                // earlier fail-closed park (the plan came back, or the day
                // rolled over).
                Verdict::AllowanceWithin { .. } => {
                    until.remove(&guard.id);
                }
                _ => {
                    if let Some(end) = parks_until(&verdict) {
                        let entry = until
                            .entry(guard.id.clone())
                            .or_insert_with(|| (account, end));
                        entry.1 = entry.1.max(end);
                    }
                }
            }
            until.retain(|_, (_, end)| *end > now);
            until.get(&guard.id).map(|(_, end)| *end)
        };
        // A failed or missing read keeps the legs closed until a read
        // succeeds. A successful read replaces that closed state with what
        // it says: open (above the reserve) or parked until the reset.
        let parked_deployments = match &verdict {
            Verdict::AllowanceWithin { .. } => {
                active
                    .executor
                    .release_budget_guard(guard, SystemTime::UNIX_EPOCH);
                0
            }
            // A park until the reset replaces the closed state on every
            // guarded deployment. `park_budget_guard` alone would keep the
            // closed state, which is later than any reset.
            Verdict::AllowancePark { until, .. } => {
                let parked = active.executor.park_budget_guard(guard, *until);
                active.executor.release_budget_guard(guard, *until);
                parked
            }
            _ => parked_until.map_or(0, |end| active.executor.park_budget_guard(guard, end)),
        };
        reports.push(TickReport {
            guard: guard.id.clone(),
            verdict,
            parked_until,
            parked_deployments,
        });
    }
    reports
}

fn describe(report: &TickReport) -> String {
    let state = match &report.verdict {
        Verdict::Within { internal_usd } => format!("within internal_usd={internal_usd:.2}"),
        Verdict::Park { internal_usd, .. } => format!("park internal_usd={internal_usd:.2}"),
        Verdict::AllowanceWithin { remaining_usd } => {
            format!("allowance within remaining_usd={remaining_usd:.2}")
        }
        Verdict::AllowancePark { remaining_usd, .. } => {
            format!("allowance park remaining_usd={remaining_usd:.2}")
        }
        Verdict::AllowanceUnknown(missing) => format!(
            "allowance unknown reason={} (fail-closed)",
            missing.log_key()
        ),
        Verdict::Unknown(unknown) => format!("unknown reason={} (fail-open)", unknown.log_key()),
    };
    let parked = report.parked_until.map_or(String::new(), |until| {
        let secs = until
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!(
            " skip_reason=budget_parked parked_until_unix={secs} deployments={}",
            report.parked_deployments
        )
    });
    format!("budget guard {} {state}{parked}", report.guard)
}

/// Runs guards until the app state is dropped. The poll period is the
/// shortest configured interval; the first tick runs immediately, and a
/// reload wakes the loop at once. With no guards it waits for a reload only.
pub(crate) fn spawn(state: Weak<AppState>, source: Arc<dyn UsageSource>) {
    let Some(wake) = state.upgrade().map(|app| Arc::clone(&app.budget_wake)) else {
        return;
    };
    tokio::spawn(async move {
        let parks = Parks::default();
        loop {
            let Some(app) = state.upgrade() else { return };
            for report in tick(&app, &parks, &SystemClock, source.as_ref()).await {
                eprintln!("llmux-server: {}", describe(&report));
            }
            let period = app
                .active
                .load()
                .config
                .budget_guards
                .iter()
                .map(|guard| guard.poll_interval)
                .min();
            drop(app);
            match period {
                Some(period) => {
                    tokio::select! {
                        () = tokio::time::sleep(period) => {}
                        () = wake.notified() => {}
                    }
                }
                None => wake.notified().await,
            }
        }
    });
}

/// Account usage over HTTPS, in the guard's configured response format.
pub(crate) struct HttpUsageSource {
    http: HttpClient,
}

impl HttpUsageSource {
    pub(crate) fn new() -> Self {
        Self {
            http: llmux_types::http_client(),
        }
    }

    async fn get(
        &self,
        guard: &BudgetGuard,
        auth: Option<AuthMaterial>,
        date: &str,
    ) -> Result<DailyUsage, String> {
        let uri: Uri = if guard.usage_format == UsageFormat::MorphUltraAllowance {
            guard.usage_url.clone()
        } else {
            format!("{}?start={date}&end={date}", guard.usage_url)
                .parse()
                .map_err(|_| "invalid usage url".to_owned())?
        };
        let mut request = Request::get(uri)
            .header(header::USER_AGENT, llmux_types::USER_AGENT)
            .header(header::ACCEPT, "application/json");
        match auth {
            Some(AuthMaterial::Bearer(token)) => {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            Some(AuthMaterial::Header { name, value }) => {
                request = request.header(name, value);
            }
            Some(AuthMaterial::Headers(headers)) => {
                for (name, value) in headers {
                    request = request.header(name, value);
                }
            }
            Some(AuthMaterial::None) | None => return Err("credential unavailable".to_owned()),
        }
        let request = request
            .body(Full::new(Bytes::new()))
            .map_err(|_| "invalid usage request".to_owned())?;
        let response = tokio::time::timeout(FETCH_TIMEOUT, self.http.request(request))
            .await
            .map_err(|_| "timeout".to_owned())?
            .map_err(|_| "connect error".to_owned())?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(format!("status {}", status.as_u16()));
        }
        let body = tokio::time::timeout(
            FETCH_TIMEOUT,
            Limited::new(response.into_body(), MAX_USAGE_BYTES).collect(),
        )
        .await
        .map_err(|_| "timeout".to_owned())?
        .map_err(|_| "body unreadable or too large".to_owned())?
        .to_bytes();
        match guard.usage_format {
            UsageFormat::MorphUltraAllowance => parse_morph_allowance(&body, date),
            UsageFormat::Morph => parse_morph_usage(&body, date),
        }
    }
}

impl UsageSource for HttpUsageSource {
    fn fetch<'a>(
        &'a self,
        guard: &'a BudgetGuard,
        auth: Option<AuthMaterial>,
        date: &'a str,
    ) -> UsageFuture<'a> {
        Box::pin(self.get(guard, auth, date))
    }
}

#[derive(Deserialize)]
struct MorphUsage {
    days: Vec<MorphDay>,
}

#[derive(Deserialize)]
struct MorphDay {
    date: String,
    #[serde(default)]
    models: Vec<MorphModel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MorphModel {
    model: String,
    /// `false` rows are billed per token outside the plan allowance.
    #[serde(default)]
    included_in_plan: Option<bool>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

/// The `date` row of a Morph account usage body. A body without that row
/// reports the latest row it has, so `evaluate` sees a stale day and fails
/// open rather than treating it as zero spend. Rows marked
/// `includedInPlan: false` are billed outside the shared plan allowance and
/// are dropped, so they never spend the guard's budget.
fn parse_morph_usage(body: &[u8], date: &str) -> Result<DailyUsage, String> {
    let usage: MorphUsage =
        serde_json::from_slice(body).map_err(|_| "invalid usage body".to_owned())?;
    let day = usage
        .days
        .into_iter()
        .max_by(|a, b| {
            (a.date == date)
                .cmp(&(b.date == date))
                .then(a.date.cmp(&b.date))
        })
        .ok_or_else(|| "usage body has no days".to_owned())?;
    Ok(DailyUsage {
        date: day.date,
        models: day
            .models
            .into_iter()
            .filter(|row| row.included_in_plan != Some(false))
            .map(|row| ModelUsage {
                model: row.model,
                input_tokens: row.input_tokens,
                cached_input_tokens: row.cached_input_tokens,
                output_tokens: row.output_tokens,
            })
            .collect(),
        allowance: None,
    })
}

/// The Morph account usage body's plan allowance for today. The endpoint
/// is the same as the per-model one; the allowance guard reads only
/// `ultraDailyAllowance`, which is `null` when the key is not on the plan.
/// `limit` and `spent` arrive as decimal strings ("70.00", "2.13"); they
/// are parsed as integer milli-dollars so the reserve comparison never
/// depends on float parsing. A body whose allowance is missing or `null`
/// still parses (with `allowance: None`), so `evaluate` fails closed on it
/// instead of the guard reporting a fetch error.
#[derive(Deserialize)]
struct MorphAllowance {
    #[serde(default, rename = "ultraDailyAllowance")]
    ultra_daily_allowance: Option<MorphAllowanceRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MorphAllowanceRow {
    #[serde(default)]
    date: Option<String>,
    limit: MorphUsd,
    spent: MorphUsd,
    /// ISO-8601 instant, for example "2026-11-30T00:00:00.000Z".
    resets_at: String,
}

/// A decimal USD amount as the provider prints it, kept as milli-dollars.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct MorphUsd(u64);

impl TryFrom<String> for MorphUsd {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let millis = parse_usd_millis(&value)?;
        Ok(Self(millis))
    }
}

/// `"70.00"` → `70_000`. Rejects signs, exponents and more than three
/// decimal places, so the provider cannot widen the unit by formatting.
fn parse_usd_millis(value: &str) -> Result<u64, String> {
    let (whole, frac) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || (value.ends_with('.') && frac.is_empty())
        || frac.len() > 3
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !frac.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid usd amount {value:?}"));
    }
    let frac = format!("{frac:0<3}");
    let millis = format!("{whole}{frac}");
    millis
        .parse()
        .map_err(|_| format!("usd amount out of range: {value:?}"))
}

/// `2026-11-30T00:00:00.000Z` → unix seconds. Only the exact UTC `Z` form
/// the provider sends is accepted; an offset form is an error, because a
/// wrong offset would park the legs for the wrong length of time.
fn parse_reset_instant(value: &str) -> Result<u64, String> {
    let bytes = value.as_bytes();
    let ok = bytes.len() == 24
        && bytes.ends_with(b"Z")
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.';
    if !ok {
        return Err(format!("invalid reset instant {value:?}"));
    }
    let digits: Vec<u8> = (0..24)
        .filter(|i| !matches!(i, 4 | 7 | 10 | 13 | 16 | 19 | 23))
        .map(|i| bytes[i])
        .collect();
    if !digits.iter().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid reset instant {value:?}"));
    }
    let number = |from: usize, to: usize| -> i64 {
        value[from..to]
            .bytes()
            .fold(0i64, |acc, digit| acc * 10 + i64::from(digit - b'0'))
    };
    let year = number(0, 4);
    let month = number(5, 7);
    let day = number(8, 10);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("invalid reset instant {value:?}"));
    }
    // Days since 1970-01-01 by civil-from-days (Howard Hinnant's algorithm,
    // reversed), valid for every year after 1970.
    let hour = number(11, 13);
    let minute = number(14, 16);
    let second = number(17, 19);
    if hour > 23 || minute > 59 || second > 59 || year < 1970 {
        return Err(format!("invalid reset instant {value:?}"));
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;
    let secs = days_since_epoch * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(secs).map_err(|_| format!("invalid reset instant {value:?}"))
}

fn parse_morph_allowance(body: &[u8], date: &str) -> Result<DailyUsage, String> {
    let usage: MorphAllowance =
        serde_json::from_slice(body).map_err(|_| "invalid usage body".to_owned())?;
    // The row's own `date` is the day the allowance describes; a body with
    // no row date is read as the day that was asked for.
    let Some(row) = usage.ultra_daily_allowance else {
        return Ok(DailyUsage {
            date: date.to_owned(),
            models: Vec::new(),
            allowance: None,
        });
    };
    let allowance = Allowance {
        limit_usd_millis: row.limit.0,
        spent_usd_millis: row.spent.0,
        resets_at_unix: parse_reset_instant(&row.resets_at)?,
    };
    Ok(DailyUsage {
        date: row.date.unwrap_or_else(|| date.to_owned()),
        models: Vec::new(),
        allowance: Some(allowance),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_with_state;
    use axum::{
        extract::{Query, State},
        routing::{get, post},
        Json, Router,
    };
    use llmux_config::RuntimeConfig;
    use llmux_providers::DevinAcpConfig;
    use llmux_testkit::TestServer;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 2026-11-29T12:00:00Z and the following 00:00 UTC.
    const NOON: u64 = 1_795_953_600;
    const RESET: u64 = 1_795_996_800;

    struct FixedClock(Mutex<SystemTime>);

    impl FixedClock {
        fn at(secs: u64) -> Self {
            Self(Mutex::new(
                SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            ))
        }
        fn set(&self, secs: u64) {
            *self.0.lock().unwrap() = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        }
    }

    impl Clock for FixedClock {
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }
    }

    /// Answers with the queued results in order and records requested dates.
    struct Scripted {
        answers: Mutex<Vec<Result<DailyUsage, String>>>,
        dates: Mutex<Vec<String>>,
        authed: AtomicUsize,
    }

    impl Scripted {
        fn new(answers: Vec<Result<DailyUsage, String>>) -> Self {
            Self {
                answers: Mutex::new(answers.into_iter().rev().collect()),
                dates: Mutex::default(),
                authed: AtomicUsize::new(0),
            }
        }
    }

    impl UsageSource for Scripted {
        fn fetch<'a>(
            &'a self,
            _: &'a BudgetGuard,
            auth: Option<AuthMaterial>,
            date: &'a str,
        ) -> UsageFuture<'a> {
            let authed = match &auth {
                Some(AuthMaterial::Bearer(token)) => token.as_ref() == "synthetic-morph",
                Some(AuthMaterial::Header { value, .. }) => value == "Bearer synthetic-morph",
                _ => false,
            };
            if authed {
                self.authed.fetch_add(1, Ordering::Relaxed);
            }
            self.dates.lock().unwrap().push(date.to_owned());
            let answer = self.answers.lock().unwrap().pop().expect("scripted answer");
            Box::pin(async move { answer })
        }
    }

    fn kimi(date: &str, output_tokens: u64) -> DailyUsage {
        DailyUsage {
            date: date.into(),
            models: vec![
                ModelUsage {
                    model: "DeepSeek V4.1 Flash".into(),
                    input_tokens: 9_000_000_000,
                    cached_input_tokens: 8_000_000_000,
                    output_tokens: 90_000_000,
                },
                ModelUsage {
                    model: "Kimi K3.1 Pro".into(),
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    output_tokens,
                },
            ],
            allowance: None,
        }
    }

    /// The 2026-12-04 Morph Ultra dashboard, as the account usage endpoint
    /// reports it: "Used today $2.13 of $70.00", resetting at 00:00 UTC.
    const ULTRA_BODY: &str = r#"{"ultraDailyAllowance":{"date":"2026-11-29","limit":"70.00","spent":"2.13","resetsAt":"2026-11-30T00:00:00.000Z"}}"#;

    fn ultra(date: &str, spent_millis: u64) -> DailyUsage {
        ultra_resetting_at(date, spent_millis, RESET)
    }

    fn ultra_resetting_at(date: &str, spent_millis: u64, resets_at_unix: u64) -> DailyUsage {
        DailyUsage {
            date: date.into(),
            models: Vec::new(),
            allowance: Some(Allowance {
                limit_usd_millis: 70_000,
                spent_usd_millis: spent_millis,
                resets_at_unix,
            }),
        }
    }

    /// `config_for` with the guard reading the plan allowance and no prices.
    fn ultra_config() -> String {
        ultra_config_with_usage_url("https://usage.example/api/v1/account/usage")
    }

    fn ultra_config_with_usage_url(usage_url: &str) -> String {
        let config = config_for(usage_url, Some(("morph", r#"["morph-kimi"]"#)));
        config
            .replace(
                "internal_budget_usd = 10.0",
                "usage_format = \"morph_ultra_allowance\"\ninternal_budget_usd = 10.0",
            )
            .replace(
                "external_models = [\"DeepSeek V4.1 Flash\"]\n",
                "",
            )
            .replace(
                "[budget_guards.prices]\n\"Kimi K3.1 Pro\" = { input = 2.5, cached_input = 0.29, output = 14.0 }\n",
                "",
            )
    }

    #[test]
    fn allowance_body_parses_to_millis_and_reset_instant() {
        let parsed = parse_morph_allowance(ULTRA_BODY.as_bytes(), "2026-11-29").unwrap();
        assert_eq!(parsed, ultra("2026-11-29", 2_130));
        // A body for another day keeps that day, so `evaluate` sees it as stale.
        let other_day = ULTRA_BODY.replace("2026-11-29", "2026-11-28");
        assert_eq!(
            parse_morph_allowance(other_day.as_bytes(), "2026-11-29").unwrap(),
            ultra("2026-11-28", 2_130)
        );
        // `null`: the key is not on the plan. It parses, and fails closed.
        assert_eq!(
            parse_morph_allowance(br#"{"ultraDailyAllowance":null}"#, "2026-11-29").unwrap(),
            DailyUsage {
                date: "2026-11-29".into(),
                ..DailyUsage::default()
            }
        );
        assert_eq!(
            parse_morph_allowance(b"{}", "2026-11-29")
                .unwrap()
                .allowance,
            None
        );
        for (body, reason) in [
            // A row without `resetsAt` never deserialises: the park could not
            // be timed, so the body is refused as a whole.
            (
                r#"{"ultraDailyAllowance":{"limit":"70.00","spent":"2.13"}}"#,
                "usage body",
            ),
            // A JSON number is not the provider's decimal-string form.
            (
                r#"{"ultraDailyAllowance":{"limit":70.00,"spent":2.13,"resetsAt":"2026-11-30T00:00:00.000Z"}}"#,
                "usage body",
            ),
            // Signs, exponents and a fourth decimal are refused by the
            // milli-dollar parser; serde folds its error into the body error.
            (
                r#"{"ultraDailyAllowance":{"limit":"-70.00","spent":"2.13","resetsAt":"2026-11-30T00:00:00.000Z"}}"#,
                "usage body",
            ),
            (
                r#"{"ultraDailyAllowance":{"limit":"7e1","spent":"2.13","resetsAt":"2026-11-30T00:00:00.000Z"}}"#,
                "usage body",
            ),
            (
                r#"{"ultraDailyAllowance":{"limit":"70.0001","spent":"2.13","resetsAt":"2026-11-30T00:00:00.000Z"}}"#,
                "usage body",
            ),
            (
                r#"{"ultraDailyAllowance":{"limit":"70.00","spent":"2.13","resetsAt":"2026-11-30T00:00:00+00:00"}}"#,
                "reset",
            ),
        ] {
            let err = parse_morph_allowance(body.as_bytes(), "2026-11-29")
                .expect_err("malformed allowance must be a fetch error");
            assert!(err.contains(reason), "{body}: {err}");
        }
        for bad in ["-70.00", "7e1", "70.0001", "", ".5", "70.", "７0.00"] {
            assert!(parse_usd_millis(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_usd_millis("70").unwrap(), 70_000);
        assert_eq!(parse_usd_millis("70.5").unwrap(), 70_500);
        assert_eq!(parse_usd_millis("0.070").unwrap(), 70);
        assert_eq!(parse_reset_instant("1970-01-01T00:00:00.000Z").unwrap(), 0);
        assert_eq!(
            parse_reset_instant("2026-11-30T00:00:00.000Z").unwrap(),
            RESET
        );
        // 2026-12-31T23:59:59Z and 2027-01-01T00:00:00Z are one second apart.
        assert_eq!(
            parse_reset_instant("2027-01-01T00:00:00.000Z").unwrap()
                - parse_reset_instant("2026-12-31T23:59:59.000Z").unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn allowance_guard_parks_at_the_reserve_and_fails_closed_on_null() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        // $2.13 spent → $67.87 left: serve. $61 spent → $9 left: park until
        // the provider's reset. `null`: park (fail-closed). A fresh read
        // after the reset lifts the park.
        let source = Scripted::new(vec![
            Ok(ultra("2026-11-29", 2_130)),
            Ok(ultra("2026-11-29", 61_000)),
            Ok(DailyUsage {
                date: "2026-11-29".into(),
                ..DailyUsage::default()
            }),
            // The fresh row after the reset names the following midnight.
            Ok(ultra_resetting_at("2026-11-30", 0, RESET + 86_400)),
        ]);

        let within = tick(&state, &parks, &clock, &source).await;
        assert!(
            matches!(within[0].verdict, Verdict::AllowanceWithin { remaining_usd } if (remaining_usd - 67.87).abs() < 1e-9)
        );
        assert_eq!(within[0].parked_until, None);
        assert!(!parked(&state, "morph-kimi", NOON));

        clock.set(NOON + 600);
        let low = tick(&state, &parks, &clock, &source).await;
        let reset = SystemTime::UNIX_EPOCH + Duration::from_secs(RESET);
        assert_eq!(low[0].parked_until, Some(reset));
        assert_eq!(low[0].parked_deployments, 1);
        assert!(parked(&state, "morph-kimi", NOON + 600));
        assert!(!parked(&state, "relay-other", NOON + 600));

        // The next read is `null`: the allowance is unknown again, so the
        // legs stay closed until a read succeeds, not only until the reset.
        clock.set(NOON + 1_200);
        let null = tick(&state, &parks, &clock, &source).await;
        assert_eq!(
            null[0].parked_until,
            Some(llmux_core::budget_guard::closed_until_read())
        );
        assert!(parked(&state, "morph-kimi", NOON + 1_200));
        assert!(describe(&null[0]).contains("fail-closed"));

        // After the reset a fresh allowance lifts the park.
        clock.set(RESET + 60);
        let fresh = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(fresh[0].verdict, Verdict::AllowanceWithin { .. }));
        assert_eq!(fresh[0].parked_until, None);
        assert!(!parked(&state, "morph-kimi", RESET + 60));
        assert!(!parked_at(
            &state,
            "morph-kimi",
            SystemTime::now() + Duration::from_secs(30)
        ));
    }

    /// A failed read parks without expiry: the park is still in force after
    /// midnight, and after any number of later failed reads. Only a
    /// successful read lifts it.
    #[tokio::test]
    async fn unknown_allowance_stays_parked_across_midnight_until_a_read_succeeds() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let parks = Parks::default();
        let clock = FixedClock::at(RESET - 300);
        let null = || {
            Ok(DailyUsage {
                date: "2026-11-29".into(),
                ..DailyUsage::default()
            })
        };
        let source = Scripted::new(vec![
            Err("timeout".into()),
            null(),
            Err("timeout".into()),
            // The fresh row after the reset names the following midnight;
            // a row whose reset already passed is stale and stays closed.
            Ok(ultra_resetting_at("2026-11-30", 2_130, RESET + 86_400)),
        ]);

        let first = tick(&state, &parks, &clock, &source).await;
        let closed = llmux_core::budget_guard::closed_until_read();
        assert_eq!(
            first[0].parked_until,
            Some(closed),
            "a failed read parks until a read succeeds, not until midnight"
        );

        // Midnight passes; the next read is `null`. The legs stay parked.
        clock.set(RESET + 60);
        let after_midnight = tick(&state, &parks, &clock, &source).await;
        assert!(parked(&state, "morph-kimi", RESET + 60));
        assert!(parked_at(
            &state,
            "morph-kimi",
            SystemTime::now() + Duration::from_secs(86_400 * 400)
        ));
        assert_eq!(after_midnight[0].parked_until, first[0].parked_until);

        // Still failing half an hour later: still parked.
        clock.set(RESET + 1_800);
        tick(&state, &parks, &clock, &source).await;
        assert!(parked(&state, "morph-kimi", RESET + 1_800));

        // A successful read lifts the park at once.
        clock.set(RESET + 2_400);
        let recovered = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(
            recovered[0].verdict,
            Verdict::AllowanceWithin { .. }
        ));
        assert_eq!(recovered[0].parked_until, None);
        assert!(!parked(&state, "morph-kimi", RESET + 2_400));
    }

    /// A successful read above the reserve opens legs an earlier failed
    /// read closed, on the same day: the executor's park is released, not
    /// only the poller's memory of it.
    #[tokio::test]
    async fn recovered_allowance_read_releases_the_executor_park() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        let source = Scripted::new(vec![
            Err("status 503".into()),
            Ok(ultra("2026-11-29", 2_130)),
            Err("status 503".into()),
        ]);

        tick(&state, &parks, &clock, &source).await;
        assert!(
            parked(&state, "morph-kimi", NOON),
            "a failed read closes the legs"
        );

        // The source recovers within the day: the legs open now.
        clock.set(NOON + 600);
        let recovered = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(
            recovered[0].verdict,
            Verdict::AllowanceWithin { .. }
        ));
        assert_eq!(recovered[0].parked_deployments, 0);
        assert!(!parked(&state, "morph-kimi", NOON + 600));
        assert!(!parked_at(
            &state,
            "morph-kimi",
            SystemTime::now() + Duration::from_secs(30)
        ));

        // The source fails again: the legs close again, until the next read.
        clock.set(NOON + 1_200);
        tick(&state, &parks, &clock, &source).await;
        assert!(parked(&state, "morph-kimi", NOON + 1_200));
    }

    /// A fetch that starts before the reset and completes after it must not
    /// accept yesterday's row: judged against the clock after the fetch,
    /// the row is stale, so the legs stay closed until a current read.
    #[tokio::test]
    async fn allowance_row_is_judged_against_the_clock_after_the_fetch() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let parks = Parks::default();
        // The request is dated before midnight; the answer arrives after.
        struct StraddlingClock;
        impl Clock for StraddlingClock {
            fn now(&self) -> SystemTime {
                static CALLS: AtomicUsize = AtomicUsize::new(0);
                let first = CALLS.fetch_add(1, Ordering::Relaxed) == 0;
                let secs = if first { RESET - 1 } else { RESET + 1 };
                SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
            }
        }
        let source = Scripted::new(vec![Ok(ultra("2026-11-29", 2_130))]);

        let report = tick(&state, &parks, &StraddlingClock, &source).await;
        assert!(
            matches!(
                report[0].verdict,
                Verdict::AllowanceUnknown(llmux_core::budget_guard::NoAllowance::Missing)
            ),
            "yesterday's row belongs to another day once the fetch crossed the reset"
        );
        assert_eq!(
            report[0].parked_until,
            Some(closed_until_read()),
            "the legs stay closed"
        );
        assert!(parked(&state, "morph-kimi", RESET + 1));
    }

    /// A successful read at or below the reserve replaces the closed state
    /// with a park until the provider's reset, which then lapses on its own.
    #[tokio::test]
    async fn reserve_read_replaces_the_closed_state_with_a_park_to_the_reset() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        let source = Scripted::new(vec![Err("timeout".into()), Ok(ultra("2026-11-29", 61_000))]);

        tick(&state, &parks, &clock, &source).await;
        assert!(parked_at(
            &state,
            "morph-kimi",
            SystemTime::now() + Duration::from_secs(86_400 * 400)
        ));

        let low = tick(&state, &parks, &clock, &source).await;
        let reset = SystemTime::UNIX_EPOCH + Duration::from_secs(RESET);
        assert_eq!(low[0].parked_until, Some(reset));
        assert!(parked(&state, "morph-kimi", RESET - 1));
        assert!(
            !parked(&state, "morph-kimi", RESET),
            "the reset park lapses on its own"
        );
    }

    /// Publishing routing state closes the allowance guards at once: a leg
    /// on the plan's credential is parked before any usage read ran, at
    /// startup and after `/admin/reload`. A token-priced guard is unchanged.
    #[tokio::test]
    async fn allowance_legs_are_closed_before_the_first_read() {
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let now = SystemTime::now();
        assert!(
            parked_at(&state, "morph-kimi", now),
            "closed before the first read"
        );
        assert!(
            parked_at(&state, "morph-kimi", now + Duration::from_secs(86_400 * 30)),
            "the pre-read park does not lapse on its own"
        );
        assert!(!parked_at(&state, "relay-other", now));

        // `/admin/reload` publishes a new executor: it is closed the same
        // way, before the poller's first read on it.
        let reloaded = app_with_state(
            RuntimeConfig::parse(&ultra_config()).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        state.active.store(reloaded.active.load_full());
        assert!(parked_at(&state, "morph-kimi", SystemTime::now()));

        // The older, fail-open guard format keeps its start-open behaviour.
        let fail_open = app_with_state(
            RuntimeConfig::parse(&config("https://usage.example/api/v1/account/usage")).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        assert!(!parked_at(&fail_open, "morph-kimi", SystemTime::now()));
    }

    fn config(usage_url: &str) -> String {
        config_for(usage_url, Some(("morph", "[\"relay-morph-kimi\"]")))
    }

    /// `guard` is `(credential, deployments TOML array)`; `None` omits it.
    fn config_for(usage_url: &str, guard: Option<(&str, &str)>) -> String {
        std::env::set_var("LLMUX_BUDGET_GUARD_TEST_MORPH", "synthetic-morph");
        std::env::set_var("LLMUX_BUDGET_GUARD_TEST_OTHER", "synthetic-other");
        std::env::set_var("LLMUX_BUDGET_GUARD_TEST_CLIENT", "synthetic-client");
        let guard = guard.map_or(String::new(), |(credential, deployments)| {
            format!(
                r#"
[[budget_guards]]
id = "morph-internal"
credential = "{credential}"
deployments = {deployments}
usage_url = "{usage_url}"
internal_budget_usd = 10.0
external_models = ["DeepSeek V4.1 Flash"]
poll_interval_secs = 600

[budget_guards.prices]
"Kimi K3.1 Pro" = {{ input = 2.5, cached_input = 0.29, output = 14.0 }}
"#
            )
        });
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_BUDGET_GUARD_TEST_CLIENT"]

[[credentials]]
id = "morph"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_BUDGET_GUARD_TEST_MORPH"

[[credentials]]
id = "relay"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_BUDGET_GUARD_TEST_OTHER"

[[models]]
name = "kimi"

[[models.deployments]]
id = "morph-kimi"
credential = "morph"
base_url = "https://morph.example/v1"
upstream_model = "morph-kimik31"
priority = 0

[[models.deployments]]
id = "relay-morph-kimi"
credential = "relay"
base_url = "https://relay.example/v1"
upstream_model = "morph/morph-kimik31"
priority = 1

[[models.deployments]]
id = "relay-other"
credential = "relay"
base_url = "https://relay.example/v1"
upstream_model = "other"
priority = 2

{guard}
"#
        )
    }

    fn devin() -> DevinAcpConfig {
        DevinAcpConfig {
            binary: "/nonexistent/devin".into(),
            home: std::env::temp_dir(),
            turn_timeout: Duration::from_secs(10),
        }
    }

    /// The request the parked-leg tests send: a free-only OpenAI chat
    /// request for the model whose first leg is the free one.
    fn free_only_request() -> llmux_types::GatewayRequest {
        llmux_types::GatewayRequest {
            format: llmux_types::InboundFormat::OpenAiChat,
            model: "kimi".into(),
            stream: false,
            body: Bytes::from_static(
                br#"{"model":"kimi","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            anthropic_headers: http::HeaderMap::new(),
            est_input_tokens: 5000,
            max_output_tokens: None,
            context_overflow: None,
            request_id: llmux_types::RequestId("free-only".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: true,
            owned_subscription: false,
            probe: false,
        }
    }

    /// The same free-only request through the router, as a client sends
    /// it: the bearer key the test config names and the explicit
    /// `x-llmux-free-only` header, over a real loopback HTTP/1.1 connection.
    /// Returns the status line, the `Retry-After` header and the body.
    async fn http_free_only(server: &RunningServer) -> (StatusCode, Option<String>, Value) {
        let body = r#"{"model":"kimi","messages":[{"role":"user","content":"hi"}]}"#;
        let mut stream = tokio::net::TcpStream::connect(server.address)
            .await
            .unwrap();
        stream
            .write_all(
                format!(
                    "POST /v1/chat/completions HTTP/1.1\r\n\
                     Host: localhost\r\n\
                     Authorization: Bearer synthetic-client\r\n\
                     x-llmux-free-only: true\r\n\
                     Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        let (head, payload) = text
            .split_once("\r\n\r\n")
            .expect("a response head and body");
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .and_then(|code| StatusCode::from_u16(code).ok())
            .expect("a status line");
        let retry_after = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
            .map(|(_, value)| value.trim().to_owned());
        (status, retry_after, serde_json::from_str(payload).unwrap())
    }

    /// A running server bound to a loopback port, serving the given router.
    struct RunningServer {
        address: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for RunningServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn serve(router: axum::Router) -> RunningServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        RunningServer { address, task }
    }

    async fn upstream_ok(
        State(seen): State<Arc<Mutex<Vec<Value>>>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        seen.lock().unwrap().push(body);
        Json(serde_json::json!({
            "id":"ok","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        }))
    }

    async fn loopback_upstream() -> (TestServer, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = TestServer::start(
            Router::new()
                .route("/v1/chat/completions", post(upstream_ok))
                .with_state(seen.clone()),
        )
        .await
        .unwrap();
        (server, seen)
    }

    fn config_with_loopback(usage_url: &str, upstream: &TestServer) -> String {
        config_for(usage_url, None).replace(
            "https://morph.example/v1",
            &format!("{}/v1", upstream.url()),
        )
    }

    async fn state(usage_url: &str) -> Arc<AppState> {
        app_with_state(
            RuntimeConfig::parse(&config(usage_url)).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1
    }

    fn parked(state: &AppState, dep: &str, at: u64) -> bool {
        parked_at(state, dep, SystemTime::UNIX_EPOCH + Duration::from_secs(at))
    }

    fn parked_at(state: &AppState, dep: &str, at: SystemTime) -> bool {
        state
            .active
            .load()
            .executor
            .budget_parked_until(dep, at)
            .is_some()
    }

    #[tokio::test]
    async fn over_budget_parks_the_scope_until_reset_and_recovers_next_day() {
        let state = state("https://usage.example/api/v1/account/usage").await;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        // 1M Kimi output tokens = $14 internal; ci's DeepSeek row is ignored.
        let source = Scripted::new(vec![
            Ok(kimi("2026-11-29", 500_000)),
            Ok(kimi("2026-11-29", 1_000_000)),
            Ok(kimi("2026-11-30", 0)),
        ]);

        let first = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(first[0].verdict, Verdict::Within { .. }));
        assert_eq!(first[0].parked_until, None);
        assert!(!parked(&state, "morph-kimi", NOON));

        clock.set(NOON + 600);
        let second = tick(&state, &parks, &clock, &source).await;
        let reset = SystemTime::UNIX_EPOCH + Duration::from_secs(RESET);
        assert!(matches!(second[0].verdict, Verdict::Park { until, .. } if until == reset));
        assert_eq!(second[0].parked_until, Some(reset));
        assert_eq!(second[0].parked_deployments, 2);
        assert!(parked(&state, "morph-kimi", NOON + 600));
        assert!(parked(&state, "relay-morph-kimi", NOON + 600));
        assert!(
            !parked(&state, "relay-other", NOON + 600),
            "other legs on the relay credential keep serving"
        );
        // The park ends exactly at the reset without another tick.
        assert!(!parked(&state, "morph-kimi", RESET));

        clock.set(RESET + 60);
        let third = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(third[0].verdict, Verdict::Within { .. }));
        assert_eq!(third[0].parked_until, None);
        assert_eq!(
            *source.dates.lock().unwrap(),
            ["2026-11-29", "2026-11-29", "2026-11-30"]
        );
        assert_eq!(source.authed.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn unknown_usage_is_fail_open_but_keeps_todays_park_across_reload() {
        let state = state("https://usage.example/api/v1/account/usage").await;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        let source = Scripted::new(vec![
            Err("status 503".into()),
            Ok(kimi("2026-11-29", 1_000_000)),
            Err("timeout".into()),
        ]);

        let unknown = tick(&state, &parks, &clock, &source).await;
        assert_eq!(
            unknown[0].verdict.clone(),
            Verdict::Unknown(llmux_core::budget_guard::Unknown::Fetch(
                "status 503".into()
            ))
        );
        assert_eq!(unknown[0].parked_until, None, "no data never parks");

        tick(&state, &parks, &clock, &source).await;
        assert!(parked(&state, "morph-kimi", NOON));

        // A reload rebuilds the executor, which forgets the park ...
        let rebuilt = app_with_state(
            RuntimeConfig::parse(&config("https://usage.example/api/v1/account/usage")).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        state.active.store(rebuilt.active.load_full());
        assert!(!parked(&state, "morph-kimi", NOON));
        // ... and the next tick restores it even though usage is unreadable.
        let failed = tick(&state, &parks, &clock, &source).await;
        assert!(matches!(failed[0].verdict, Verdict::Unknown(_)));
        assert!(parked(&state, "morph-kimi", NOON));
        assert!(parked(&state, "relay-morph-kimi", NOON));
    }

    #[tokio::test]
    async fn http_source_reads_today_with_the_credential_and_hides_failures() {
        let calls = Arc::new(Mutex::new(
            Vec::<(Option<String>, HashMap<String, String>)>::new(),
        ));
        let seen = calls.clone();
        let server = TestServer::start(Router::new().route(
            "/api/v1/account/usage",
            get(
                move |headers: http::HeaderMap, Query(query): Query<HashMap<String, String>>| {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .map(|value| value.to_str().unwrap().to_owned());
                    seen.lock().unwrap().push((auth, query.clone()));
                    async move {
                        if query.get("start").map(String::as_str) == Some("2026-11-30") {
                            return (StatusCode::UNAUTHORIZED, "nope".to_owned());
                        }
                        (
                            StatusCode::OK,
                            serde_json::json!({
                                "account": "redacted",
                                "days": [
                                    {"date": "2026-11-28", "models": []},
                                    {"date": "2026-11-29", "models": [
                                        {"model": "Kimi K3.1 Pro", "includedInPlan": true,
                                         "inputTokens": 3, "cachedInputTokens": 2, "outputTokens": 1}
                                    ]}
                                ]
                            })
                            .to_string(),
                        )
                    }
                },
            ),
        ))
        .await
        .unwrap();
        let state = state(&format!("{}/api/v1/account/usage", server.url())).await;
        let active = state.active.load_full();
        let guard = &active.config.budget_guards[0];
        let auth = active.guard_auth.get("morph").unwrap().current().unwrap();
        let source = HttpUsageSource::new();

        let usage = source
            .fetch(guard, Some(auth.clone()), "2026-11-29")
            .await
            .unwrap();
        assert_eq!(
            usage,
            DailyUsage {
                date: "2026-11-29".into(),
                models: vec![ModelUsage {
                    model: "Kimi K3.1 Pro".into(),
                    input_tokens: 3,
                    cached_input_tokens: 2,
                    output_tokens: 1,
                }],
                allowance: None,
            }
        );
        let error = source
            .fetch(guard, Some(auth), "2026-11-30")
            .await
            .unwrap_err();
        assert_eq!(error, "status 401");
        assert!(!error.contains("synthetic"));
        assert_eq!(
            source.fetch(guard, None, "2026-11-29").await.unwrap_err(),
            "credential unavailable"
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "no request goes out without the credential");
        assert_eq!(calls[0].0.as_deref(), Some("Bearer synthetic-morph"));
        assert_eq!(
            calls[0].1.get("start").map(String::as_str),
            Some("2026-11-29")
        );
        assert_eq!(
            calls[0].1.get("end").map(String::as_str),
            Some("2026-11-29")
        );
    }

    /// The allowance format goes out as one GET on the configured URL with
    /// the credential, no date query, and its body is dispatched to the
    /// allowance parser.
    #[tokio::test]
    async fn allowance_source_reads_the_plan_endpoint_over_http() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let server = TestServer::start(Router::new().route(
            "/api/v1/account/usage",
            get(
                move |headers: http::HeaderMap, uri: http::Uri| {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .map(|value| value.to_str().unwrap().to_owned());
                    seen.lock().unwrap().push((auth, uri.to_string()));
                    async move {
                        (
                            StatusCode::OK,
                            r#"{"ultraDailyAllowance":{"date":"2026-11-29","limit":"70.00","spent":"2.13","resetsAt":"2026-11-30T00:00:00.000Z"}}"#.to_owned(),
                        )
                    }
                },
            ),
        ))
        .await
        .unwrap();
        let state = app_with_state(
            RuntimeConfig::parse(&ultra_config_with_usage_url(&format!(
                "{}/api/v1/account/usage",
                server.url()
            )))
            .unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let active = state.active.load_full();
        let guard = &active.config.budget_guards[0];
        let auth = active.guard_auth.get("morph").unwrap().current().unwrap();
        let source = HttpUsageSource::new();
        let usage = source.fetch(guard, Some(auth), "2026-11-29").await.unwrap();
        assert_eq!(usage, ultra("2026-11-29", 2_130));
        // The spawned poller may have read the endpoint too; every call
        // carries the credential and the plan URL has no date query.
        let calls = calls.lock().unwrap();
        assert!(!calls.is_empty());
        assert!(calls
            .iter()
            .all(|(auth, _)| auth.as_deref() == Some("Bearer synthetic-morph")));
        assert!(
            calls.iter().all(|(_, uri)| !uri.contains('?')),
            "no date query on the plan endpoint: {calls:?}"
        );
    }

    #[tokio::test]
    async fn spawned_poller_ticks_immediately_with_the_real_clock() {
        let state = state("https://usage.example/api/v1/account/usage").await;
        let today = utc_date(SystemTime::now());
        let source = Arc::new(Scripted::new(vec![Ok(kimi(&today, 1_000_000))]));
        spawn(Arc::downgrade(&state), source.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while state
                .active
                .load()
                .executor
                .budget_parked_until("morph-kimi", SystemTime::now())
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first tick parks without waiting a poll interval");
        assert_eq!(*source.dates.lock().unwrap(), [today]);
    }

    async fn swap_config(state: &AppState, config: &str) {
        let rebuilt = app_with_state(RuntimeConfig::parse(config).unwrap(), None, devin(), None)
            .await
            .unwrap()
            .1;
        state.active.store(rebuilt.active.load_full());
    }

    #[tokio::test]
    async fn a_park_does_not_follow_a_guard_id_to_another_account() {
        let url = "https://usage.example/api/v1/account/usage";
        let state = state(url).await;
        let parks = Parks::default();
        let clock = FixedClock::at(NOON);
        let source = Scripted::new(vec![
            Ok(kimi("2026-11-29", 1_000_000)),
            Err("timeout".into()),
        ]);
        tick(&state, &parks, &clock, &source).await;
        assert!(parked(&state, "morph-kimi", NOON));

        // Same guard id, now guarding the relay account instead.
        swap_config(&state, &config_for(url, Some(("relay", "[]")))).await;
        let report = tick(&state, &parks, &clock, &source).await;
        assert_eq!(report[0].parked_until, None);
        assert!(!parked(&state, "relay-other", NOON));
        assert!(!parked(&state, "relay-morph-kimi", NOON));
    }

    #[tokio::test]
    async fn guards_added_by_reload_are_polled_promptly() {
        let url = "https://usage.example/api/v1/account/usage";
        let state = app_with_state(
            RuntimeConfig::parse(&config_for(url, None)).unwrap(),
            None,
            devin(),
            None,
        )
        .await
        .unwrap()
        .1;
        let today = utc_date(SystemTime::now());
        let source = Arc::new(Scripted::new(vec![Ok(kimi(&today, 1_000_000))]));
        spawn(Arc::downgrade(&state), source.clone());
        tokio::task::yield_now().await;

        swap_config(&state, &config(url)).await;
        state.budget_wake.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !parked(
                &state,
                "morph-kimi",
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a reload that adds a guard is polled without waiting a full period");
    }

    #[tokio::test]
    async fn free_only_request_on_a_parked_free_leg_without_an_allowance_waits_then_uses_it() {
        // The free leg fits but is parked; the only other legs are billed
        // and smaller. Its unstated allowance lowers its rank but does not
        // hide it, so the park is the honest wait and the leg serves after
        // the park ends.
        let (upstream, seen) = loopback_upstream().await;
        let config = config_with_loopback(
            "https://usage.example/api/v1/account/usage",
            &upstream,
        ).replace(
            "upstream_model = \"morph-kimik31\"\npriority = 0",
            "upstream_model = \"morph-kimik31\"\npriority = 0\nbilling = \"free\"\nmax_context = 100000",
        ).replace(
            "upstream_model = \"morph/morph-kimik31\"\npriority = 1",
            "upstream_model = \"morph/morph-kimik31\"\npriority = 1\nmax_context = 1000",
        ).replace(
            "upstream_model = \"other\"\npriority = 2",
            "upstream_model = \"other\"\npriority = 2\nmax_context = 1000",
        );
        let (_router, state) =
            app_with_state(RuntimeConfig::parse(&config).unwrap(), None, devin(), None)
                .await
                .unwrap();
        let active = state.active.load_full();
        let guard = BudgetGuard {
            id: "g".into(),
            credential: "morph".into(),
            deployments: Box::new([]),
            usage_url: "https://usage.example/u".parse().unwrap(),
            usage_format: llmux_config::UsageFormat::Morph,
            internal_budget_usd: 1.0,
            external_models: Box::new([]),
            prices: HashMap::new(),
            poll_interval: Duration::from_secs(600),
        };
        let park_ends = SystemTime::now() + Duration::from_millis(1_100);
        active.executor.park_budget_guard(&guard, park_ends);
        let result = active.executor.execute(free_only_request()).await;
        match result {
            Err(llmux_core::GatewayError::AllCandidatesExhausted {
                attempts: 0,
                retry_after: Some(wait),
            }) => assert!(!wait.is_zero(), "the wait is the park's remaining time"),
            Err(other) => panic!("expected exhaustion with the park wait, got {other:?}"),
            Ok(_) => panic!("expected exhaustion with the park wait, got a response"),
        }
        std::thread::sleep(
            (park_ends + Duration::from_millis(100))
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        );
        assert_eq!(
            active
                .executor
                .budget_parked_until("morph-kimi", SystemTime::now()),
            None,
            "the park is over"
        );
        let response = active
            .executor
            .execute(free_only_request())
            .await
            .expect("the unknown-allowance free leg serves after the park");
        assert_eq!(response.deployment.as_ref(), "morph-kimi");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// The client-visible form of the same contract: a park on an
    /// unknown-allowance free leg carries `Retry-After`, and the retry after
    /// the park reaches the loopback upstream instead of being refused as
    /// ineligible.
    #[tokio::test]
    async fn a_retry_after_a_park_on_a_free_leg_without_an_allowance_reaches_the_upstream() {
        let (upstream, seen) = loopback_upstream().await;
        let config = config_with_loopback(
            "https://usage.example/api/v1/account/usage",
            &upstream,
        ).replace(
            "upstream_model = \"morph-kimik31\"\npriority = 0",
            "upstream_model = \"morph-kimik31\"\npriority = 0\nbilling = \"free\"\nmax_context = 100000",
        ).replace(
            "upstream_model = \"morph/morph-kimik31\"\npriority = 1",
            "upstream_model = \"morph/morph-kimik31\"\npriority = 1\nmax_context = 1000",
        ).replace(
            "upstream_model = \"other\"\npriority = 2",
            "upstream_model = \"other\"\npriority = 2\nmax_context = 1000",
        );
        let (router, state) =
            app_with_state(RuntimeConfig::parse(&config).unwrap(), None, devin(), None)
                .await
                .unwrap();
        let server = serve(router).await;
        let active = state.active.load_full();
        let guard = BudgetGuard {
            id: "g".into(),
            credential: "morph".into(),
            deployments: Box::new([]),
            usage_url: "https://usage.example/u".parse().unwrap(),
            usage_format: llmux_config::UsageFormat::Morph,
            internal_budget_usd: 1.0,
            external_models: Box::new([]),
            prices: HashMap::new(),
            poll_interval: Duration::from_secs(600),
        };
        let park_ends = SystemTime::now() + Duration::from_millis(1_100);
        active.executor.park_budget_guard(&guard, park_ends);
        let (during_status, during_retry_after, _) = http_free_only(&server).await;
        std::thread::sleep(
            (park_ends + Duration::from_millis(100))
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        );
        assert_eq!(
            active
                .executor
                .budget_parked_until("morph-kimi", SystemTime::now()),
            None,
            "the park is over"
        );
        let (after_status, after_retry_after, after_body) = http_free_only(&server).await;
        assert_eq!(during_status, StatusCode::TOO_MANY_REQUESTS);
        assert!(
            during_retry_after.is_some(),
            "the parked usable free leg lends the park's end"
        );
        assert_eq!(after_status, StatusCode::OK, "{after_body}");
        assert_eq!(after_retry_after, None);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// The counterpart for a free leg that states an allowance: free-only
    /// traffic can use it, so a budget-guard park on it is the request's
    /// honest wait. The hint is the time left until the park ends, not
    /// "ready now" and not a missing hint.
    #[tokio::test]
    async fn free_only_request_on_a_parked_free_leg_with_an_allowance_waits_for_the_reset() {
        let config = config_for("https://usage.example/api/v1/account/usage", None)
            .replace(
                "upstream_model = \"morph-kimik31\"\npriority = 0",
                "upstream_model = \"morph-kimik31\"\npriority = 0\nbilling = \"free\"\nmax_context = 100000\nquota = { fixed = [ { unit = \"tokens\", max = 1000000, span_secs = 86400, anchor = \"2026-12-01T00:00:00Z\" } ] }",
            )
            .replace(
                "upstream_model = \"morph/morph-kimik31\"\npriority = 1",
                "upstream_model = \"morph/morph-kimik31\"\npriority = 1\nmax_context = 1000",
            )
            .replace(
                "upstream_model = \"other\"\npriority = 2",
                "upstream_model = \"other\"\npriority = 2\nmax_context = 1000",
            );
        let state = app_with_state(RuntimeConfig::parse(&config).unwrap(), None, devin(), None)
            .await
            .unwrap()
            .1;
        let active = state.active.load_full();
        let guard = BudgetGuard {
            id: "g".into(),
            credential: "morph".into(),
            deployments: Box::new([]),
            usage_url: "https://usage.example/u".parse().unwrap(),
            usage_format: llmux_config::UsageFormat::Morph,
            internal_budget_usd: 1.0,
            external_models: Box::new([]),
            prices: HashMap::new(),
            poll_interval: Duration::from_secs(600),
        };
        let park_ends = SystemTime::now() + Duration::from_secs(3600);
        active.executor.park_budget_guard(&guard, park_ends);
        let request = || llmux_types::GatewayRequest {
            format: llmux_types::InboundFormat::OpenAiChat,
            model: "kimi".into(),
            stream: false,
            body: Bytes::from_static(
                br#"{"model":"kimi","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            anthropic_headers: http::HeaderMap::new(),
            est_input_tokens: 5000,
            max_output_tokens: None,
            context_overflow: None,
            request_id: llmux_types::RequestId("free-only".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: true,
            owned_subscription: false,
            probe: false,
        };
        // The park is the only thing keeping the leg: it is reached for the
        // request's exhaustion, so the answer is exhaustion with the park's
        // remaining time, never a context error and never "ready now".
        let error = match active.executor.execute(request()).await {
            Err(error @ llmux_core::GatewayError::AllCandidatesExhausted { .. }) => error,
            Err(other) => panic!("expected exhaustion with the park reset, got {other:?}"),
            Ok(_) => panic!("expected exhaustion with the park reset, got a response"),
        };
        let llmux_core::GatewayError::AllCandidatesExhausted {
            attempts: 0,
            retry_after: Some(wait),
        } = error
        else {
            panic!("expected exhaustion with the park reset, got {error:?}");
        };
        let left = park_ends
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        assert!(
            wait <= Duration::from_secs(3600) && wait + Duration::from_secs(5) >= left,
            "the hint is the time left until the park ends: wait {wait:?}, left {left:?}"
        );
    }

    #[test]
    fn report_lines_name_the_decision_and_never_the_key() {
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(RESET);
        let parked = describe(&TickReport {
            guard: "morph-internal".into(),
            verdict: Verdict::Park {
                internal_usd: 14.0,
                until,
            },
            parked_until: Some(until),
            parked_deployments: 2,
        });
        assert_eq!(
            parked,
            "budget guard morph-internal park internal_usd=14.00 \
             skip_reason=budget_parked parked_until_unix=1795996800 deployments=2"
        );
        let unknown = describe(&TickReport {
            guard: "morph-internal".into(),
            verdict: Verdict::Unknown(llmux_core::budget_guard::Unknown::Fetch(
                "status 401".into(),
            )),
            parked_until: None,
            parked_deployments: 0,
        });
        assert_eq!(
            unknown,
            "budget guard morph-internal unknown reason=usage_fetch_failed (fail-open)"
        );
        let within = describe(&TickReport {
            guard: "g".into(),
            verdict: Verdict::Within { internal_usd: 1.5 },
            parked_until: None,
            parked_deployments: 0,
        });
        assert_eq!(within, "budget guard g within internal_usd=1.50");
    }

    #[test]
    fn morph_body_without_todays_row_reports_the_stale_day() {
        let mixed = br#"{"days":[{"date":"2026-11-29","models":[
            {"model":"morph-v3-fast","includedInPlan":false,"inputTokens":9,"outputTokens":9},
            {"model":"Kimi K3.1 Pro","includedInPlan":true,"outputTokens":5},
            {"model":"Kimi K3","outputTokens":1}]}]}"#;
        let models: Vec<_> = parse_morph_usage(mixed, "2026-11-29")
            .unwrap()
            .models
            .into_iter()
            .map(|row| row.model)
            .collect();
        assert_eq!(
            models,
            ["Kimi K3.1 Pro", "Kimi K3"],
            "out-of-plan rows are dropped"
        );
        let stale = br#"{"days":[{"date":"2026-11-28","models":[{"model":"Kimi K3.1 Pro","outputTokens":5}]}]}"#;
        assert_eq!(
            parse_morph_usage(stale, "2026-11-29").unwrap().date,
            "2026-11-28"
        );
        assert_eq!(
            parse_morph_usage(br#"{"days":[]}"#, "2026-11-29").unwrap_err(),
            "usage body has no days"
        );
        assert_eq!(
            parse_morph_usage(b"<html>", "2026-11-29").unwrap_err(),
            "invalid usage body"
        );
    }
}
