use axum::{
    http::StatusCode,
    response::Json,
    routing::{get, post},
    Router,
};
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use tokio::net::TcpSocket;

fn write_config(dir: &Path, deployments: &str) -> std::path::PathBuf {
    let client_key = dir.join("client.key");
    let upstream_key = dir.join("upstream.key");
    fs::write(&client_key, "synthetic-client-key").unwrap();
    fs::write(&upstream_key, "synthetic-upstream-key").unwrap();
    let config = dir.join("llmux.toml");
    fs::write(
        &config,
        format!(
            r#"[server]
client_keys = ["file:{}"]

[[credentials]]
id = "upstream"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[models]]
name = "canonical"

{}
"#,
            client_key.display(),
            upstream_key.display(),
            deployments
        ),
    )
    .unwrap();
    config
}

fn run_verify(config: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .arg("--verify-free")
        .arg(config)
        .args(extra)
        .output()
        .unwrap()
}

fn verify(config: &Path) -> std::process::Output {
    run_verify(config, &[])
}

fn verify_with_active_probe(config: &Path) -> std::process::Output {
    run_verify(config, &["--verify-free-probe-budget", "16"])
}

fn report_of(out: std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        !stdout.contains("synthetic-upstream-key") && !stdout.contains("second-upstream-key"),
        "report leaked an upstream credential: {stdout}"
    );
    serde_json::from_str(&stdout).unwrap()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn log_line(ts_ms: u64, leg: &str, outcome: &str, status: Option<u16>, class: &str) -> String {
    let mut attempt = json!({"deployment": leg, "provider": "openai_compat", "outcome": outcome});
    if let Some(status) = status {
        attempt["status"] = json!(status);
    }
    json!({
        "ts_ms": ts_ms,
        "request_id": format!("req-{leg}-{ts_ms}"),
        "model": "canonical",
        "client_key": "fingerprint",
        "traffic_class": class,
        "image_count": 0,
        "attempts": 1,
        "legs": [attempt],
        "latency_ms": 5,
        "outcome": if outcome == "routed" { "routed" } else { "error" },
    })
    .to_string()
}

/// Mark when the config took effect; the verifier ignores older records.
fn backdate(config: &Path, ms: u64) {
    fs::File::options()
        .write(true)
        .open(config)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms))
        .unwrap();
}

type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// Loopback upstream that records every request as `METHOD path model` and
/// answers chat with zero cost and the catalog with `listed`.
fn counting_upstream(listed: &'static [&'static str]) -> (Router, Seen) {
    let seen: Seen = Default::default();
    let chat_seen = seen.clone();
    let models_seen = seen.clone();
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: Json<Value>| {
                let seen = chat_seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(format!("chat {}", body["model"].as_str().unwrap()));
                    Json(json!({"usage": {"cost": 0.0}}))
                }
            }),
        )
        .route(
            "/v1/models",
            get(move || {
                let seen = models_seen.clone();
                async move {
                    seen.lock().unwrap().push("models".to_string());
                    Json(json!({"data": listed.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()}))
                }
            }),
        );
    (router, seen)
}

fn row<'a>(report: &'a Value, leg: &str) -> &'a Value {
    report["legs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["leg_id"] == leg)
        .unwrap_or_else(|| panic!("missing row for {leg}: {report}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_classifies_cost_quota_and_extension() {
    let probed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = probed.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Json<Value>| {
            let seen = seen.clone();
            async move {
                let model = body["model"].as_str().unwrap().to_string();
                seen.lock().unwrap().push(model.clone());
                match model.as_str() {
                    "cost-positive" => (
                        StatusCode::OK,
                        Json(json!({"usage": {"cost": 0.01}})),
                    ),
                    "capped" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error": {"type": "insufficient_quota", "message": "quota exhausted"}})),
                    ),
                    "extended" | "still-free" => (
                        StatusCode::OK,
                        Json(json!({"usage": {"cost": 0.0}})),
                    ),
                    _ => (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": {"message": "model_not_allowed"}})),
                    ),
                }
            }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "cost-positive"
credential = "upstream"
base_url = "{base}"
upstream_model = "cost-positive"
billing = "free"

[[models.deployments]]
id = "capped"
credential = "upstream"
base_url = "{base}"
upstream_model = "capped"
billing = "free"

[[models.deployments]]
id = "extended"
credential = "upstream"
base_url = "{base}"
upstream_model = "extended"
billing = "free"
expires_at = 2020-01-01T00:00:00Z

[[models.deployments]]
id = "still-free"
credential = "upstream"
base_url = "{base}"
upstream_model = "still-free"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let out = verify_with_active_probe(&config);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        !stdout.contains("synthetic-upstream-key"),
        "report leaked the upstream credential: {stdout}"
    );
    let report: Value = serde_json::from_str(&stdout).unwrap();

    assert_eq!(
        row(&report, "cost-positive")["classification"],
        "promo_ended"
    );
    assert_eq!(row(&report, "cost-positive")["tombstone_candidate"], true);
    assert_eq!(row(&report, "cost-positive")["cost"].as_f64(), Some(0.01));
    assert_eq!(row(&report, "capped")["classification"], "quota_drained");
    assert_eq!(row(&report, "capped")["tombstone_candidate"], false);
    assert_eq!(row(&report, "extended")["classification"], "promo_extended");
    assert_eq!(row(&report, "extended")["tombstone_candidate"], false);
    assert_eq!(row(&report, "still-free")["classification"], "still_free");
    for leg in ["cost-positive", "capped", "extended", "still-free"] {
        assert_eq!(row(&report, leg)["probed"], true, "{leg} must be probed");
        assert!(
            row(&report, leg)["probed_at"].is_string(),
            "{leg} must carry probe time"
        );
    }
    let mut seen = probed.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        ["capped", "cost-positive", "extended", "still-free"].map(str::to_string)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_uses_free_metadata_before_spending_a_probe() {
    let chat_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = chat_calls.clone();
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(body["model"].as_str().unwrap().to_string());
                    Json(json!({"usage": {"cost": 0.0}}))
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": "listed"}]})) }),
        );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "missing-from-catalog"
credential = "upstream"
base_url = "{base}"
upstream_model = "missing"
billing = "free"

[[models.deployments]]
id = "listed-in-catalog"
credential = "upstream"
base_url = "{base}"
upstream_model = "listed"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let out = verify(&config);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let missing = row(&report, "missing-from-catalog");
    assert_eq!(missing["classification"], "promo_ended");
    assert_eq!(missing["tombstone_candidate"], true);
    assert_eq!(missing["probed"], false);
    assert_eq!(missing["evidence_source"], "free_metadata");
    assert_eq!(missing["error_class"], "model_absent_from_catalog");
    let listed = row(&report, "listed-in-catalog");
    assert_eq!(listed["classification"], "unknown");
    assert_eq!(listed["tombstone_candidate"], false);
    assert_eq!(listed["probed"], false);
    assert_eq!(listed["evidence_source"], "free_metadata");
    assert!(
        listed["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("does not prove servability")),
        "listed metadata must stay honest about servability: {listed}"
    );
    assert!(
        chat_calls.lock().unwrap().is_empty(),
        "metadata evidence must not spend a chat probe: {:?}",
        chat_calls.lock().unwrap()
    );
}

#[test]
fn verify_free_never_probes_a_provider_with_unknown_billing_policy() {
    let deployments = r#"[[models.deployments]]
id = "freemodel-claude"
credential = "upstream"
base_url = "https://freemodel.in/v1"
upstream_model = "claude-haiku-5.5"
billing = "free"
"#;
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), deployments);

    let out = verify_with_active_probe(&config);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("synthetic-upstream-key"));
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let row = row(&report, "freemodel-claude");
    assert_eq!(row["classification"], "unknown");
    assert_eq!(row["probed"], false);
    assert_eq!(row["tombstone_candidate"], false);
    assert!(
        row["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("probe policy unknown")),
        "unknown-policy row must say why no probe ran: {row}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_reads_passive_buyer_evidence_before_any_upstream_call() {
    let (router, seen) = counting_upstream(&[
        "passive-ok",
        "passive-capped",
        "probe-only",
        "stale",
        "pre-config",
        "pre-expiry",
    ]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let now = now_ms();
    let expired_at = time::OffsetDateTime::from_unix_timestamp((now / 1000) as i64 - 30 * 60)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let mut deployments = String::new();
    for leg in [
        "passive-ok",
        "passive-capped",
        "probe-only",
        "stale",
        "pre-config",
        "pre-expiry",
    ] {
        deployments.push_str(&format!(
            "[[models.deployments]]\nid = \"{leg}\"\ncredential = \"upstream\"\nbase_url = \"{base}\"\nupstream_model = \"{leg}\"\nbilling = \"free\"\n"
        ));
        if leg == "pre-expiry" {
            deployments.push_str(&format!("expires_at = {expired_at}\n"));
        }
        deployments.push('\n');
    }
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);
    // The config took effect 100 minutes ago; earlier records may describe
    // whatever an older import mapped these leg ids to.
    backdate(&config, now - 100 * 60_000);
    let log = dir.path().join("requests.jsonl");
    fs::write(
        &log,
        [
            log_line(
                now - 120_000,
                "passive-capped",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            log_line(
                now - 60_000,
                "passive-ok",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            log_line(
                now - 30_000,
                "passive-capped",
                "rate_limited",
                Some(429),
                "ci_buyer_shaped",
            ),
            // Synthetic probes spend quota but are not buyer evidence.
            log_line(
                now - 10_000,
                "probe-only",
                "routed",
                Some(200),
                "synthetic_probe",
            ),
            // Older than the passive window: says nothing about today.
            log_line(
                now - 3 * 24 * 3_600_000,
                "stale",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            // Before the current config: the id may have named other capacity.
            log_line(
                now - 110 * 60_000,
                "pre-config",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            // Before the promo expired: says nothing about after expiry.
            log_line(
                now - 50 * 60_000,
                "pre-expiry",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            "not json".to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    let report = report_of(run_verify(
        &config,
        &[
            "--verify-free-request-log",
            log.to_str().unwrap(),
            "--verify-free-probe-budget",
            "16",
        ],
    ));

    let ok = row(&report, "passive-ok");
    assert_eq!(ok["classification"], "still_free");
    assert_eq!(ok["evidence_source"], "passive_buyer");
    assert_eq!(ok["probed"], false);
    assert!(ok["observed_at"].is_string(), "{ok}");
    let capped = row(&report, "passive-capped");
    assert_eq!(capped["classification"], "quota_drained");
    assert_eq!(capped["evidence_source"], "passive_buyer");
    assert_eq!(capped["tombstone_candidate"], false);
    assert_eq!(capped["error_class"], "rate_limited");
    assert_eq!(capped["http_status"], 429);
    for leg in ["probe-only", "stale", "pre-config", "pre-expiry"] {
        assert_ne!(
            row(&report, leg)["evidence_source"],
            "passive_buyer",
            "{leg}"
        );
    }
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert!(
        !seen.iter().any(|call| call.contains("passive-")),
        "passive evidence must not spend an upstream request: {seen:?}"
    );
    assert!(seen.contains(&"chat probe-only".to_string()), "{seen:?}");
    assert!(seen.contains(&"chat stale".to_string()), "{seen:?}");
    assert!(seen.contains(&"chat pre-config".to_string()), "{seen:?}");
    assert_eq!(
        row(&report, "pre-expiry")["classification"],
        "promo_extended"
    );
}

/// The 24h passive window on its own: the config predates both records, so
/// only the record's age decides whether buyer traffic still counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_ignores_buyer_evidence_older_than_the_passive_window() {
    let (router, seen) = counting_upstream(&[]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let mut deployments = String::new();
    for leg in ["inside-window", "outside-window"] {
        deployments.push_str(&format!(
            "[[models.deployments]]\nid = \"{leg}\"\ncredential = \"upstream\"\nbase_url = \"{base}\"\nupstream_model = \"{leg}\"\nbilling = \"free\"\n\n"
        ));
    }
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);
    let now = now_ms();
    let hour = 3_600_000;
    backdate(&config, now - 3 * 24 * hour);
    let log = dir.path().join("requests.jsonl");
    fs::write(
        &log,
        [
            log_line(
                now - 23 * hour,
                "inside-window",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
            log_line(
                now - 25 * hour,
                "outside-window",
                "routed",
                Some(200),
                "ci_buyer_shaped",
            ),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    let report = report_of(run_verify(
        &config,
        &["--verify-free-request-log", log.to_str().unwrap()],
    ));

    let inside = row(&report, "inside-window");
    assert_eq!(inside["evidence_source"], "passive_buyer");
    assert_eq!(inside["classification"], "still_free");
    let outside = row(&report, "outside-window");
    assert_ne!(outside["evidence_source"], "passive_buyer", "{outside}");
    assert_ne!(outside["classification"], "still_free", "{outside}");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("chat")),
        "default budget must not probe"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_judges_each_exact_capacity_ref_once() {
    let (router, seen) = counting_upstream(&["shared"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let dir = tempfile::tempdir().unwrap();
    let second_key = dir.path().join("second.key");
    fs::write(&second_key, "second-upstream-key").unwrap();
    let deployments = format!(
        r#"[[models.deployments]]
id = "alias-a"
credential = "upstream"
base_url = "{base}"
upstream_model = "shared"
billing = "free"

[[models.deployments]]
id = "alias-b"
credential = "upstream"
base_url = "{base}/"
upstream_model = "shared"
billing = "free"

[[models.deployments]]
id = "other-account"
credential = "second"
base_url = "{base}"
upstream_model = "shared"
billing = "free"

[[credentials]]
id = "second"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"
"#,
        second_key.display()
    );
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    let a = row(&report, "alias-a");
    let b = row(&report, "alias-b");
    let other = row(&report, "other-account");
    assert_eq!(a["capacity_ref"], b["capacity_ref"]);
    assert_ne!(a["capacity_ref"], other["capacity_ref"]);
    assert_eq!(a["capacity_ref"]["upstream_model"], "shared");
    assert_eq!(a["capacity_ref"]["credential_scope"], "upstream");
    assert_eq!(other["capacity_ref"]["credential_scope"], "second");
    assert!(a["capacity_ref"]["base_url_host"].is_string());
    for leg in [a, b, other] {
        assert_eq!(leg["classification"], "still_free", "{leg}");
    }
    let chats = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("chat"))
        .count();
    assert_eq!(chats, 2, "one probe per exact capacity ref, not per row");
}

/// Regression linkage for the 2026-12-09 production 404 audit. The fixture
/// uses the four exposed canonical model ids and the nine deployment ids from
/// the regenerated config. Every production leg points at
/// `ai-gateway.kilo.ai`; active probes still use loopback because real hosts
/// are not probe-safe. `kilo-anonymous` appears here the way production
/// represents it: `auth = "none"` plus the shared quota pool, not a credential
/// id. A 404 tombstones only the exact host/upstream-model/credential-scope
/// capacity for publication while leaving the config rows — the recovery
/// source — in place; 429, 5xx and no traffic never become tombstones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_links_the_kilo_404_regression_to_exact_capacity_refs() {
    let flint = "recursive/flint-v1.0:free";
    let ling = "inclusionai/ling-3.2-flash:free";
    let split = "credential-split";
    let flint_model = "openrouter/recursive/flint-v1.0:free";
    let kilo_ling_model = "kilo/inclusionai/ling-3.2-flash:free";
    let compat_ling_model = "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c/inclusionai/ling-3.2-flash:free";
    let openrouter_ling_model = "openrouter/inclusionai/ling-3.2-flash:free";
    let seen: Seen = Default::default();
    let chat_seen = seen.clone();
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap, body: Json<Value>| {
                let seen = chat_seen.clone();
                async move {
                    let model = body["model"].as_str().unwrap().to_string();
                    seen.lock().unwrap().push(model.clone());
                    let model = model.as_str();
                    let authorization = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("");
                    match model {
                        m if m == flint || m == ling => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"message": "model does not exist"}})),
                        ),
                        m if m == split && authorization == "Bearer second-upstream-key" => {
                            (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}})))
                        }
                        m if m == split => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"message": "credential cannot use model"}})),
                        ),
                        "quota-parked" => (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"error": {"message": "quota exhausted"}})),
                        ),
                        "server-parked" => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": {"message": "billing service unavailable"}})),
                        ),
                        _ => (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}}))),
                    }
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({"data": [
                    {"id": "recursive/flint-v1.0:free"},
                    {"id": "inclusionai/ling-3.2-flash:free"},
                    {"id": "credential-split"},
                    {"id": "quota-parked"},
                    {"id": "server-parked"},
                    {"id": "no-traffic"}
                ]}))
            }),
        );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());

    // The same upstream model and credential on another host is another
    // capacity: a 404 on the first host must not tombstone this control.
    let alive_seen: Seen = Default::default();
    let alive_chat_seen = alive_seen.clone();
    let alive_router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Json<Value>| {
            let seen = alive_chat_seen.clone();
            async move {
                let model = body["model"].as_str().unwrap().to_string();
                seen.lock().unwrap().push(model);
                (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}})))
            }
        }),
    );
    let alive_server = TestServer::start(alive_router).await.unwrap();
    let alive_base = format!("{}/v1", alive_server.url());

    let dir = tempfile::tempdir().unwrap();
    let client_key = dir.path().join("client.key");
    let upstream_key = dir.path().join("upstream.key");
    let second_key = dir.path().join("second.key");
    fs::write(&client_key, "synthetic-client-key").unwrap();
    fs::write(&upstream_key, "synthetic-upstream-key").unwrap();
    fs::write(&second_key, "second-upstream-key").unwrap();

    let deployment = |base: &str, id: &str, upstream: &str, auth: &str, priority: u8| {
        if auth == "none" {
            format!(
                "[[models.deployments]]\nauth = \"none\"\nprovider = \"openai_compat\"\nbase_url = \"{base}\"\nupstream_model = \"{upstream}\"\nbilling = \"free\"\nid = \"{id}\"\npriority = {priority}\nshared_quota = \"kilo-anonymous\"\n\n"
            )
        } else {
            format!(
                "[[models.deployments]]\ncredential = \"{auth}\"\nbase_url = \"{base}\"\nupstream_model = \"{upstream}\"\nbilling = \"free\"\nid = \"{id}\"\npriority = {priority}\n\n"
            )
        }
    };
    let mut models = String::new();
    let mut model = |name: &str, deployments: String| {
        models.push_str(&format!("[[models]]\nname = \"{name}\"\n\n{deployments}"));
    };

    model(
        flint_model,
        [
            deployment(
                &base,
                "openrouter-recursive-flint-v1.0-free-0",
                flint,
                "none",
                0,
            ),
            deployment(
                &base,
                "openrouter-recursive-flint-v1.0-free-1",
                flint,
                "kilo-external",
                1,
            ),
        ]
        .concat(),
    );
    model(
        kilo_ling_model,
        [
            deployment(
                &base,
                "kilo-inclusionai-ling-3.2-flash-free-0",
                ling,
                "none",
                0,
            ),
            deployment(
                &base,
                "kilo-inclusionai-ling-3.2-flash-free-1",
                ling,
                "kilo-external",
                1,
            ),
        ]
        .concat(),
    );
    model(
        compat_ling_model,
        [
            deployment(&base, "kilo-inclusionai-ling-3-2-flash-free", ling, "kilo-key", 0),
            deployment(
                &base,
                "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-0",
                ling,
                "none",
                0,
            ),
            deployment(
                &base,
                "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-1",
                ling,
                "kilo-external",
                1,
            ),
        ]
        .concat(),
    );
    model(
        openrouter_ling_model,
        [
            deployment(
                &base,
                "openrouter-inclusionai-ling-3.2-flash-free-0",
                ling,
                "none",
                0,
            ),
            deployment(
                &base,
                "openrouter-inclusionai-ling-3.2-flash-free-1",
                ling,
                "kilo-external",
                1,
            ),
        ]
        .concat(),
    );
    model(
        "capacity-controls",
        [
            deployment(&base, "quota-parked", "quota-parked", "upstream", 0),
            deployment(&base, "server-parked", "server-parked", "upstream", 0),
            deployment(&base, "no-traffic", "no-traffic", "upstream", 0),
            deployment(
                &alive_base,
                "other-host-same-capacity-shape",
                ling,
                "kilo-external",
                0,
            ),
            deployment(&base, "split-anonymous", split, "none", 0),
            deployment(&base, "split-external", split, "kilo-external", 1),
            deployment(&base, "split-key", split, "kilo-key", 2),
        ]
        .concat(),
    );

    let config = dir.path().join("llmux.toml");
    fs::write(
        &config,
        format!(
            "[server]\nclient_keys = [\"file:{}\"]\n\n[[credentials]]\nid = \"upstream\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\n\n[[credentials]]\nid = \"kilo-external\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\n\n[[credentials]]\nid = \"kilo-key\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\n\n[[shared_quotas]]\nname = \"kilo-anonymous\"\nrpm = 3\n\n{}",
            client_key.display(),
            upstream_key.display(),
            upstream_key.display(),
            second_key.display(),
            models
        ),
    )
    .unwrap();
    let config_before = fs::read(&config).unwrap();

    let report = report_of(run_verify(&config, &["--verify-free-probe-budget", "16"]));

    let nine = [
        "openrouter-recursive-flint-v1.0-free-0",
        "openrouter-recursive-flint-v1.0-free-1",
        "kilo-inclusionai-ling-3.2-flash-free-0",
        "kilo-inclusionai-ling-3.2-flash-free-1",
        "kilo-inclusionai-ling-3-2-flash-free",
        "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-0",
        "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-1",
        "openrouter-inclusionai-ling-3.2-flash-free-0",
        "openrouter-inclusionai-ling-3.2-flash-free-1",
    ];
    for id in nine {
        let row = row(&report, id);
        assert_eq!(row["classification"], "promo_ended", "{row}");
        assert_eq!(row["tombstone_candidate"], true, "{row}");
    }
    assert_eq!(
        row(&report, "openrouter-recursive-flint-v1.0-free-0")["canonical_model"],
        flint_model
    );
    assert_eq!(
        row(&report, "kilo-inclusionai-ling-3.2-flash-free-0")["canonical_model"],
        kilo_ling_model
    );
    assert_eq!(
        row(&report, "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-0")["canonical_model"],
        compat_ling_model
    );
    assert_eq!(
        row(&report, "openrouter-inclusionai-ling-3.2-flash-free-0")["canonical_model"],
        openrouter_ling_model
    );
    assert_eq!(
        row(&report, "openrouter-recursive-flint-v1.0-free-0")["capacity_ref"]["upstream_model"],
        flint
    );
    assert_eq!(
        row(&report, "openrouter-recursive-flint-v1.0-free-0")["capacity_ref"]["credential_scope"],
        "anonymous"
    );
    assert_eq!(
        row(&report, "openrouter-recursive-flint-v1.0-free-1")["capacity_ref"]["credential_scope"],
        "kilo-external"
    );

    let ling_external =
        row(&report, "kilo-inclusionai-ling-3.2-flash-free-1")["capacity_ref"].clone();
    assert_eq!(
        row(&report, "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-1")["capacity_ref"],
        ling_external
    );
    assert_eq!(
        row(&report, "openrouter-inclusionai-ling-3.2-flash-free-1")["capacity_ref"],
        ling_external
    );
    let ling_anonymous =
        row(&report, "kilo-inclusionai-ling-3.2-flash-free-0")["capacity_ref"].clone();
    assert_eq!(
        row(&report, "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-0")["capacity_ref"],
        ling_anonymous
    );
    assert_eq!(
        row(&report, "openrouter-inclusionai-ling-3.2-flash-free-0")["capacity_ref"],
        ling_anonymous
    );
    let ling_key = row(&report, "kilo-inclusionai-ling-3-2-flash-free")["capacity_ref"].clone();
    assert_ne!(ling_key, ling_external);
    assert_ne!(ling_key, ling_anonymous);
    assert_ne!(ling_external, ling_anonymous);

    // Host is part of the exact capacity. The second loopback still serves
    // the same upstream model to the same credential id, so it remains free
    // and unpublished-removal evidence never crosses the host boundary.
    let other_host = row(&report, "other-host-same-capacity-shape");
    assert_eq!(other_host["classification"], "still_free", "{other_host}");
    assert_eq!(other_host["tombstone_candidate"], false, "{other_host}");
    assert_ne!(other_host["capacity_ref"], ling_external);
    assert_ne!(
        other_host["capacity_ref"]["base_url_host"],
        row(&report, "kilo-inclusionai-ling-3.2-flash-free-1")["capacity_ref"]["base_url_host"]
    );

    // Credential scope is part of the exact capacity too: on the control
    // model the key remains free while the anonymous and external scopes 404.
    assert_eq!(row(&report, "split-anonymous")["tombstone_candidate"], true);
    assert_eq!(row(&report, "split-external")["tombstone_candidate"], true);
    assert_eq!(row(&report, "split-key")["classification"], "still_free");
    assert_eq!(row(&report, "split-key")["tombstone_candidate"], false);
    assert_ne!(
        row(&report, "split-anonymous")["capacity_ref"],
        row(&report, "split-external")["capacity_ref"]
    );
    assert_ne!(
        row(&report, "split-key")["capacity_ref"],
        row(&report, "split-external")["capacity_ref"]
    );

    assert_eq!(
        row(&report, "quota-parked")["classification"],
        "quota_drained"
    );
    assert_eq!(row(&report, "quota-parked")["tombstone_candidate"], false);
    assert_eq!(row(&report, "server-parked")["classification"], "unknown");
    assert_eq!(row(&report, "server-parked")["error_class"], "server_error");
    assert_eq!(row(&report, "server-parked")["tombstone_candidate"], false);

    // Exact capacity refs are probed once, not once per publication alias:
    // two flint scopes, three ling scopes on the dead host plus the live-host
    // control, three credential-split scopes, and the two transient controls.
    let chats = seen.lock().unwrap().clone();
    assert_eq!(
        chats.iter().filter(|model| model.as_str() == flint).count(),
        2
    );
    assert_eq!(
        chats.iter().filter(|model| model.as_str() == ling).count(),
        3
    );
    assert_eq!(
        chats.iter().filter(|model| model.as_str() == split).count(),
        3
    );
    assert_eq!(
        chats
            .iter()
            .filter(|model| model.as_str() == "quota-parked")
            .count(),
        1
    );
    assert_eq!(
        chats
            .iter()
            .filter(|model| model.as_str() == "server-parked")
            .count(),
        1
    );
    assert_eq!(
        alive_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|model| model.as_str() == ling)
            .count(),
        1
    );

    // A row with no buyer traffic and no probe budget is still only
    // unknown/parked capacity, never removal evidence.
    let chats_before_default = seen.lock().unwrap().len();
    let default_report = report_of(verify(&config));
    assert_eq!(seen.lock().unwrap().len(), chats_before_default);
    let no_traffic = row(&default_report, "no-traffic");
    assert_eq!(no_traffic["classification"], "unknown", "{no_traffic}");
    assert_eq!(no_traffic["probed"], false, "{no_traffic}");
    assert_eq!(no_traffic["tombstone_candidate"], false, "{no_traffic}");

    assert_eq!(
        fs::read(&config).unwrap(),
        config_before,
        "a tombstone suppresses publication; it does not delete the recovery source"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_probe_budget_caps_chat_requests_per_run() {
    let (router, seen) = counting_upstream(&["one", "two", "three"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let mut deployments = String::new();
    for leg in ["one", "two", "three"] {
        deployments.push_str(&format!(
            "[[models.deployments]]\nid = \"{leg}\"\ncredential = \"upstream\"\nbase_url = \"{base}\"\nupstream_model = \"{leg}\"\nbilling = \"free\"\n\n"
        ));
    }
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let default_report = report_of(verify(&config));
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("chat")),
        "default verification must not spend a chat probe"
    );
    for leg in ["one", "two", "three"] {
        assert_eq!(row(&default_report, leg)["probed"], false);
    }

    let report = report_of(run_verify(&config, &["--verify-free-probe-budget", "1"]));
    let probed: Vec<_> = ["one", "two", "three"]
        .into_iter()
        .filter(|leg| row(&report, leg)["probed"] == true)
        .collect();
    assert_eq!(probed.len(), 1, "{report}");
    let skipped = ["one", "two", "three"]
        .into_iter()
        .find(|leg| row(&report, leg)["probed"] == false)
        .unwrap();
    assert_eq!(row(&report, skipped)["classification"], "unknown");
    assert!(
        row(&report, skipped)["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("probe budget exhausted")),
        "{report}"
    );
    let chats = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("chat"))
        .count();
    assert_eq!(chats, 1);

    let zero = run_verify(&config, &["--verify-free-probe-budget", "zero"]);
    assert!(!zero.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_never_touches_billed_or_unmarked_deployments() {
    let (router, seen) = counting_upstream(&["free-model", "billed-model", "unmarked-model"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "explicit-free"
credential = "upstream"
base_url = "{base}"
upstream_model = "free-model"
billing = "free"

[[models.deployments]]
id = "explicit-billed"
credential = "upstream"
base_url = "{base}"
upstream_model = "billed-model"
billing = "billed"

[[models.deployments]]
id = "unmarked"
credential = "upstream"
base_url = "{base}"
upstream_model = "unmarked-model"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    let legs: Vec<_> = report["legs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["leg_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(legs, ["explicit-free"]);
    let seen = seen.lock().unwrap().clone();
    assert!(
        !seen
            .iter()
            .any(|call| call.contains("billed-model") || call.contains("unmarked-model")),
        "billed or unmarked deployments must never be probed: {seen:?}"
    );
    assert!(seen.contains(&"chat free-model".to_string()), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_parks_non_429_cooldown_even_with_billing_words() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({"error": {"type": "cooldown", "message": "billing cooldown active, retry later"}})),
            )
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "cooling"
credential = "upstream"
base_url = "{base}"
upstream_model = "cooling"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    let cooling = row(&report, "cooling");
    assert_eq!(cooling["classification"], "quota_drained");
    assert_eq!(cooling["tombstone_candidate"], false);
    assert_eq!(cooling["error_class"], "cooldown");
    assert_eq!(cooling["http_status"], 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_sends_deployment_headers_like_the_gateway() {
    let seen: Seen = Default::default();
    let chat_seen = seen.clone();
    let models_seen = seen.clone();
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap| {
                let seen = chat_seen.clone();
                async move {
                    let org = headers
                        .get("x-org")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("missing")
                        .to_string();
                    seen.lock().unwrap().push(format!("chat {org}"));
                    if org == "org-1" {
                        (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}})))
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"message": "model_not_allowed"}})),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/models",
            get(move |headers: axum::http::HeaderMap| {
                let seen = models_seen.clone();
                async move {
                    let org = headers
                        .get("x-org")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("missing")
                        .to_string();
                    seen.lock().unwrap().push(format!("models {org}"));
                    Json(json!({"data": [{"id": "org-scoped"}]}))
                }
            }),
        );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "org-scoped"
credential = "upstream"
base_url = "{base}"
upstream_model = "org-scoped"
billing = "free"
headers = {{ "x-org" = "org-1" }}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    assert_eq!(row(&report, "org-scoped")["classification"], "still_free");
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, ["chat org-1", "models org-1"]);
    assert!(
        !report.to_string().contains("org-1"),
        "headers are not reported"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_skips_wildcard_deployments_without_upstream_calls() {
    let (router, seen) = counting_upstream(&[]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "named-billed"
credential = "upstream"
base_url = "{base}"
upstream_model = "named"

[[models]]
name = "*"

[[models.deployments]]
id = "catch-all"
credential = "upstream"
base_url = "{base}"
upstream_model = "*"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    let row = row(&report, "catch-all");
    assert_eq!(row["classification"], "unknown");
    assert_eq!(row["tombstone_candidate"], false);
    assert_eq!(row["probed"], false);
    assert!(
        row["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("wildcard")),
        "{row}"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn verify_free_rejects_a_missing_request_log_instead_of_assuming_no_traffic() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(
        dir.path(),
        r#"[[models.deployments]]
id = "free"
credential = "upstream"
base_url = "https://freemodel.in/v1"
upstream_model = "free"
billing = "free"
"#,
    );
    let missing = dir.path().join("absent.jsonl");

    let out = run_verify(
        &config,
        &["--verify-free-request-log", missing.to_str().unwrap()],
    );

    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--verify-free-request-log"));
}

fn refused_loopback_base() -> (String, TcpSocket) {
    // Binding without listening reserves the port but refuses connections.
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    (
        format!("http://{}/v1", socket.local_addr().unwrap()),
        socket,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_keeps_inconclusive_metadata_unknown_and_untombstoned() {
    let router = Router::new()
        .route("/bad-json/v1/models", get(|| async { "not json" }))
        .route(
            "/not-list/v1/models",
            get(|| async { Json(json!({"data": {"id": "m"}})) }),
        )
        .route(
            "/meta-500/v1/models",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
    let server = TestServer::start(router).await.unwrap();
    let url = server.url();
    let (down, _reservation) = refused_loopback_base();
    let deployments = format!(
        r#"[[models.deployments]]
id = "bad-json"
credential = "upstream"
base_url = "{url}/bad-json/v1"
upstream_model = "m"
billing = "free"

[[models.deployments]]
id = "not-list"
credential = "upstream"
base_url = "{url}/not-list/v1"
upstream_model = "m"
billing = "free"

[[models.deployments]]
id = "meta-500"
credential = "upstream"
base_url = "{url}/meta-500/v1"
upstream_model = "m"
billing = "free"

[[models.deployments]]
id = "meta-down"
credential = "upstream"
base_url = "{down}"
upstream_model = "m"
billing = "free"

[[models.deployments]]
id = "experiential"
credential = "upstream"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "some-model:free"
billing = "free"

[[models.deployments]]
id = "opencode-anon"
auth = "none"
provider = "opencode"
base_url = "{url}/v1"
upstream_model = "m"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify(&config));

    let expect = [
        ("bad-json", Some("metadata_malformed")),
        ("not-list", Some("metadata_malformed")),
        ("meta-500", Some("metadata_http_error")),
        ("meta-down", Some("metadata_transport_error")),
        ("experiential", Some("metadata_policy_unavailable")),
        ("opencode-anon", None),
    ];
    for (leg, error_class) in expect {
        let row = row(&report, leg);
        assert_eq!(row["classification"], "unknown", "{row}");
        assert_eq!(row["tombstone_candidate"], false, "{row}");
        assert_eq!(row["probed"], false, "{row}");
        assert_eq!(row["error_class"].as_str(), error_class, "{row}");
        assert!(row["reason"].is_string(), "{row}");
    }
    assert_eq!(row(&report, "meta-500")["http_status"], 500);
    assert_eq!(
        row(&report, "opencode-anon")["capacity_ref"]["credential_scope"],
        "anonymous"
    );
    assert!(row(&report, "opencode-anon")["reason"]
        .as_str()
        .unwrap()
        .contains("does not use the OpenAI chat-completions bearer probe"));
    assert!(row(&report, "experiential")["reason"]
        .as_str()
        .unwrap()
        .contains("active probe not authorized"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_classifies_every_probe_answer_without_tombstoning_transients() {
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(|body: Json<Value>| async move {
                let error = |status: StatusCode, message: &str| {
                    (status, Json(json!({"error": {"message": message}})))
                };
                match body["model"].as_str().unwrap() {
                    "no-cost" => (StatusCode::OK, Json(json!({"choices": []}))),
                    "server-error" => {
                        error(StatusCode::INTERNAL_SERVER_ERROR, "upstream overloaded")
                    }
                    "credits" => error(StatusCode::BAD_REQUEST, "insufficient_credits"),
                    "balance" => error(StatusCode::BAD_REQUEST, "insufficient balance"),
                    "billing" => error(StatusCode::BAD_REQUEST, "billing account disabled"),
                    "payment" => error(StatusCode::PAYMENT_REQUIRED, "pay up"),
                    "not-granted" => error(StatusCode::FORBIDDEN, "model_not_granted"),
                    "gone" => error(StatusCode::BAD_REQUEST, "model does not exist"),
                    "billing-outage" => error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "billing service unavailable",
                    ),
                    "anon-free" => (StatusCode::OK, Json(json!({"usage": {"cost": 0}}))),
                    _ => (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}}))),
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({"data": [
                    {"id": "no-cost"}, {"id": "server-error"}, {"id": "credits"},
                    {"id": "balance"}, {"id": "billing"}, {"id": "payment"},
                    {"id": "not-granted"}, {"id": "gone"}, {"id": "anon-free"},
                    {"id": "passive-quota"}, {"id": "passive-5xx"},
                    {"id": "billing-outage"}
                ]}))
            }),
        );
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let (down, _reservation) = refused_loopback_base();
    let mut deployments = String::new();
    for leg in [
        "no-cost",
        "server-error",
        "credits",
        "balance",
        "billing",
        "payment",
        "not-granted",
        "gone",
        "billing-outage",
        "passive-quota",
        "passive-5xx",
    ] {
        deployments.push_str(&format!(
            "[[models.deployments]]\nid = \"{leg}\"\ncredential = \"upstream\"\nbase_url = \"{base}\"\nupstream_model = \"{leg}\"\nbilling = \"free\"\n\n"
        ));
    }
    deployments.push_str(&format!(
        "[[models.deployments]]\nid = \"anon-free\"\nauth = \"none\"\nprovider = \"openai_compat\"\nbase_url = \"{base}\"\nupstream_model = \"anon-free\"\nbilling = \"free\"\n\n\
         [[models.deployments]]\nid = \"probe-down\"\ncredential = \"upstream\"\nbase_url = \"{down}\"\nupstream_model = \"probe-down\"\nbilling = \"free\"\n"
    ));
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);
    let now = now_ms();
    backdate(&config, now - 60_000);
    let log = dir.path().join("requests.jsonl");
    fs::write(
        &log,
        [
            log_line(
                now - 1_000,
                "passive-quota",
                "quota_exhausted",
                None,
                "ci_buyer_shaped",
            ),
            log_line(
                now - 1_000,
                "passive-5xx",
                "server_error",
                Some(502),
                "ci_buyer_shaped",
            ),
            json!({"legs": [{"deployment": "no-cost", "outcome": "routed"}]}).to_string(),
            json!({"ts_ms": now, "outcome": "routed"}).to_string(),
        ]
        .join("\n"),
    )
    .unwrap();

    let report = report_of(run_verify(
        &config,
        &[
            "--verify-free-request-log",
            log.to_str().unwrap(),
            "--verify-free-probe-budget",
            "32",
        ],
    ));

    let expect = [
        ("no-cost", "unknown", Some("missing_usage_cost")),
        ("server-error", "unknown", Some("server_error")),
        ("billing-outage", "unknown", Some("server_error")),
        ("probe-down", "unknown", Some("transport_error")),
        ("credits", "promo_ended", Some("insufficient_credits")),
        ("balance", "promo_ended", Some("insufficient_balance")),
        ("billing", "promo_ended", Some("billing_error")),
        ("payment", "promo_ended", Some("payment_required")),
        ("not-granted", "promo_ended", Some("model_not_granted")),
        ("gone", "promo_ended", Some("model_unavailable")),
        ("passive-quota", "quota_drained", Some("quota_exhausted")),
        ("passive-5xx", "still_free", None),
        ("anon-free", "still_free", None),
    ];
    for (leg, classification, error_class) in expect {
        let row = row(&report, leg);
        assert_eq!(row["classification"], classification, "{row}");
        assert_eq!(
            row["tombstone_candidate"],
            classification == "promo_ended",
            "{row}"
        );
        assert_eq!(row["error_class"].as_str(), error_class, "{row}");
    }
    assert_eq!(
        row(&report, "passive-quota")["evidence_source"],
        "passive_buyer"
    );
    assert_eq!(
        row(&report, "passive-5xx")["evidence_source"],
        "active_probe"
    );
    assert_eq!(row(&report, "no-cost")["evidence_source"], "active_probe");
    assert!(row(&report, "no-cost")["reason"]
        .as_str()
        .unwrap()
        .contains("probe inconclusive"));
}

/// A free leg whose offer end is unknown must say so in the report rather
/// than print a date; the run stays a success because nothing is wrong.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_reports_unknown_free_until_when_metadata_has_no_date() {
    let (router, _seen) = counting_upstream(&["free-model"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "free-unknown-end"
credential = "upstream"
base_url = "{base}"
upstream_model = "free-model"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let report = report_of(verify_with_active_probe(&config));

    let row = row(&report, "free-unknown-end");
    assert_eq!(row["free_until"], Value::Null, "{row}");
    assert_eq!(row["free_until_source"], Value::Null, "{row}");
    assert_eq!(row["free_status"], "unknown", "{row}");
}

/// A free leg still enabled after the end its own metadata announced is a
/// contradiction the operator must see: a named status and a non-zero exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_exits_non_zero_on_free_expired_still_active() {
    let (router, _seen) = counting_upstream(&["free-model"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "free-lapsed"
credential = "upstream"
base_url = "{base}"
upstream_model = "free-model"
billing = "free"
free_until = 2020-01-01T00:00:00Z
free_until_source = "kilo:expiration_date"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);

    let out = verify_with_active_probe(&config);

    assert!(
        !out.status.success(),
        "a lapsed free offer that is still active must fail the run: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = row(&report, "free-lapsed");
    assert_eq!(row["free_status"], "free_expired_still_active", "{row}");
}

/// The free-limit ledger table: `[[ledger]]` rows of the leg state file
/// appear in the report with used/cap/reset, and a ledger past 90% whose
/// leg is still active fails `--verify-free`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_fails_when_a_ledger_is_past_ninety_percent_with_an_active_leg() {
    let (router, seen) = counting_upstream(&["free-model"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "free-leg"
credential = "upstream"
base_url = "{base}"
upstream_model = "free-model"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);
    // The default state file sits next to the config: 950 of 1,000 tokens.
    let state = config.with_file_name("llmux-leg-state.toml");
    fs::write(
        &state,
        "[[ledger]]\nid = \"upstream\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = 950\n",
    )
    .unwrap();

    let out = verify(&config);
    assert!(
        !out.status.success(),
        "a ledger past 90% with an active leg must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("free-limit ledger past 90%") && stderr.contains("upstream"),
        "{stderr}"
    );
    assert!(!stderr.contains("synthetic-upstream-key"));

    // Park the leg in the state file: the overrun is resolved, exit 0, and
    // the table shows the ledger with no active leg past the line.
    fs::write(
        &state,
        concat!(
            "[[ledger]]\nid = \"upstream\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = 950\n",
            "[[leg]]\nid = \"free-leg\"\nstate = \"parked\"\nreason = \"quota_90\"\nobserved_at = 2026-12-04T00:00:00Z\n",
        ),
    )
    .unwrap();
    let report = report_of(verify(&config));
    let ledger = &report["ledgers"][0];
    assert_eq!(ledger["scope"], "upstream");
    assert_eq!(ledger["used"], 950);
    assert_eq!(ledger["cap"], 1000);
    assert_eq!(ledger["percent"], 95);
    assert_eq!(ledger["past_threshold"], true);
    assert_eq!(ledger["legs"], json!(["free-leg"]));
    assert_eq!(ledger["active_past_threshold"], json!([]));
    assert_eq!(report["ledger_overrun"], false);
    assert_eq!(report["ledger_error"], json!(null));

    // Under the line: no overrun either.
    fs::write(
        &state,
        "[[ledger]]\nid = \"upstream\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = 500\n",
    )
    .unwrap();
    let report = report_of(verify(&config));
    assert_eq!(report["ledgers"][0]["percent"], 50);
    assert_eq!(report["ledgers"][0]["past_threshold"], false);
    // The table itself came from the files: the only upstream calls are
    // the doctor's usual `GET /v1/models` metadata lookups for the free
    // leg, never a chat probe (the run has no probe budget).
    let seen = seen.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|call| call.starts_with("chat ")),
        "the ledger table is read from files, never from a chat probe: {seen:?}"
    );
}

/// A config-disabled leg on an over-run ledger is not an active leg: the
/// config already keeps it out of routing, so the doctor does not fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_does_not_fail_for_a_config_disabled_leg_on_an_overrun_ledger() {
    let (router, _seen) = counting_upstream(&["free-model"]);
    let server = TestServer::start(router).await.unwrap();
    let base = format!("{}/v1", server.url());
    let deployments = format!(
        r#"[[models.deployments]]
id = "free-leg"
credential = "off"
base_url = "{base}"
upstream_model = "free-model"
billing = "free"
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &deployments);
    // Append the disabled credential to the config the helper wrote.
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "\n[[credentials]]\nid = \"off\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\ndisabled = true\n",
        dir.path().join("upstream.key").display()
    ));
    fs::write(&config, text).unwrap();
    let state = config.with_file_name("llmux-leg-state.toml");
    fs::write(
        &state,
        "[[ledger]]\nid = \"off\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = 950\n",
    )
    .unwrap();
    let report = report_of(verify(&config));
    assert_eq!(report["ledgers"][0]["legs"], json!(["free-leg"]));
    assert_eq!(report["ledgers"][0]["active_past_threshold"], json!([]));
    assert_eq!(report["ledger_overrun"], false);
}
