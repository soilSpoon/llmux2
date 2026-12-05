use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

async fn admin() -> (TestServer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let server = TestServer::start(
        Router::new()
            .route(
                "/admin/status",
                get(|headers: HeaderMap| async move {
                    if headers["authorization"] != "Bearer admin-key" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error":{"message":"denied"}})),
                        )
                            .into_response();
                    }
                    Json(json!({"uptime_ms": 1, "version": "test"})).into_response()
                }),
            )
            .route("/admin/models", get(|| async { "not json" }))
            .route(
                "/admin/reload",
                post(|| async { Json(json!({"reloaded": true})) }),
            )
            .route(
                "/admin/credentials/{id}/disabled",
                post(
                    |State(calls): State<Arc<AtomicUsize>>,
                     Path(id): Path<String>,
                     Json(body): Json<Value>| async move {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Json(json!({"id": id, "disabled": body["disabled"]}))
                    },
                ),
            )
            .with_state(counted),
    )
    .await
    .unwrap();
    (server, calls)
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_llmux"))
        .args(args)
        .output()
        .unwrap()
}

async fn run_cli(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || run(&args.iter().map(String::as_str).collect::<Vec<_>>()))
        .await
        .unwrap()
}

#[tokio::test]
async fn status_prints_json() {
    let (server, _) = admin().await;
    let out = run_cli(vec![
        "--url".into(),
        server.url(),
        "--key".into(),
        "admin-key".into(),
        "status".into(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["version"], "test");
}

#[tokio::test]
async fn enable_and_disable_post_flag() {
    let (server, calls) = admin().await;
    for (command, expected) in [("enable", false), ("disable", true)] {
        let out = run_cli(vec![
            "--url".into(),
            server.url(),
            "--key".into(),
            "admin-key".into(),
            command.into(),
            "key".into(),
        ])
        .await;
        assert!(
            out.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["disabled"], expected);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn env_vars_target_gateway() {
    let (server, _) = admin().await;
    let url = server.url();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_llmux"))
            .arg("reload")
            .env("LLMUX_ADMIN_URL", url)
            .env("LLMUX_ADMIN_KEY", "admin-key")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(out.status.success());
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["reloaded"], true);
}

#[tokio::test]
async fn bad_usage_and_api_error_fail() {
    let (server, _) = admin().await;
    assert!(!run(&["frobnicate"]).status.success());
    assert!(
        !run(&["--url", &server.url(), "--key", "admin-key", "disable"])
            .status
            .success()
    );
    let out = run_cli(vec![
        "--url".into(),
        server.url(),
        "--key".into(),
        "wrong".into(),
        "status".into(),
    ])
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("denied"));
}

#[tokio::test]
async fn escaped_credential_id_reaches_the_right_route() {
    let (server, _) = admin().await;
    let out = run_cli(vec![
        "--url".into(),
        server.url(),
        "--key".into(),
        "admin-key".into(),
        "disable".into(),
        "team/key%3Aone".into(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["id"], "team/key%3Aone");
}

#[tokio::test]
async fn secrets_never_echo_and_plaintext_remote_is_refused() {
    let out = run(&["--key=supersecret", "status"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--key"), "{stderr}");
    assert!(
        !stderr.contains("supersecret"),
        "key value leaked: {stderr}"
    );

    let out = run(&[
        "--url",
        "http://example.com",
        "--key",
        "admin-key",
        "status",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("plaintext"));

    let (server, _) = admin().await;
    let out = run_cli(vec![
        "--url".into(),
        server.url(),
        "--key".into(),
        "admin-key".into(),
        "models".into(),
    ])
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid JSON"));
}

#[tokio::test]
async fn export_upstream_quota_joins_config_log_and_runtime_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    let log = dir.path().join("requests.jsonl");
    let runtime = dir.path().join("deployments.json");
    let traffic = dir.path().join("traffic-classes.json");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]
request_log = "/not-used-for-this-test/requests.jsonl"

[[credentials]]
id = "cred-free"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"
quota = { rpd = 100 }

[[credentials]]
id = "cred-disabled"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_DISABLED_KEY"
disabled = true

[[shared_quotas]]
name = "free-daily"
fixed = [ { unit = "requests", max = 1000, span_secs = 86400, anchor = "2026-11-25T00:00:00Z" } ]

[[models]]
name = "test-model"
aliases = ["test-alias"]

[[models.deployments]]
id = "free-leg"
credential = "cred-free"
base_url = "https://example.com/v1"
upstream_model = "upstream-test"
priority = 0
quota = { rpm = 10 }
shared_quota = "free-daily"
billing = "free"

[[models]]
name = "parked-model"

[[models.deployments]]
id = "parked-leg"
credential = "cred-disabled"
base_url = "https://example.com/v1"
upstream_model = "parked-upstream"
priority = 0
"#,
    )
    .unwrap();
    std::fs::write(
        &log,
        concat!(
            "{\"ts_ms\":1795694360000,\"request_id\":\"r1\",\"client_key\":\"key_5f6cfe5187aeea01\",\"model\":\"test-model\",\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"outcome\":\"routed\"}],\"latency_ms\":100,\"outcome\":\"routed\"}\n",
            "{\"ts_ms\":1795694370000,\"request_id\":\"r2\",\"client_key\":\"key_1d0d1a8a5278c8ca\",\"model\":\"test-alias\",\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"outcome\":\"rate_limited\"}],\"latency_ms\":20,\"outcome\":\"error\",\"error_kind\":\"rate_limited\"}\n",
            "{\"ts_ms\":1795694380000,\"request_id\":\"r3\",\"client_key\":\"key_1d0d1a8a5278c8ca\",\"model\":\"test-model\",\"attempts\":0,\"legs\":[],\"latency_ms\":0,\"outcome\":\"error\",\"error_kind\":\"all_candidates_exhausted\"}\n",
            "{\"ts_ms\":1795611600000,\"request_id\":\"old\",\"client_key\":\"key_5f6cfe5187aeea01\",\"model\":\"test-model\",\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"outcome\":\"routed\"}],\"latency_ms\":90,\"outcome\":\"routed\"}\n",
            "{\"ts_ms\":1795603200000,\"request_id\":\"ancient-coverage\",\"model\":\"unrelated\",\"attempts\":0,\"legs\":[],\"latency_ms\":0,\"outcome\":\"error\",\"error_kind\":\"all_candidates_exhausted\"}\n",
            // The free leg's own record predating every configured window.
            "{\"ts_ms\":1795604400000,\"request_id\":\"scope-coverage\",\"model\":\"test-model\",\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"outcome\":\"routed\"}],\"latency_ms\":90,\"outcome\":\"routed\"}\n",
            // Written after `--now`: must not reach demand, failures or quota usage.
            "{\"ts_ms\":1795698000000,\"request_id\":\"future\",\"client_key\":\"key_5f6cfe5187aeea01\",\"model\":\"test-model\",\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{\"deployment\":\"free-leg\",\"provider\":\"openai_compat\",\"outcome\":\"rate_limited\"}],\"latency_ms\":30,\"outcome\":\"error\",\"error_kind\":\"rate_limited\"}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        &runtime,
        r#"{"deployments":[{"model":"test-model","id":"free-leg","provider":"openai_compat","priority":0,"disabled":false,"not_provisioned":false,"expired":false,"cooldown_ms":null,"cooldown_scope":null,"rpm_limit":10,"concurrency_limit":null,"in_flight":null,"routed":0,"failed_attempts":0,"stream_errors":0,"handoffs":0,"failure_classes":{},"skip_reasons":{}}]}"#,
    )
    .unwrap();
    std::fs::write(
        &traffic,
        r#"{"key_5f6cfe5187aeea01":{"trafficClass":"ci_buyer_shaped","source":"test-traffic-shape","confidence":"inferred"},"key_1d0d1a8a5278c8ca":{"trafficClass":"synthetic_probe","source":"test-periodic-probe","confidence":"inferred"}}"#,
    )
    .unwrap();

    let out = run(&[
        "export-upstream-quota",
        "--config",
        config.to_str().unwrap(),
        "--request-log",
        log.to_str().unwrap(),
        "--runtime-deployments",
        runtime.to_str().unwrap(),
        "--traffic-classes",
        traffic.to_str().unwrap(),
        "--now",
        "2026-11-26T12:00:00Z",
    ]);
    assert!(
        out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("LLMUX_TEST_UPSTREAM_KEY"),
        "secret reference leaked: {stdout}"
    );
    let body: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(body["source"], "llmux2");
    let rows = body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows
        .iter()
        .find(|row| row["model"] == "test-model")
        .unwrap();
    assert_eq!(row["providerModelId"], "upstream-test");
    assert_eq!(row["legs"][0]["id"], "free-leg");
    assert_eq!(row["legs"][0]["provider"], "openai_compat");
    assert_eq!(row["legs"][0]["priority"], 0);
    assert_eq!(row["freeOrMembership"], "free");
    assert_eq!(row["remainingUnits"], 8);
    assert_eq!(row["resetAt"], "2026-11-27T00:00:00Z");
    assert_eq!(row["marginalCostPer1kReq"], Value::Null);
    assert!(row["availability"]["marginalCostPer1kReq"]
        .as_str()
        .unwrap()
        .contains("opportunity cost"));
    assert_eq!(row["parked"], false);
    assert_eq!(row["recent429"][0]["count"], 1);
    assert_eq!(row["recent429"][0]["kind"], "rate_limited");
    assert_eq!(row["attemptedUnits1h"], 3);
    assert_eq!(row["servedUnits1h"], 1);
    assert_eq!(row["zeroCandidateUnits1h"], 1);
    assert_eq!(row["attemptedUnits24h"], 4);
    assert_eq!(row["servedUnits24h"], 2);
    assert_eq!(row["capacityUnitsPerWindow"], 1000);
    assert_eq!(row["capacitySaturation"], 0.002);
    assert_eq!(row["lastErrorKind"], "all_candidates_exhausted");
    assert_eq!(row["medianFailureLatencyMs"], 10);
    assert_eq!(row["trafficClass"], "mixed");
    assert_eq!(row["clientKeyFingerprint"], Value::Null);
    let traffic_rows = row["trafficBreakdown"].as_array().unwrap();
    let buyer = traffic_rows
        .iter()
        .find(|entry| entry["trafficClass"] == "ci_buyer_shaped")
        .unwrap();
    assert_eq!(buyer["clientKeyFingerprint"], "key_5f6cfe5187aeea01");
    assert_eq!(buyer["classificationConfidence"], "inferred");
    assert_eq!(buyer["attemptedUnits1h"], 1);
    assert_eq!(buyer["servedUnits1h"], 1);
    assert_eq!(buyer["zeroCandidateUnits1h"], 0);
    assert_eq!(buyer["attemptedUnits24h"], 2);
    assert_eq!(buyer["servedUnits24h"], 2);
    let probe = traffic_rows
        .iter()
        .find(|entry| entry["trafficClass"] == "synthetic_probe")
        .unwrap();
    assert_eq!(probe["clientKeyFingerprint"], "key_1d0d1a8a5278c8ca");
    assert_eq!(probe["attemptedUnits1h"], 2);
    assert_eq!(probe["servedUnits1h"], 0);
    assert_eq!(probe["zeroCandidateUnits1h"], 1);
    let windows = row["quotaWindows"].as_array().unwrap();
    assert!(windows.iter().any(|window| {
        window["scope"] == "shared_quota"
            && window["unit"] == "requests"
            && window["max"] == 1000
            && window["remainingUnits"] == 998
            && window["resetAt"] == "2026-11-27T00:00:00Z"
    }));
    assert!(windows.iter().any(|window| {
        window["scope"] == "deployment" && window["max"] == 10 && window["remainingUnits"] == 8
    }));

    let parked = rows
        .iter()
        .find(|row| row["model"] == "parked-model")
        .unwrap();
    assert_eq!(parked["parked"], true);
    assert_eq!(parked["freeOrMembership"], Value::Null);
    assert_eq!(parked["legs"][0]["billingDeclared"], "billed");
    assert!(
        parked["legs"][0].get("billing").is_none(),
        "unverified billing emitted as plan truth: {}",
        parked["legs"][0]
    );
    assert_eq!(parked["legs"][0]["classificationConfidence"], "unknown");
    assert_eq!(parked["legs"][0]["parked"], true);
    assert_eq!(
        parked["legs"][0]["parkReasons"],
        serde_json::json!(["credential_disabled_in_config"])
    );

    let offline = run(&[
        "export-upstream-quota",
        "--config",
        config.to_str().unwrap(),
        "--no-request-log",
        "--now",
        "2026-11-26T12:00:00Z",
    ]);
    assert!(
        offline.status.success(),
        "offline export failed: {}",
        String::from_utf8_lossy(&offline.stderr)
    );
    let offline_body: Value = serde_json::from_slice(&offline.stdout).unwrap();
    let offline_row = offline_body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "test-model")
        .unwrap();
    assert_eq!(offline_row["recent429"], Value::Null);
    assert_eq!(offline_row["attemptedUnits24h"], Value::Null);
    assert_eq!(offline_row["remainingUnits"], Value::Null);
}

#[test]
fn export_upstream_quota_reports_an_owned_subscription_leg_by_its_declaration() {
    // Owned-subscription capacity is neither free nor paid supply, so the
    // inventory must carry the config's own marker instead of inventing one.
    let config = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[credentials]]
id = "ag"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"

[[subscription_guards]]
credential = "ag"
concurrent = 1
rpm = 2
rph = 3
rpd = 4

[[models]]
name = "owned-model"

[[models.deployments]]
id = "owned-leg"
credential = "ag"
base_url = "https://example.com/v1"
upstream_model = "owned-upstream"
billing = "owned_subscription"
"#;
    let rows = export_rows(config, None, None, "2026-11-26T12:00:00Z");
    let leg = &row(&rows, "owned-model")["legs"][0];
    assert_eq!(leg["billingDeclared"], "owned_subscription");
    assert_eq!(leg["freeOrMembership"], Value::Null);
    assert_eq!(leg["classificationConfidence"], "unknown");
    assert!(
        leg.get("billing").is_none(),
        "unverified billing emitted as plan truth: {leg}"
    );
}

/// Runs `export-upstream-quota` against a written config, an optional request
/// log (else `--no-request-log`) and an optional `/admin/deployments` snapshot.
fn export_upstream(config: &str, log: Option<&str>, runtime: Option<&str>, now: &str) -> Output {
    export_upstream_with(config, log, runtime, now, &[])
}

fn export_upstream_with(
    config: &str,
    log: Option<&str>,
    runtime: Option<&str>,
    now: &str,
    extra: &[&str],
) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("llmux.toml");
    std::fs::write(&config_path, config).unwrap();
    let mut args = vec![
        "export-upstream-quota".to_string(),
        "--config".into(),
        config_path.display().to_string(),
        "--now".into(),
        now.into(),
    ];
    match log {
        Some(log) => {
            let path = dir.path().join("requests.jsonl");
            std::fs::write(&path, log).unwrap();
            args.extend(["--request-log".into(), path.display().to_string()]);
        }
        None => args.push("--no-request-log".into()),
    }
    if let Some(runtime) = runtime {
        let path = dir.path().join("deployments.json");
        std::fs::write(&path, runtime).unwrap();
        args.extend(["--runtime-deployments".into(), path.display().to_string()]);
    }
    args.extend(extra.iter().map(ToString::to_string));
    run(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

fn export_rows(config: &str, log: Option<&str>, runtime: Option<&str>, now: &str) -> Vec<Value> {
    export_rows_with(config, log, runtime, now, &[])
}

fn export_rows_with(
    config: &str,
    log: Option<&str>,
    runtime: Option<&str>,
    now: &str,
    extra: &[&str],
) -> Vec<Value> {
    let out = export_upstream_with(config, log, runtime, now, extra);
    assert!(
        out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    body["rows"].as_array().unwrap().clone()
}

fn row<'a>(rows: &'a [Value], model: &str) -> &'a Value {
    rows.iter().find(|row| row["model"] == model).unwrap()
}

/// One routed request whose single upstream leg went to `deployment`.
fn leg_send(ts_ms: u64, model: &str, deployment: &str) -> String {
    format!(
        "{{\"ts_ms\":{ts_ms},\"model\":\"{model}\",\"attempts\":1,\"legs\":[{{\"deployment\":\"{deployment}\",\"outcome\":\"routed\"}}],\"latency_ms\":10,\"outcome\":\"routed\"}}\n"
    )
}

const EXPORT_CREDENTIAL: &str = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[credentials]]
id = "cred"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"
"#;

#[test]
fn export_upstream_quota_rejects_url_credentials_without_echoing_them() {
    let config = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[shared_quotas]]
name = "anon-daily"
rpd = 100

[[models]]
name = "anon-model"

[[models.deployments]]
id = "anon-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://user:wo308-url-secret@example.com/v1"
upstream_model = "anon-upstream"
shared_quota = "anon-daily"
"#;
    let out = export_upstream(config, None, None, "2026-11-26T12:00:00Z");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains("wo308-url-secret") && !stderr.contains("wo308-url-secret"),
        "URL credential leaked: stdout={stdout} stderr={stderr}"
    );
    assert!(!out.status.success(), "userinfo URL was accepted: {stdout}");
    assert!(stderr.contains("base_url"), "unexpected error: {stderr}");
}

#[test]
fn export_upstream_quota_counts_route_equivalent_deployments() {
    // Two ids on one route (provider, credential, base URL, upstream model and
    // quota) share the executor's route-local windows.
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "model-a"

[[models.deployments]]
id = "leg-a"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "same-upstream"
quota = {{ rpm = 10 }}

[[models]]
name = "model-b"

[[models.deployments]]
id = "leg-b"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "same-upstream"
quota = {{ rpm = 10 }}
"#
    );
    let log = [
        leg_send(1_795_694_280_000, "model-a", "leg-a"),
        leg_send(1_795_694_370_000, "model-a", "leg-a"),
        leg_send(1_795_694_371_000, "model-a", "leg-a"),
        leg_send(1_795_694_372_000, "model-a", "leg-a"),
    ]
    .concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:00Z");
    let b = row(&rows, "model-b");
    let window = &b["quotaWindows"][0];
    assert_eq!(window["scope"], "deployment");
    assert_eq!(window["usedUnits"], 3);
    assert_eq!(window["remainingUnits"], 7);
    assert_eq!(b["remainingUnits"], 7);
}

#[test]
fn export_upstream_quota_coverage_is_per_scope_not_log_wide() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "scoped-model"

[[models.deployments]]
id = "scoped-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "scoped-upstream"
quota = {{ rpd = 100 }}
"#
    );
    // An unrelated record two days old says nothing about the scoped leg.
    let log = [
        "{\"ts_ms\":1795521600000,\"model\":\"unrelated\",\"attempts\":0,\"legs\":[],\"latency_ms\":0,\"outcome\":\"error\",\"error_kind\":\"all_candidates_exhausted\"}\n".to_string(),
        leg_send(1_795_690_800_000, "scoped-model", "scoped-leg"),
    ]
    .concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:00Z");
    let scoped = row(&rows, "scoped-model");
    assert_eq!(scoped["quotaWindows"][0]["usedUnits"], 1);
    assert_eq!(scoped["quotaWindows"][0]["remainingUnits"], Value::Null);
    assert_eq!(scoped["remainingUnits"], Value::Null);
}

#[test]
fn export_upstream_quota_keeps_fractional_fixed_window_until_its_boundary() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[shared_quotas]]
name = "daily"
fixed = [ {{ unit = "requests", max = 5, span_secs = 86400, anchor = "2026-11-25T00:00:00.500Z" }} ]

[[models]]
name = "fixed-model"

[[models.deployments]]
id = "fixed-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "fixed-upstream"
shared_quota = "daily"
"#
    );
    let log = [
        leg_send(1_795_561_200_000, "fixed-model", "fixed-leg"),
        leg_send(1_795_608_000_000, "fixed-model", "fixed-leg"),
    ]
    .concat();
    // 250 ms before the window that opened at 2026-11-25T00:00:00.5Z resets.
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T00:00:00.250Z");
    let fixed = row(&rows, "fixed-model");
    let window = &fixed["quotaWindows"][0];
    assert_eq!(window["resetAt"], "2026-11-26T00:00:00.5Z");
    assert_eq!(window["usedUnits"], 1);
    assert_eq!(window["remainingUnits"], 4);
    assert_eq!(fixed["resetAt"], "2026-11-26T00:00:00.5Z");
}

#[test]
fn export_upstream_quota_keeps_fixed_windows_with_distinct_anchors() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[shared_quotas]]
name = "twice-daily"
fixed = [
  {{ unit = "requests", max = 100, span_secs = 86400, anchor = "2026-11-25T00:00:00Z" }},
  {{ unit = "requests", max = 100, span_secs = 86400, anchor = "2026-11-25T12:00:00Z" }},
]

[[models]]
name = "anchored-model"

[[models.deployments]]
id = "anchored-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "anchored-upstream"
shared_quota = "twice-daily"
"#
    );
    let rows = export_rows(&config, None, None, "2026-11-26T06:00:00Z");
    let anchored = row(&rows, "anchored-model");
    let resets: Vec<_> = anchored["quotaWindows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|window| window["resetAt"].clone())
        .collect();
    assert_eq!(
        resets.len(),
        2,
        "distinct anchors collapsed: {}",
        anchored["quotaWindows"]
    );
    assert!(resets.contains(&json!("2026-11-26T12:00:00Z")));
    assert!(resets.contains(&json!("2026-11-27T00:00:00Z")));
    assert_eq!(anchored["resetAt"], "2026-11-26T12:00:00Z");
}

#[test]
fn export_upstream_quota_prefers_runtime_state_and_reports_cooldown_reset() {
    let config = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[credentials]]
id = "cred-reenabled"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"
disabled = true

[[credentials]]
id = "cred-cooling"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_OTHER_KEY"

[[shared_quotas]]
name = "cooling-daily"
fixed = [ { unit = "requests", max = 100, span_secs = 86400, anchor = "2026-11-25T00:00:00Z" } ]

[[models]]
name = "reenabled-model"

[[models.deployments]]
id = "reenabled-leg"
credential = "cred-reenabled"
base_url = "https://example.com/v1"
upstream_model = "reenabled-upstream"

[[models]]
name = "cooling-model"

[[models.deployments]]
id = "cooling-leg"
credential = "cred-cooling"
base_url = "https://example.com/v1"
upstream_model = "cooling-upstream"
shared_quota = "cooling-daily"
"#;
    // The credential was re-enabled through the admin API after startup.
    let runtime = r#"{"deployments":[
      {"id":"reenabled-leg","disabled":false,"not_provisioned":false,"expired":false,"cooldown_ms":null},
      {"id":"cooling-leg","disabled":false,"not_provisioned":false,"expired":false,"cooldown_ms":30000}
    ]}"#;
    let now = "2026-11-26T12:00:00Z";
    // `cooldown_ms` is remaining at capture; the snapshot carries no capture
    // time, so without `--snapshot-at` the expiry is unknown, not now+30s.
    let rows = export_rows(config, None, Some(runtime), now);
    let reenabled = row(&rows, "reenabled-model");
    assert_eq!(reenabled["parked"], false);
    assert_eq!(reenabled["legs"][0]["parkReasons"], json!([]));
    let cooling = row(&rows, "cooling-model");
    assert_eq!(cooling["parked"], Value::Null);
    // The cooldown may end before midnight, so the window reset is not the
    // earliest known reset; the window keeps its own reset.
    assert_eq!(cooling["legs"][0]["resetAt"], Value::Null);
    assert_eq!(cooling["resetAt"], Value::Null);
    assert_eq!(
        cooling["quotaWindows"][0]["resetAt"],
        "2026-11-27T00:00:00Z"
    );
    assert!(cooling["availability"]["resetAt"]
        .as_str()
        .unwrap()
        .contains("--snapshot-at"));

    let captured = ["--snapshot-at", "2026-11-26T11:59:50Z"];
    let rows = export_rows_with(config, None, Some(runtime), now, &captured);
    let cooling = row(&rows, "cooling-model");
    assert_eq!(cooling["parked"], true);
    assert_eq!(cooling["legs"][0]["parkReasons"], json!(["cooldown"]));
    assert_eq!(cooling["legs"][0]["resetAt"], "2026-11-26T12:00:20Z");
    assert_eq!(cooling["resetAt"], "2026-11-26T12:00:20Z");

    let stale = ["--snapshot-at", "2026-11-26T11:59:00Z"];
    let rows = export_rows_with(config, None, Some(runtime), now, &stale);
    let cooling = row(&rows, "cooling-model");
    assert_eq!(cooling["parked"], false);
    assert_eq!(cooling["legs"][0]["parkReasons"], json!([]));
    assert_eq!(cooling["resetAt"], "2026-11-27T00:00:00Z");

    // A capture after `--now` would apply state that did not yet exist.
    let future = ["--snapshot-at", "2026-11-26T12:00:01Z"];
    let out = export_upstream_with(config, None, Some(runtime), now, &future);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "future snapshot was accepted");
    assert!(
        stderr.contains("--snapshot-at must not be later than --now"),
        "unexpected error: {stderr}"
    );
}

#[test]
fn export_upstream_quota_reports_parking_tokens_and_inferred_membership() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("configured.jsonl");
    std::fs::write(
        &log,
        [
            leg_send(1_795_521_600_000, "member-model", "member-a"),
            leg_send(1_795_690_800_000, "member-model", "member-a"),
            "{\"ts_ms\":1795690801000,\"model\":\"member-model\",\"attempts\":0,\"legs\":[],\"latency_ms\":5,\"outcome\":\"error\",\"error_kind\":\"quota_exhausted\"}\n".into(),
        ]
        .concat(),
    )
    .unwrap();
    let config = format!(
        r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]
request_log = "{}"

[[credentials]]
id = "cred"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"

[[shared_quotas]]
name = "anon-tokens"
tpm = 1000
fixed = [ {{ unit = "tokens", max = 5000, span_secs = 3600, anchor = "2026-11-25T00:00:00Z" }} ]

[[models]]
name = "member-model"

[[models.deployments]]
id = "member-a"
credential = "cred"
base_url = "https://daily-cloudcode-pa.googleapis.com/v1"
upstream_model = "member-upstream-a"
quota = {{ rpd = 50 }}

[[models.deployments]]
id = "member-b"
credential = "cred"
base_url = "https://daily-cloudcode-pa.googleapis.com/v1"
upstream_model = "member-upstream-b"
expires_at = 2026-01-01T00:00:00Z

[[models]]
name = "anon-model"

[[models.deployments]]
id = "anon-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://anon.example.com/v1"
upstream_model = "anon-upstream"
shared_quota = "anon-tokens"
"#,
        log.display()
    );
    let runtime = r#"{"deployments":[
      {"id":"member-a","disabled":true,"not_provisioned":true,"expired":false,"cooldown_ms":null},
      {"id":"anon-leg","disabled":false,"not_provisioned":false,"expired":true,"cooldown_ms":null}
    ]}"#;
    let config_path = dir.path().join("llmux.toml");
    std::fs::write(&config_path, config).unwrap();
    let runtime_path = dir.path().join("deployments.json");
    std::fs::write(&runtime_path, runtime).unwrap();
    let traffic_path = dir.path().join("traffic.json");
    std::fs::write(&traffic_path, r#"{"key_5f6cfe5187aeea01":"internal"}"#).unwrap();
    let out = run(&[
        "export-upstream-quota",
        "--config",
        config_path.to_str().unwrap(),
        "--runtime-deployments",
        runtime_path.to_str().unwrap(),
        "--traffic-classes",
        traffic_path.to_str().unwrap(),
        "--now",
        "2026-11-26T12:00:00Z",
    ]);
    assert!(
        out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["inputs"]["requestLogState"], "configured_default");
    let rows = body["rows"].as_array().unwrap();

    let member = row(rows, "member-model");
    assert_eq!(member["freeOrMembership"], "membership");
    assert_eq!(member["providerModelId"], Value::Null);
    assert_eq!(member["parked"], true);
    assert_eq!(
        member["legs"][0]["parkReasons"],
        json!(["disabled_at_runtime", "not_provisioned"])
    );
    assert_eq!(member["legs"][1]["parkReasons"], json!(["expired"]));
    assert_eq!(member["legs"][0]["remainingUnits"], 49);
    assert_eq!(member["recent429"][0]["kind"], "quota_exhausted");
    assert_eq!(member["lastErrorKind"], "quota_exhausted");

    let anon = row(rows, "anon-model");
    assert_eq!(anon["legs"][0]["host"], "anon.example.com");
    assert_eq!(anon["legs"][0]["parkReasons"], json!(["expired"]));
    assert_eq!(anon["remainingUnits"], Value::Null);
    let windows = anon["quotaWindows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert!(windows.iter().all(|window| window["unit"] == "tokens"
        && window["remainingUnits"] == Value::Null
        && window["scopeId"] == "anonymous:openai_compat:https://anon.example.com/v1:anon-tokens"));
    assert!(windows
        .iter()
        .any(|window| window["kind"] == "fixed" && window["resetAt"] == "2026-11-26T13:00:00Z"));
}

#[test]
fn export_upstream_quota_rejects_unusable_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            "{EXPORT_CREDENTIAL}\n[[models]]\nname = \"m\"\n\n[[models.deployments]]\nid = \"leg\"\ncredential = \"cred\"\nbase_url = \"https://example.com/v1\"\nupstream_model = \"u\"\n"
        ),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let bad_log = write("bad.jsonl", "\n{\"ts_ms\":1}\n");
    let bad_runtime = write("runtime.json", "[]");
    let numeric_class = write("numeric.json", r#"{"key_5f6cfe5187aeea01":7}"#);
    let classless = write(
        "classless.json",
        r#"{"key_5f6cfe5187aeea01":{"source":"x"}}"#,
    );
    let missing = dir.path().join("missing").display().to_string();
    let base = ["export-upstream-quota", "--config", config];
    for (extra, expected) in [
        (vec!["--now", "yesterday"], "--now must be RFC 3339"),
        (
            vec!["--no-request-log", "--snapshot-at", "noon"],
            "--snapshot-at must be RFC 3339",
        ),
        (vec!["--request-log", &bad_log], "line 2 is invalid JSON"),
        (vec!["--request-log", &missing], "reading request log"),
        (
            vec!["--no-request-log", "--runtime-deployments", &bad_runtime],
            "runtime deployments",
        ),
        (
            vec!["--no-request-log", "--runtime-deployments", &missing],
            "reading runtime deployments",
        ),
        (
            vec!["--no-request-log", "--traffic-classes", &numeric_class],
            "must be a string or object",
        ),
        (
            vec!["--no-request-log", "--traffic-classes", &classless],
            "missing trafficClass",
        ),
        (
            vec!["--no-request-log", "--traffic-classes", &missing],
            "reading traffic classes",
        ),
        (
            vec!["--no-request-log", "--request-log", &bad_log],
            "conflicts with --request-log",
        ),
    ] {
        let args: Vec<&str> = base.iter().copied().chain(extra.iter().copied()).collect();
        let out = run(&args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{extra:?} succeeded");
        assert!(stderr.contains(expected), "{extra:?}: {stderr}");
    }
    let out = run(&["export-upstream-quota", "--config", &missing]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("loading config inventory failed"));
    let out = run(&["export-upstream-quota"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs --config"));
    let out = run(&["export-upstream-quota", "extra", "--config", config]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("no positional argument"));
    let out = run(&["status", "--no-request-log"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("require export-upstream-quota"));

    // No `server.request_log` and no flag: demand fields are unknown, not zero.
    let out = run(&[
        "export-upstream-quota",
        "--config",
        config,
        "--now",
        "2026-11-26T12:00:00Z",
    ]);
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["inputs"]["requestLogState"], "not_configured");
    assert_eq!(body["rows"][0]["attemptedUnits1h"], Value::Null);
    assert_eq!(body["rows"][0]["parked"], Value::Null);
}

#[test]
fn export_upstream_quota_does_not_report_requests_as_spend() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "spend-model"

[[models.deployments]]
id = "spend-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "spend-upstream"
quota = {{ fixed = [
  {{ unit = "requests", max = 100, span_secs = 86400, anchor = "2026-11-25T00:00:00Z" }},
  {{ unit = "usd_cents", max = 7000, span_secs = 86400, anchor = "2026-11-25T00:00:00Z", price = {{ input = 1000, output = 2000 }} }},
] }}
"#
    );
    let log = [leg_send(1_795_694_280_000, "spend-model", "spend-leg")].concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:00Z");
    let row = row(&rows, "spend-model");
    let requests = row["quotaWindows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|window| window["unit"] == "requests")
        .unwrap();
    let spend = row["quotaWindows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|window| window["unit"] == "usd_cents")
        .unwrap();
    assert_eq!(requests["usedUnits"], 1);
    // Request sends are not cents: spend stays unknown rather than reading
    // the request window's counter.
    assert_eq!(spend["usedUnits"], Value::Null);
    assert_eq!(spend["remainingUnits"], Value::Null);
    assert_eq!(spend["usageSource"], Value::Null);
}

#[test]
fn export_upstream_quota_charges_sends_at_admission_not_completion() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[shared_quotas]]
name = "midnight"
fixed = [ {{ unit = "requests", max = 10, span_secs = 86400, anchor = "2026-11-25T00:00:00Z" }} ]

[[models]]
name = "boundary-model"

[[models.deployments]]
id = "boundary-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "boundary-upstream"
shared_quota = "midnight"
"#
    );
    let send = |ts_ms: u64, latency_ms: u64| {
        format!(
            "{{\"ts_ms\":{ts_ms},\"model\":\"boundary-model\",\"attempts\":1,\"legs\":[{{\"deployment\":\"boundary-leg\",\"outcome\":\"routed\"}}],\"latency_ms\":{latency_ms},\"outcome\":\"routed\"}}\n"
        )
    };
    let log = [
        leg_send(1_795_521_600_000, "boundary-model", "boundary-leg"),
        // Admitted 2026-11-25T23:59:59Z, completed after midnight.
        send(1_795_651_203_000, 4_000),
        // Admitted at 12:00:00, still in flight at 12:00:02.
        send(1_795_694_405_000, 5_000),
        send(1_795_694_406_000, 6_000),
    ]
    .concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T00:01:00Z");
    let window = &row(&rows, "boundary-model")["quotaWindows"][0];
    assert_eq!(window["usedUnits"], 0, "charged to the wrong window");
    assert_eq!(window["remainingUnits"], 10);

    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:02Z");
    let boundary = row(&rows, "boundary-model");
    assert_eq!(boundary["quotaWindows"][0]["usedUnits"], 2);
    // Buyer-visible outcomes stay at completion time.
    assert_eq!(boundary["attemptedUnits1h"], 0);
}

#[test]
fn export_upstream_quota_resolves_default_base_url_for_route_identity() {
    let config = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[models]]
name = "implicit-model"

[[models.deployments]]
id = "implicit-leg"
auth = "none"
provider = "opencode"
upstream_model = "shared-upstream"
quota = { rpm = 10 }

[[models]]
name = "explicit-model"

[[models.deployments]]
id = "explicit-leg"
auth = "none"
provider = "opencode"
base_url = "https://opencode.ai/inference/openai/v1"
upstream_model = "shared-upstream"
quota = { rpm = 10 }
"#;
    let log = [
        leg_send(1_795_694_280_000, "implicit-model", "implicit-leg"),
        leg_send(1_795_694_370_000, "implicit-model", "implicit-leg"),
        leg_send(1_795_694_371_000, "implicit-model", "implicit-leg"),
    ]
    .concat();
    let rows = export_rows(config, Some(&log), None, "2026-11-26T12:00:00Z");
    let explicit = row(&rows, "explicit-model");
    assert_eq!(explicit["quotaWindows"][0]["usedUnits"], 2);
    assert_eq!(explicit["remainingUnits"], 8);
    let implicit = row(&rows, "implicit-model");
    assert_eq!(implicit["legs"][0]["host"], "opencode.ai");
}

#[test]
fn export_upstream_quota_row_capacity_ignores_parked_legs() {
    let config = r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[credentials]]
id = "cred-off"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_UPSTREAM_KEY"
disabled = true

[[credentials]]
id = "cred-on"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_OTHER_KEY"

[[models]]
name = "mixed-model"

[[models.deployments]]
id = "leg-off"
credential = "cred-off"
base_url = "https://example.com/v1"
upstream_model = "mixed-upstream"
quota = { rpd = 90 }

[[models.deployments]]
id = "leg-on"
credential = "cred-on"
base_url = "https://example.com/v1"
upstream_model = "mixed-upstream"
quota = { rpd = 5 }
"#;
    let log = [
        leg_send(1_795_521_600_000, "mixed-model", "leg-off"),
        leg_send(1_795_521_600_000, "mixed-model", "leg-on"),
        leg_send(1_795_690_800_000, "mixed-model", "leg-on"),
        leg_send(1_795_690_801_000, "mixed-model", "leg-on"),
    ]
    .concat();
    let rows = export_rows(config, Some(&log), None, "2026-11-26T12:00:00Z");
    let mixed = row(&rows, "mixed-model");
    let legs = mixed["legs"].as_array().unwrap();
    let off = legs.iter().find(|leg| leg["id"] == "leg-off").unwrap();
    assert_eq!(off["parked"], true);
    assert_eq!(off["remainingUnits"], 90);
    assert_eq!(mixed["remainingUnits"], 3);
    assert_eq!(mixed["capacityUnitsPerWindow"], 5);
}

#[test]
fn export_upstream_quota_rejects_unknown_shared_quota() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[shared_quotas]]
name = "daily-shared"
rpd = 100

[[models]]
name = "renamed-model"

[[models.deployments]]
id = "renamed-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "renamed-upstream"
shared_quota = "daily-free"
"#
    );
    let out = export_upstream(&config, None, None, "2026-11-26T12:00:00Z");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "dangling shared_quota was accepted");
    assert!(
        stderr.contains("unknown shared_quota"),
        "unexpected error: {stderr}"
    );
    assert!(!stderr.contains("LLMUX_TEST_UPSTREAM_KEY"));
}

#[test]
fn export_upstream_quota_bounds_fingerprint_buckets() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "busy-model"

[[models.deployments]]
id = "busy-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "busy-upstream"
"#
    );
    // 64 + 10 distinct valid fingerprints, in first-seen order.
    let log: String = (0..74u64)
        .map(|i| {
            format!(
                "{{\"ts_ms\":{},\"client_key\":\"key_{i:016x}\",\"model\":\"busy-model\",\"attempts\":0,\"legs\":[],\"latency_ms\":1,\"outcome\":\"error\",\"error_kind\":\"all_candidates_exhausted\"}}\n",
                1_795_690_800_000 + i
            )
        })
        .collect();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:00Z");
    let busy = row(&rows, "busy-model");
    let buckets = busy["trafficBreakdown"].as_array().unwrap();
    assert!(buckets.len() <= 65, "{} fingerprint buckets", buckets.len());
    let total: u64 = buckets
        .iter()
        .map(|bucket| bucket["attemptedUnits24h"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 74);
    assert_eq!(busy["attemptedUnits24h"], 74);
    let other = buckets
        .iter()
        .find(|bucket| bucket["clientKeyFingerprint"] == "other")
        .expect("overflow bucket");
    assert_eq!(other["attemptedUnits24h"], 10);
    // First-seen fingerprints keep their own buckets.
    assert!(buckets
        .iter()
        .any(|bucket| bucket["clientKeyFingerprint"] == "key_0000000000000000"));
    assert!(!buckets
        .iter()
        .any(|bucket| bucket["clientKeyFingerprint"] == "key_0000000000000040"));
}

#[test]
fn export_upstream_quota_sliding_window_includes_a_send_at_now() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "edge-model"

[[models.deployments]]
id = "edge-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "edge-upstream"
quota = {{ rpm = 10 }}
"#
    );
    let log = [
        leg_send(1_795_694_339_000, "edge-model", "edge-leg"),
        "{\"ts_ms\":1795694400000,\"model\":\"edge-model\",\"attempts\":1,\"legs\":[{\"deployment\":\"edge-leg\",\"outcome\":\"routed\"}],\"latency_ms\":0,\"outcome\":\"routed\"}\n".into(),
    ]
    .concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T12:00:00Z");
    let window = &row(&rows, "edge-model")["quotaWindows"][0];
    assert_eq!(window["usedUnits"], 1);
    assert_eq!(window["remainingUnits"], 9);

    // The scope's only send is the window's first included millisecond
    // (now - span + 1 ms): it counts, but nothing shows the log reached back
    // to the window start, so remaining stays unknown.
    let partial = "{\"ts_ms\":1795694340001,\"model\":\"edge-model\",\"attempts\":1,\"legs\":[{\"deployment\":\"edge-leg\",\"outcome\":\"routed\"}],\"latency_ms\":0,\"outcome\":\"routed\"}\n";
    let rows = export_rows(&config, Some(partial), None, "2026-11-26T12:00:00Z");
    let window = &row(&rows, "edge-model")["quotaWindows"][0];
    assert_eq!(window["usedUnits"], 1);
    assert_eq!(window["remainingUnits"], Value::Null);
}

#[test]
fn export_upstream_quota_never_echoes_hostile_input() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "hostile-model"

[[models.deployments]]
id = "hostile-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "hostile-upstream"
"#
    );
    let markers = [
        "example-client-secret-plaintext",
        "example-error-kind-secret",
        "example-ts-secret",
        "example-traffic-secret",
        "example-runtime-secret",
    ];
    let assert_clean = |out: &Output| {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for marker in markers {
            assert!(!text.contains(marker), "{marker} leaked: {text}");
        }
    };

    let log = "{\"ts_ms\":1795690800000,\"client_key\":\"example-client-secret-plaintext\",\"model\":\"hostile-model\",\"attempts\":0,\"legs\":[],\"latency_ms\":1,\"outcome\":\"error\",\"error_kind\":\"example-error-kind-secret\"}\n";
    let out = export_upstream(&config, Some(log), None, "2026-11-26T12:00:00Z");
    assert_clean(&out);
    assert!(out.status.success());
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hostile = row(body["rows"].as_array().unwrap(), "hostile-model");
    assert_eq!(hostile["lastErrorKind"], "unknown");
    assert_eq!(
        hostile["trafficBreakdown"][0]["clientKeyFingerprint"],
        "invalid"
    );

    // Typed-field errors must not quote the offending value.
    let bad_line = "{\"ts_ms\":\"example-ts-secret\",\"model\":\"hostile-model\"}\n";
    let out = export_upstream(&config, Some(bad_line), None, "2026-11-26T12:00:00Z");
    assert_clean(&out);
    assert!(!out.status.success());
    let out = export_upstream(
        &config,
        None,
        Some(r#"{"deployments":[{"id":"hostile-leg","disabled":"example-runtime-secret"}]}"#),
        "2026-11-26T12:00:00Z",
    );
    assert_clean(&out);
    assert!(!out.status.success());

    let dir = tempfile::tempdir().unwrap();
    for mapping in [
        r#"{"example-traffic-secret":{"source":"x"}}"#,
        r#"{"example-traffic-secret":"internal"}"#,
        r#"{"key_5f6cfe5187aeea01":7,"example-traffic-secret":7}"#,
    ] {
        let path = dir.path().join("traffic.json");
        std::fs::write(&path, mapping).unwrap();
        let out = export_upstream_with(
            &config,
            None,
            None,
            "2026-11-26T12:00:00Z",
            &["--traffic-classes", path.to_str().unwrap()],
        );
        assert_clean(&out);
        assert!(!out.status.success(), "{mapping} was accepted");
    }
}

#[test]
fn export_upstream_quota_requires_base_url_without_a_provider_default() {
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[models]]
name = "urlless-model"

[[models.deployments]]
id = "urlless-leg"
credential = "cred"
upstream_model = "urlless-upstream"
"#
    );
    let out = export_upstream(&config, None, None, "2026-11-26T12:00:00Z");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "missing base_url was accepted");
    assert!(
        stderr.contains("deployment requires base_url"),
        "unexpected error: {stderr}"
    );
}

#[test]
fn export_upstream_quota_floors_fixed_windows_before_their_anchor() {
    // The anchor is a day ahead of `--now`; the covering window is two spans
    // back (floored), not one (truncated toward zero).
    let config = format!(
        r#"{EXPORT_CREDENTIAL}
[[shared_quotas]]
name = "future-anchor"
fixed = [ {{ unit = "requests", max = 5, span_secs = 86400, anchor = "2026-11-27T00:00:00.500Z" }} ]

[[models]]
name = "early-model"

[[models.deployments]]
id = "early-leg"
credential = "cred"
base_url = "https://example.com/v1"
upstream_model = "early-upstream"
shared_quota = "future-anchor"
"#
    );
    let log = [
        leg_send(1_795_561_200_000, "early-model", "early-leg"),
        leg_send(1_795_608_000_000, "early-model", "early-leg"),
    ]
    .concat();
    let rows = export_rows(&config, Some(&log), None, "2026-11-26T00:00:00.250Z");
    let window = &row(&rows, "early-model")["quotaWindows"][0];
    assert_eq!(window["resetAt"], "2026-11-26T00:00:00.5Z");
    assert_eq!(window["usedUnits"], 1);
    assert_eq!(window["remainingUnits"], 4);
}

#[test]
fn export_upstream_quota_lists_dahl_credentials_without_reading_them() {
    let dir = tempfile::tempdir().unwrap();
    let fingerprint = dir.path().join("dahl-fingerprint");
    std::fs::write(&fingerprint, "example-dahl-fingerprint-secret").unwrap();
    let state = dir.path().join("dahl-state.json");
    let config = format!(
        r#"[server]
client_keys = ["env:LLMUX_TEST_CLIENT_KEY"]

[[credentials]]
id = "dahl-cred"
kind = "dahl"
provider = "openai_compat"
fingerprint = "file:{}"
state_file = "{}"
allocation_tokens = 500000
quota = {{ rpd = 40 }}

[[models]]
name = "dahl-model"

[[models.deployments]]
id = "dahl-leg"
credential = "dahl-cred"
base_url = "https://inference.dahl.global/v1"
upstream_model = "dahl-upstream"
"#,
        fingerprint.display(),
        state.display()
    );
    let out = export_upstream(&config, None, None, "2026-11-26T12:00:00Z");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "dahl export failed: {text}");
    for secret in [
        "example-dahl-fingerprint-secret",
        "dahl-fingerprint",
        "dahl-state",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    let dahl = row(body["rows"].as_array().unwrap(), "dahl-model");
    assert_eq!(dahl["legs"][0]["credentialId"], "dahl-cred");
    assert_eq!(dahl["legs"][0]["provider"], "openai_compat");
    assert_eq!(dahl["quotaWindows"][0]["scope"], "credential");
    assert_eq!(dahl["quotaWindows"][0]["max"], 40);
}

/// `llmux doctor` reads the config inventory (no secrets) and the production
/// request log, and reports one row per [provider, credential_scope,
/// billing_mode, model] with 24h 200 counts, the last error class and a
/// serving status. It never calls a model.
#[test]
fn doctor_reports_serving_status_and_fails_on_zero_200_or_billed_contradiction() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[credentials]]
id = "ok-cred"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_DOCTOR_TEST_OK"

[[credentials]]
id = "err-cred"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_DOCTOR_TEST_ERR"

[[credentials]]
id = "morph-cred"
kind = "api_key"
provider = "morph"
key = "env:LLMUX_DOCTOR_TEST_MORPH"

[[models]]
name = "ok-model"

[[models.deployments]]
id = "ok-leg"
credential = "ok-cred"
base_url = "https://example.com/v1"
upstream_model = "ok-upstream"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "err-model"

[[models.deployments]]
id = "err-leg"
credential = "err-cred"
base_url = "https://example.com/v1"
upstream_model = "err-upstream"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "uncapped-model"

[[models.deployments]]
id = "uncapped-leg"
credential = "ok-cred"
base_url = "https://example.com/v1"
upstream_model = "uncapped-upstream"
billing = "free"

[[models]]
name = "morph-model"

[[models.deployments]]
id = "morph-leg"
credential = "morph-cred"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-ultra"
billing = "billed"
"#,
    )
    .unwrap();
    let now = 1_800_000_000_000u64;
    let log = dir.path().join("requests.jsonl");
    std::fs::write(
        &log,
        format!(
            concat!(
                "{{\"ts_ms\":{now},\"request_id\":\"r1\",\"model\":\"ok-model\",\"deployment\":\"ok-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{{\"deployment\":\"ok-leg\",\"provider\":\"openai_compat\",\"outcome\":\"routed\",\"status\":200}}],\"latency_ms\":10,\"outcome\":\"routed\"}}\n",
                "{{\"ts_ms\":{now},\"request_id\":\"r2\",\"model\":\"err-model\",\"deployment\":\"err-leg\",\"provider\":\"openai_compat\",\"attempts\":1,\"legs\":[{{\"deployment\":\"err-leg\",\"provider\":\"openai_compat\",\"outcome\":\"auth\",\"status\":401,\"error_detail\":\"invalid_auth\"}}],\"latency_ms\":10,\"outcome\":\"error\",\"error_kind\":\"auth\"}}\n",
                "{{\"ts_ms\":{old},\"request_id\":\"r3\",\"model\":\"morph-model\",\"deployment\":\"morph-leg\",\"provider\":\"morph\",\"attempts\":1,\"legs\":[{{\"deployment\":\"morph-leg\",\"provider\":\"morph\",\"outcome\":\"routed\",\"status\":200}}],\"latency_ms\":10,\"outcome\":\"routed\"}}\n",
                "{{\"ts_ms\":{now},\"request_id\":\"r4\",\"model\":\"morph-model\",\"deployment\":\"morph-leg\",\"provider\":\"morph\",\"attempts\":1,\"legs\":[{{\"deployment\":\"morph-leg\",\"provider\":\"morph\",\"outcome\":\"rate_limited\",\"status\":429}}],\"latency_ms\":10,\"outcome\":\"error\",\"error_kind\":\"rate_limited\"}}\n"
            ),
            now = now,
            old = now - 90_000_000
        ),
    )
    .unwrap();
    let out = run(&[
        "doctor",
        "--config",
        config.to_str().unwrap(),
        "--request-log",
        log.to_str().unwrap(),
        "--now",
        "2027-01-15T08:00:00Z",
    ]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "doctor must fail on ZERO_200 rows: {text}"
    );
    assert_eq!(out.status.code(), Some(2), "{text}");
    let body: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(body["source"], "llmux2");
    let rows = body["rows"].as_array().unwrap();
    let row = |id: &str| {
        rows.iter()
            .find(|row| {
                row["deployments"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|v| v == id))
            })
            .unwrap_or_else(|| panic!("no row for {id}: {rows:?}"))
    };
    let ok = row("ok-leg");
    assert_eq!(ok["provider"], "openai_compat");
    assert_eq!(ok["billing_mode"], "free");
    assert_eq!(ok["24h_200_count"], 1);
    assert_eq!(ok["last_error_class"], Value::Null);
    assert_eq!(ok["status"], "SERVING_200");
    let err = row("err-leg");
    assert_eq!(err["24h_200_count"], 0);
    // The leg's detail narrows its class.
    assert_eq!(err["last_error_class"], "invalid_auth");
    assert_eq!(err["status"], "ZERO_200_ERR");
    let morph = row("morph-leg");
    assert_eq!(morph["billing_mode"], "billed");
    assert_eq!(
        morph["24h_200_count"], 0,
        "a 200 older than 24h must not count: {morph}"
    );
    assert_eq!(morph["last_error_class"], "rate_limited");
    // A billed leg with zero 200s is not free supply, so it must not be
    // reported as a free-only contradiction.
    assert_eq!(morph["status"], "ZERO_200_ERR");
    // A free leg that states no allowance is hidden from free-only traffic
    // by the gateway; the doctor says so instead of calling it idle.
    let uncapped = row("uncapped-leg");
    assert_eq!(uncapped["free_only_eligible"], false, "{uncapped}");
    assert_eq!(uncapped["status"], "ZERO_200_BLOCKED_BILLED", "{uncapped}");
    assert_eq!(ok["free_only_eligible"], true, "{ok}");
}

/// One config with a free leg whose credential expires at a known instant,
/// and a request log with two deployments whose errors arrive out of config
/// order.
fn doctor_expiry_fixture(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let config = dir.join("llmux.toml");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[credentials]]
id = "exp-cred"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_DOCTOR_TEST_EXP"

[[models]]
name = "exp-model"

[[models.deployments]]
id = "exp-leg"
credential = "exp-cred"
base_url = "https://example.com/v1"
upstream_model = "exp-upstream"
billing = "free"
expires_at = 2027-01-10T00:00:00Z
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "pair-model"

[[models.deployments]]
id = "pair-a"
credential = "exp-cred"
base_url = "https://example.com/v1"
upstream_model = "pair-upstream"
billing = "billed"

[[models.deployments]]
id = "pair-b"
credential = "exp-cred"
base_url = "https://example.com/v1"
upstream_model = "pair-upstream"
billing = "billed"
"#,
    )
    .unwrap();
    let base = 1_800_000_000_000u64; // 2027-01-15T08:00:00Z
    let log = dir.join("requests.jsonl");
    std::fs::write(
        &log,
        format!(
            concat!(
                "{{\"ts_ms\":{newer},\"request_id\":\"p1\",\"model\":\"pair-model\",\"legs\":[{{\"deployment\":\"pair-a\",\"outcome\":\"server\",\"status\":500}}],\"outcome\":\"error\"}}\n",
                "{{\"ts_ms\":{older},\"request_id\":\"p2\",\"model\":\"pair-model\",\"legs\":[{{\"deployment\":\"pair-b\",\"outcome\":\"auth\",\"status\":401}}],\"outcome\":\"error\"}}\n"
            ),
            newer = base - 1_000,
            older = base - 60_000
        ),
    )
    .unwrap();
    (config, log)
}

#[test]
fn doctor_evaluates_expiry_and_newest_error_at_the_requested_now() {
    let dir = tempfile::tempdir().unwrap();
    let (config, log) = doctor_expiry_fixture(dir.path());
    let out = run(&[
        "doctor",
        "--config",
        config.to_str().unwrap(),
        "--request-log",
        log.to_str().unwrap(),
        "--now",
        "2027-01-15T08:00:00Z",
    ]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Both rows are unhealthy at the requested now (one hidden by expiry,
    // one failing), so the doctor exits with its documented 2, not 0.
    assert_eq!(out.status.code(), Some(2), "{text}");
    let body: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let rows = body["rows"].as_array().unwrap();
    let row = |id: &str| {
        rows.iter()
            .find(|row| {
                row["deployments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == id)
            })
            .unwrap_or_else(|| panic!("no row for {id}: {rows:?}"))
    };
    // 2027-01-10 is before the requested now: the leg is hidden supply.
    let exp = row("exp-leg");
    assert_eq!(exp["free_only_eligible"], false, "{exp}");
    assert_eq!(exp["status"], "ZERO_200_BLOCKED_BILLED", "{exp}");
    // The newer error wins regardless of config order.
    assert_eq!(row("pair-a")["last_error_class"], "server");

    // The same config before the expiry is eligible.
    let out = run(&[
        "doctor",
        "--config",
        config.to_str().unwrap(),
        "--request-log",
        log.to_str().unwrap(),
        "--now",
        "2027-01-05T08:00:00Z",
    ]);
    let body: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let rows = body["rows"].as_array().unwrap();
    let exp = rows
        .iter()
        .find(|row| {
            row["deployments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "exp-leg")
        })
        .unwrap();
    assert_eq!(exp["free_only_eligible"], true, "{exp}");
    assert_eq!(exp["status"], "ZERO_200_IDLE", "{exp}");
}

/// J-extra: a name a free-only key is offered that has no structural free
/// leg is a mismatch between the catalog and the supply. The doctor shows
/// it as its own status and fails; a name no free-only key is offered does
/// not raise the status.
#[test]
fn doctor_flags_advertised_names_with_no_free_leg_and_only_those() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    // The free-only key's catalog is computed from free legs, so a name
    // with only a billed leg is never offered and never flagged.
    let free_only_key = r#"
[[server.key_policies]]
key = "env:LLMUX_DOCTOR_TEST_KEY"
free_only = true
"#;
    let free_leg = |model: &str, leg: &str, upstream: &str| {
        format!(
            r#"[[models]]
name = "{model}"
[[models.deployments]]
id = "{leg}"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{upstream}"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
        )
    };
    let billed_leg = |model: &str, leg: &str| {
        format!(
            r#"[[models]]
name = "{model}"
[[models.deployments]]
id = "{leg}"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{leg}-upstream"
billing = "billed"
"#
        )
    };
    let run = |config_text: &str| {
        std::fs::write(&config, config_text).unwrap();
        let out = run(&["doctor", "--config", config.to_str().unwrap()]);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (
            out.status.code(),
            serde_json::from_str::<Value>(&String::from_utf8_lossy(&out.stdout))
                .unwrap_or_else(|err| panic!("doctor prints a report ({err}): {text}")),
        )
    };

    // A free-only key with no `models` allowlist is offered every name
    // that has a free leg. A billed-only name is not offered, so nothing
    // is flagged, and the only row is the free leg (zero 200s, idle).
    let (code, report) = run(&format!(
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]
{free_only_key}
{}{}"#,
        free_leg("has-free", "has-free-leg", "has-free-upstream"),
        billed_leg("billed-only", "billed-only-leg")
    ));
    assert_eq!(code, Some(2), "the idle free row still fails: {report}");
    assert!(
        !report.to_string().contains("ADVERTISED_NO_FREE_LEG"),
        "{report}"
    );

    // A free-only key with a `models` allowlist that names a model with
    // no free leg advertises it without supply. The doctor names it.
    let (code, report) = run(&format!(
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[server.key_policies]]
key = "env:LLMUX_DOCTOR_TEST_KEY"
models = ["billed-only", "has-free"]
free_only = true

{}
{}"#,
        free_leg("has-free", "allowlist_placeholder", "has-free-upstream")
            .replace("allowlist_placeholder", "has-free-leg"),
        billed_leg("billed-only", "billed-only-leg")
    ));
    assert_eq!(code, Some(2), "{report}");
    let rows = report["rows"].as_array().unwrap();
    let flagged: Vec<&Value> = rows
        .iter()
        .filter(|row| row["status"] == "ADVERTISED_NO_FREE_LEG")
        .collect();
    assert_eq!(flagged.len(), 1, "{rows:?}");
    assert_eq!(flagged[0]["model"], "billed-only", "{flagged:?}");

    // Dropping the name from the allowlist withdraws the advertisement:
    // the status goes away.
    let (code, report) = run(&format!(
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[server.key_policies]]
key = "env:LLMUX_DOCTOR_TEST_KEY"
models = ["has-free"]
free_only = true

{}
{}"#,
        free_leg("has-free", "has-free-leg", "has-free-upstream"),
        billed_leg("billed-only", "billed-only-leg")
    ));
    assert_eq!(code, Some(2), "{report}");
    assert!(
        !report.to_string().contains("ADVERTISED_NO_FREE_LEG"),
        "{report}"
    );
}

/// WO-SUPPLY-REPAIR L/M: a leg registered free whose provider metadata says
/// the model needs a subscription. It was advertised as the only free leg of
/// its model, so free-only requests kept choosing it and skipping.
#[test]
fn doctor_names_a_leg_whose_billing_contradicts_its_provider() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    let leg = |leg: &str, upstream: &str, billing: &str, extra: &str| {
        format!(
            r#"[[models]]
name = "{leg}"
[[models.deployments]]
id = "{leg}"
auth = "none"
provider = "openai_compat"
base_url = "https://apinex.bond/api/public/models"
upstream_model = "{upstream}"
billing = "{billing}"
{extra}
"#
        )
    };
    let allowance = r#"quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }"#;
    std::fs::write(
        &config,
        format!(
            r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

{}
{}
"#,
            leg(
                "gemini-subscription-only",
                "free/gemini-3.1-pro",
                "free",
                allowance
            ),
            leg("hy4-agrees", "free/hy4", "billed", "")
        ),
    )
    .unwrap();
    let out = run(&["doctor", "--config", config.to_str().unwrap()]);
    let report = serde_json::from_str::<Value>(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|err| panic!("doctor prints a report ({err})"));
    let rows = report["rows"].as_array().unwrap();
    let named: Vec<&Value> = rows
        .iter()
        .filter(|row| row["status"] == "BILLING_DISAGREES_WITH_PROVIDER")
        .collect();
    assert_eq!(named.len(), 1, "{rows:?}");
    assert_eq!(named[0]["model"], "gemini-subscription-only");
    assert_eq!(
        named[0]["deployments"],
        serde_json::json!(["gemini-subscription-only"])
    );
    assert_eq!(out.status.code(), Some(2), "{report}");
    // A leg that agrees with the provider keeps its traffic-based status.
    assert!(
        rows.iter()
            .any(|row| row["model"] == "hy4-agrees" && row["status"] == "ZERO_200_IDLE"),
        "{rows:?}"
    );
}

/// A free-only key's `models` list may name a billed-only model through a
/// glob. The server advertises it and has no free leg to serve it, so the
/// doctor names it as it names an exact entry.
#[test]
fn doctor_flags_a_glob_advertised_name_with_no_free_leg() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[server.key_policies]]
key = "env:LLMUX_DOCTOR_TEST_KEY"
models = ["billed-*"]
free_only = true

[[models]]
name = "billed-only"
[[models.deployments]]
id = "billed-only-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "billed-only-upstream"
billing = "billed"
"#,
    )
    .unwrap();
    let out = run(&["doctor", "--config", config.to_str().unwrap()]);
    let report = serde_json::from_str::<Value>(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|err| panic!("doctor prints a report ({err})"));
    let flagged: Vec<&Value> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["status"] == "ADVERTISED_NO_FREE_LEG")
        .collect();
    assert_eq!(flagged.len(), 1, "{report}");
    assert_eq!(flagged[0]["model"], "billed-only", "{flagged:?}");
    assert_eq!(out.status.code(), Some(2), "{report}");
}

/// `billed_allow` is the one way a free-only key may use a billed leg on
/// purpose. The name is then advertised with supply the key can use, so it
/// is not a name with no free leg.
#[test]
fn doctor_does_not_flag_a_name_a_free_only_key_may_bill() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[server.key_policies]]
key = "env:LLMUX_DOCTOR_TEST_KEY"
models = ["billed-only"]
free_only = true
billed_allow = ["billed-only"]

[[models]]
name = "billed-only"
[[models.deployments]]
id = "billed-only-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "billed-only-upstream"
billing = "billed"
"#,
    )
    .unwrap();
    let out = run(&["doctor", "--config", config.to_str().unwrap()]);
    let report = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!report.contains("ADVERTISED_NO_FREE_LEG"), "{report}");
}

/// WO-SUPPLY-REPAIR (2): a credential a person switched off in config is
/// not idle supply and not a runtime park. The doctor names it as switched
/// off by hand, and says whether its legs are free supply, which is what
/// makes them a candidate to switch back on.
#[test]
fn doctor_names_a_leg_a_person_switched_off() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        r#"[server]
client_keys = ["env:LLMUX_DOCTOR_TEST_KEY"]

[[credentials]]
id = "openrouter-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_DOCTOR_TEST_OPENROUTER_KEY"
disabled = true

[[credentials]]
id = "live-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_DOCTOR_TEST_LIVE_KEY"

[[models]]
name = "gemma-4-26b-a4b-it"
[[models.deployments]]
id = "openrouter-gemma-26b"
credential = "openrouter-key"
provider = "openai_compat"
base_url = "https://openrouter.ai/api/v1"
upstream_model = "google/gemma-4-26b-a4b-it:free"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "served-by-live-key"
[[models.deployments]]
id = "live-leg"
credential = "live-key"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "served"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }
"#,
    )
    .unwrap();
    // The credentials' secrets are read from the environment at load; the
    // values are never used, since the doctor opens no connection.
    let out = Command::new(env!("CARGO_BIN_EXE_llmux"))
        .args(["doctor", "--config", config.to_str().unwrap()])
        .env("LLMUX_DOCTOR_TEST_KEY", "client-key")
        .env("LLMUX_DOCTOR_TEST_OPENROUTER_KEY", "not-a-real-key")
        .env("LLMUX_DOCTOR_TEST_LIVE_KEY", "not-a-real-key")
        .output()
        .unwrap();
    let report = serde_json::from_str::<Value>(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|err| {
            panic!(
                "doctor prints a report ({err}); stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let rows = report["rows"].as_array().unwrap();
    let switched_off: Vec<&Value> = rows
        .iter()
        .filter(|row| row["status"] == "MANUALLY_DISABLED")
        .collect();
    assert_eq!(switched_off.len(), 1, "{rows:?}");
    assert_eq!(switched_off[0]["model"], "gemma-4-26b-a4b-it");
    assert_eq!(
        switched_off[0]["deployments"],
        serde_json::json!(["openrouter-gemma-26b"])
    );
    assert_eq!(
        switched_off[0]["credential_scope"], "openrouter-key",
        "the row names what was switched off"
    );
    assert_eq!(
        switched_off[0]["free_only_eligible"], true,
        "the legs are free supply: switching the credential back on is a recovery candidate"
    );
    assert!(
        rows.iter()
            .any(|row| row["model"] == "served-by-live-key" && row["status"] == "ZERO_200_IDLE"),
        "a leg on an enabled credential keeps its traffic status: {rows:?}"
    );
    assert_eq!(out.status.code(), Some(2), "{report}");
}
