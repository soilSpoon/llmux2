//! `llmux doctor`: a serving-status report for configured supply, built
//! from the config inventory (no secrets) and the gateway's request log.
//! It never calls a model and never opens an upstream connection.
//!
//! One row per `[provider, credential_scope, billing_mode, model]` names the
//! deployments that served it, how many 200-terminated legs it had in the
//! last 24 hours, whether free-only traffic can reach it, the last error
//! class seen, and a status:
//!
//! - `SERVING_200`: at least one 200 in the window.
//! - `ZERO_200_BLOCKED_BILLED`: no 200, and a free-declared leg that
//!   free-only traffic cannot reach structurally (fallback, catch-all,
//!   disabled credential, or expired) — supply that is connected but
//!   hidden.
//! - `MANUALLY_DISABLED`: a leg whose credential is `disabled = true` in
//!   config. A person switched it off; the runtime never switches it back
//!   on, and it is not a runtime park. When `free_only_eligible` is true
//!   its supply would return if the credential were enabled again.
//! - `ZERO_200_ERR`: no 200, and at least one failed leg in the window.
//! - `ZERO_200_IDLE`: no 200 and no traffic in the window.
//! - `BILLING_DISAGREES_WITH_PROVIDER`: a leg whose `billing` contradicts
//!   the class its provider's metadata states for the model, or a
//!   non-spending `billing` word (`free`, `included`, or
//!   `owned_subscription`) on a leg the operator marked `balance_consuming`
//!   (the provider's meter draws on a prepaid balance, so the word
//!   understates what the leg costs; `free_only_eligible` is false).
//!   Registered free, it is advertised as free supply and can only answer
//!   a billing error; registered billed, free-only routing never chooses
//!   it.
//! - `ADVERTISED_NO_FREE_LEG`: a model name a free-only key's list
//!   advertises that has no free leg for it. A name the key may serve on a
//!   billed leg through `billed_allow` has supply and is not named.
//!
//! The exit code is 2 when any row is not `SERVING_200`, so a cron job can
//! fail loudly; 0 when everything served, 1 for usage or input errors.

use llmux_config::{ConfigInventory, DeploymentInventory};
use llmux_types::Billing;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufRead, BufReader},
    path::PathBuf,
    time::UNIX_EPOCH,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub const EXIT_OK: u8 = 0;
pub const EXIT_UNHEALTHY: u8 = 2;

pub struct DoctorOptions {
    pub config: PathBuf,
    pub request_log: Option<PathBuf>,
    pub now: Option<String>,
}

/// Exit code for the report: 0 when every row served a 200, else 2.
pub fn exit_code(report: &Report) -> u8 {
    if report
        .rows
        .iter()
        .all(|row| row.status == Status::Serving200)
    {
        EXIT_OK
    } else {
        EXIT_UNHEALTHY
    }
}

pub fn run(options: &DoctorOptions) -> Result<Report, String> {
    let inventory = ConfigInventory::load(&options.config)
        .map_err(|err| format!("loading config inventory failed: {err}"))?;
    let now = match options.now.as_deref() {
        Some(text) => {
            let parsed = OffsetDateTime::parse(text, &Rfc3339)
                .map_err(|err| format!("--now must be RFC 3339: {err}"))?;
            // Rows compare an unexpired leg against the reference time in
            // nanoseconds since the epoch, which a time before 1970 cannot
            // give: a usage error, not a panic.
            if parsed.unix_timestamp() < 0 {
                return Err("--now must be on or after 1970-01-01T00:00:00Z".to_owned());
            }
            parsed
        }
        None => OffsetDateTime::now_utc(),
    };
    let log_path = options
        .request_log
        .clone()
        .or_else(|| inventory.request_log.clone());
    let window = Window {
        start_ms: now_ms(now).saturating_sub(86_400_000),
        end_ms: now_ms(now),
    };
    let traffic = match log_path {
        Some(path) => read_traffic(&path, &window)?,
        None => Traffic::default(),
    };
    Ok(build_report(&inventory, &traffic, now))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub source: &'static str,
    /// Rows whose status is not `SERVING_200`.
    pub unhealthy: usize,
    pub rows: Vec<Row>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Status {
    #[serde(rename = "SERVING_200")]
    Serving200,
    #[serde(rename = "ZERO_200_BLOCKED_BILLED")]
    Zero200BlockedBilled,
    #[serde(rename = "ZERO_200_ERR")]
    Zero200Err,
    #[serde(rename = "ZERO_200_IDLE")]
    Zero200Idle,
    /// A leg whose credential is `disabled = true` in config: a person
    /// switched it off, and nothing in the runtime switches it back on. Its
    /// traffic says nothing (it had none), and its billing says nothing
    /// (nothing is mislabelled). What matters is that its free legs are
    /// supply that comes back when the credential is switched on again.
    #[serde(rename = "MANUALLY_DISABLED")]
    ManuallyDisabled,
    /// A name a free-only key's catalog offers that has no free leg a
    /// free-only request could use: the advertisement promises supply the
    /// configuration does not have.
    #[serde(rename = "ADVERTISED_NO_FREE_LEG")]
    AdvertisedNoFreeLeg,
    /// A leg's `billing` contradicts the class its provider's metadata
    /// states for the model, or a `free`, `included`, or
    /// `owned_subscription` word sits on a leg the operator marked
    /// `balance_consuming`: supply advertised or hidden on a wrong word.
    #[serde(rename = "BILLING_DISAGREES_WITH_PROVIDER")]
    BillingDisagreesWithProvider,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Row {
    pub provider: String,
    pub credential_scope: String,
    pub billing_mode: &'static str,
    pub model: String,
    pub deployments: Vec<String>,
    /// Legs in the window that ended in a 200 from upstream.
    #[serde(rename = "24h_200_count")]
    pub count_200_24h: u64,
    /// Failed legs in the window.
    #[serde(rename = "24h_error_count")]
    pub error_count_24h: u64,
    /// Whether free-only traffic can structurally reach this supply: a free
    /// billing marker on a non-fallback, non-catch-all leg whose credential
    /// is enabled, that is not expired and that its provider's meter does
    /// not price as drawing a prepaid balance.
    pub free_only_eligible: bool,
    /// Last error kind seen in the window, oldest to newest by log order.
    pub last_error_class: Option<String>,
    pub status: Status,
}

struct Window {
    start_ms: u64,
    end_ms: u64,
}

#[derive(Default)]
struct Traffic {
    // deployment id -> counts
    served: HashMap<String, u64>,
    errored: HashMap<String, u64>,
    // Each deployment's newest error in the window with the record's time,
    // so a row reports the newest error across its deployments.
    last_error: HashMap<String, LastError>,
}

struct LastError {
    class: String,
    ts_ms: u64,
}

#[derive(Deserialize)]
struct LogRecord {
    ts_ms: u64,
    #[serde(default)]
    legs: Vec<LogLeg>,
}

#[derive(Deserialize)]
struct LogLeg {
    deployment: String,
    outcome: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    error_detail: Option<String>,
}

fn read_traffic(path: &PathBuf, window: &Window) -> Result<Traffic, String> {
    let file = File::open(path).map_err(|err| format!("opening request log failed: {err}"))?;
    let mut traffic = Traffic::default();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|err| format!("reading request log failed: {err}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let record: LogRecord = serde_json::from_str(&line)
            .map_err(|err| format!("request log line {} is not a record: {err}", index + 1))?;
        if record.ts_ms < window.start_ms || record.ts_ms > window.end_ms {
            continue;
        }
        for leg in record.legs {
            let LogLeg {
                deployment,
                outcome,
                status,
                error_detail,
            } = leg;
            if outcome == "routed" && status == Some(200) {
                *traffic.served.entry(deployment).or_default() += 1;
                continue;
            }
            if outcome == "routed" {
                continue;
            }
            *traffic.errored.entry(deployment.clone()).or_default() += 1;
            // `outcome` is the error class the runtime assigned; the detail
            // narrows it (invalid_auth under auth, client_version under
            // not_provisioned) wherever one is present.
            let class = error_detail.unwrap_or(outcome);
            // The log is not promised to be in time order: a row keeps
            // the newest error for the deployment, whichever line it is on.
            let keep = traffic
                .last_error
                .get(&deployment)
                .is_none_or(|kept| kept.ts_ms <= record.ts_ms);
            if keep {
                traffic.last_error.insert(
                    deployment,
                    LastError {
                        class,
                        ts_ms: record.ts_ms,
                    },
                );
            }
        }
    }
    Ok(traffic)
}

fn build_report(inventory: &ConfigInventory, traffic: &Traffic, now: OffsetDateTime) -> Report {
    let mut groups: BTreeMap<(String, String, &'static str, String), Vec<&DeploymentInventory>> =
        BTreeMap::new();
    for model in &inventory.models {
        for dep in &model.deployments {
            let credential_scope = dep
                .credential
                .as_ref()
                .map(|credential| credential.to_string())
                .unwrap_or_else(|| "anonymous".to_owned());
            groups
                .entry((
                    dep.provider.0.to_string(),
                    credential_scope,
                    billing_mode(dep),
                    model.name.to_string(),
                ))
                .or_default()
                .push(dep);
        }
    }
    let disagreements = inventory.billing_disagreements();
    let rows: Vec<Row> = groups
        .into_iter()
        .map(
            |((provider, credential_scope, billing_mode, model), deployments)| {
                let ids: Vec<String> = deployments.iter().map(|dep| dep.id.to_string()).collect();
                let count_200_24h: u64 = ids
                    .iter()
                    .map(|id| traffic.served.get(id).copied().unwrap_or_default())
                    .sum();
                let error_count_24h: u64 = ids
                    .iter()
                    .map(|id| traffic.errored.get(id).copied().unwrap_or_default())
                    .sum();
                // The newest error across the row's deployments, by log time.
                let last_error_class = ids
                    .iter()
                    .filter_map(|id| traffic.last_error.get(id))
                    .max_by_key(|error| error.ts_ms)
                    .map(|error| error.class.clone());
                // A free marker reaches free-only traffic from a regular
                // leg whose credential is enabled and that is unexpired at
                // the report's reference time, and whose provider meter does
                // not draw a prepaid balance: a marked leg the meter prices
                // is money to the same gate routing uses, so the doctor must
                // not call it reachable. An unstated allowance lowers its
                // rank; it no longer hides the leg.
                // Switched off by hand: every leg's credential is disabled
                // in config. Checked before the traffic statuses because a
                // leg that cannot run always has no traffic.
                let manually_disabled = !deployments.is_empty()
                    && deployments.iter().all(|dep| {
                        inventory
                            .credentials
                            .get(dep.credential.as_deref().unwrap_or_default())
                            .is_some_and(|credential| credential.disabled)
                    });
                let reference = now.unix_timestamp_nanos().unsigned_abs();
                // A manually disabled row answers a different question: not
                // "can free-only traffic reach it now" but "would it, once
                // the credential is switched back on". The credential's
                // state is left out of the test for that row alone.
                let free_only_eligible = deployments.iter().any(|dep| {
                    dep.billing == Billing::Free
                        && !dep.balance_consuming
                        && !dep.fallback
                        && dep.upstream_model.as_ref() != "*"
                        && (manually_disabled
                            || inventory
                                .credentials
                                .get(dep.credential.as_deref().unwrap_or_default())
                                .is_none_or(|credential| !credential.disabled))
                        && dep.effective_expiry().is_none_or(|end| {
                            end.duration_since(UNIX_EPOCH)
                                .is_ok_and(|age| age.as_nanos() > reference)
                        })
                });
                let free_marked = deployments.iter().any(|dep| dep.billing == Billing::Free);
                // A wrong billing word is a config fault whatever the traffic
                // was: the traffic statuses would call it healthy, idle or
                // erroneous and hide the cause.
                let billing_disagrees = disagreements
                    .iter()
                    .any(|row| ids.iter().any(|id| id == row.deployment.as_ref()));
                let status = if billing_disagrees {
                    Status::BillingDisagreesWithProvider
                } else if manually_disabled {
                    Status::ManuallyDisabled
                } else if count_200_24h > 0 {
                    Status::Serving200
                } else if free_marked && !free_only_eligible {
                    // Free supply that free-only traffic cannot reach is hidden
                    // whether or not it saw traffic; the traffic-only statuses
                    // would call it healthy-or-idle and hide the mislabel.
                    Status::Zero200BlockedBilled
                } else if error_count_24h > 0 {
                    Status::Zero200Err
                } else {
                    Status::Zero200Idle
                };
                Row {
                    provider,
                    credential_scope,
                    billing_mode,
                    model,
                    deployments: ids,
                    count_200_24h,
                    error_count_24h,
                    free_only_eligible,
                    last_error_class,
                    status,
                }
            },
        )
        .collect();
    // A name a free-only key's list advertises with no free leg for it
    // promises supply the configuration does not have, so the doctor gives
    // the name a row of its own. The inventory computes the set the same
    // way the server's catalog offers names.
    let advertised: Vec<Row> = inventory
        .advertised_without_free_leg_at(
            UNIX_EPOCH
                + std::time::Duration::from_nanos(
                    now.unix_timestamp_nanos()
                        .try_into()
                        .expect("the report's time is after 1970 and before 2262"),
                ),
        )
        .into_iter()
        .map(|model| Row {
            provider: "-".to_owned(),
            credential_scope: "-".to_owned(),
            billing_mode: "-",
            model: model.name.to_string(),
            deployments: model
                .deployments
                .iter()
                .map(|dep| dep.to_string())
                .collect(),
            count_200_24h: 0,
            error_count_24h: 0,
            free_only_eligible: false,
            last_error_class: None,
            status: Status::AdvertisedNoFreeLeg,
        })
        .collect();
    let unhealthy = rows
        .iter()
        .chain(advertised.iter())
        .filter(|row| row.status != Status::Serving200)
        .count();
    let mut rows = rows;
    rows.extend(advertised);
    Report {
        source: "llmux2",
        unhealthy,
        rows,
    }
}

/// The doctor's billing word for a leg. A leg marked free whose rows the
/// operator saw priced on the provider's dashboard is `included`: a
/// benefit-paid leg that draws on a balance, not unlimited free supply.
fn billing_mode(dep: &DeploymentInventory) -> &'static str {
    if dep.balance_consuming && dep.billing == Billing::Free {
        return "included";
    }
    billing_word(dep.billing)
}

fn billing_word(billing: Billing) -> &'static str {
    match billing {
        Billing::Free => "free",
        Billing::Billed => "billed",
        // A flat-rate included leg: one more request adds no cost, so the
        // doctor reports it apart from free, billed and owned subscription.
        Billing::Included => "included",
        Billing::OwnedSubscription => "owned_subscription",
    }
}

fn now_ms(time: OffsetDateTime) -> u64 {
    u64::try_from(time.unix_timestamp_nanos() / 1_000_000).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deployment_keeps_its_newest_error_whichever_line_it_is_on() {
        // The request log is read line by line; a deployment's reported
        // error is the one with the newest record time, not the one that
        // happens to sit last in the file.
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("requests.jsonl");
        let lines = [
            r#"{"ts_ms":3000,"legs":[{"deployment":"dep","outcome":"server","status":502}]}"#,
            r#"{"ts_ms":1000,"legs":[{"deployment":"dep","outcome":"auth","status":401}]}"#,
            r#"{"ts_ms":2000,"legs":[{"deployment":"dep","outcome":"not_provisioned","status":426,"error_detail":"client_version"}]}"#,
        ];
        std::fs::write(&path, lines.join("\n")).expect("the log is written");
        let traffic = read_traffic(
            &path,
            &Window {
                start_ms: 0,
                end_ms: 9_999,
            },
        )
        .expect("the log reads back");
        assert_eq!(traffic.errored["dep"], 3);
        let last = traffic
            .last_error
            .get("dep")
            .expect("the deployment has an error recorded");
        assert_eq!(last.class, "server");
        assert_eq!(last.ts_ms, 3000);
    }
    /// `--now` before 1970 is a usage error, not a panic: the report's
    /// reference time cannot be before the epoch.
    #[test]
    fn doctor_rejects_a_time_before_1970_with_a_usage_error() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("llmux.toml");
        std::fs::write(
            &path,
            r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "paid"
[[models.deployments]]
id = "paid-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "paid-upstream"
billing = "billed"
"#,
        )
        .expect("the config is written");
        let report = run(&DoctorOptions {
            config: path,
            request_log: None,
            now: Some("1969-12-31T23:59:59Z".to_owned()),
        });
        assert!(
            report.is_err(),
            "a time before 1970 is a usage error, not a panic: {report:?}"
        );
    }

    /// K: a leg marked `free` whose provider meter draws a prepaid balance is
    /// money, so free-only traffic cannot reach it. The doctor reads the same
    /// answer routing does and reports the leg as unreachable free supply,
    /// instead of counting a priced leg as free supply the operator only has
    /// to uncover. The row's status keeps the precedence the report already
    /// had: a balance marker on a `free` word is a billing disagreement
    /// (`ConfigInventory::billing_disagreements`), which outranks the
    /// reachability status and names the mislabel more precisely.
    #[test]
    fn a_metered_free_marker_is_not_free_only_supply() {
        let inventory = ConfigInventory::parse(
            r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "metered"
[[models.deployments]]
id = "metered-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "metered-upstream"
billing = "free"
balance_consuming = true

[[models]]
name = "plain"
[[models.deployments]]
id = "plain-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "plain-upstream"
billing = "free"
"#,
        )
        .expect("the config loads");
        let traffic = Traffic {
            served: HashMap::new(),
            errored: HashMap::new(),
            last_error: HashMap::new(),
        };
        let report = build_report(&inventory, &traffic, OffsetDateTime::now_utc());
        let row = |model: &str| {
            report
                .rows
                .iter()
                .find(|row| row.model == model)
                .expect("the model has a row")
        };
        assert!(
            !row("metered").free_only_eligible,
            "a metered free marker is not reachable free supply"
        );
        assert_eq!(
            row("metered").status,
            Status::BillingDisagreesWithProvider,
            "the balance marker on a `free` word is a billing disagreement"
        );
        assert!(
            row("plain").free_only_eligible,
            "an unmarked free leg stays reachable"
        );
    }
}
