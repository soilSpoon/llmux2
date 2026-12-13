//! End-to-end proof for the Experiential bare-flash entitlement guard:
//! the importer writes the runtime leg state, the real server router reads
//! it, and loopback upstream dispatches are counted. The scan-side config
//! uses the reviewed Experiential host so the scanner can recognize the
//! service; the server-side config rewrites only the socket to the loopback
//! fixture, keeping every model, credential, and deployment id unchanged.

use axum::{response::Json, routing::get, routing::post};
use bytes::Bytes;
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use llmux_types::{LegState, LegStateFile, ParkReason};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

const EXPERLABS_HOST_BASE: &str = "https://api.experientiallabs.ai/v1";
const BARE_UPSTREAM: &str = "deepseek-v4.1-flash";
const BARE_MODELS: [(&str, &str); 6] = [
    ("deepseek-v4.1-flash", "deepseek-v4.1-flash-0"),
    ("deepseek-v4.1-flash-fast", "deepseek-v4.1-flash-fast-1"),
    (
        "runcrate-deepseek-v4.1-flash",
        "runcrate-deepseek-v4.1-flash-0",
    ),
    (
        "experlabs/deepseek-v4.1-flash",
        "experlabs-deepseek-v4.1-flash-0",
    ),
    (
        "openai-compatible-chat-experlabs/deepseek-v4.1-flash",
        "openai-compatible-chat-experlabs-deepseek-v4.1-flash-0",
    ),
    (
        "futurelab/deepseek-v4.1-flash",
        "futurealias-deepseek-v4.1-flash-0",
    ),
];

type GuardHttpClient = Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>;

const OTHER_PROVIDER_ROW: &str = r#"[[leg]]
id = "other-provider-free-leg"
state = "active"
observed_at = 2026-12-01T00:00:00Z
"#;

#[derive(Clone, Copy)]
enum CreditsFixtureMode {
    Valid,
    Outage,
    MalformedJson,
    MissingNestedFields,
    UnknownPlanTier,
}

fn credits_body(tier: &str, include_bare_flash: bool) -> String {
    let mut slugs = vec![
        "clef",
        "deepseek-v4.1-flash-1017",
        "gpt-6-luna",
        "jev-latest",
    ];
    if include_bare_flash {
        slugs.push(BARE_UPSTREAM);
    }
    let models: Vec<_> = slugs
        .into_iter()
        .map(|slug| json!({ "slug": slug }))
        .collect();
    json!({
        "data": {
            "plan": {
                "tier": tier,
                "free_core": { "models": models }
            },
            "included_models": [],
            "continue_on_credits": false,
            "total_credits": 1.0,
            "total_usage": 1.003299744
        }
    })
    .to_string()
}

async fn xplabs_dispatch_fixture() -> (
    TestServer,
    Arc<Mutex<bool>>,
    Arc<Mutex<CreditsFixtureMode>>,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
) {
    let entitled = Arc::new(Mutex::new(false));
    let credits_mode = Arc::new(Mutex::new(CreditsFixtureMode::Valid));
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let seen_upstream = Arc::new(Mutex::new(Vec::new()));

    let entitled_for_credits = Arc::clone(&entitled);
    let credits_mode_for_route = Arc::clone(&credits_mode);
    let chat_for_probe = Arc::clone(&chat_calls);
    let seen_for_chat = Arc::clone(&seen_upstream);
    let server = TestServer::start(
        axum::Router::new()
            .route(
                "/models",
                get(|| async { r#"{"promotion":"no current free promotion"}"# }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    r#"{"data":[{"id":"deepseek-v4.1-flash"},{"id":"deepseek-v4.1-flash-1017"},{"id":"gpt-6-luna"}]}"#
                }),
            )
            .route(
                "/api/v1/credits",
                get(move || {
                    let credits_mode = Arc::clone(&credits_mode_for_route);
                    let entitled = Arc::clone(&entitled_for_credits);
                    async move {
                        let mode = *credits_mode.lock().unwrap();
                        let entitled = *entitled.lock().unwrap();
                        let (status, body) = match mode {
                            CreditsFixtureMode::Valid => {
                                (StatusCode::OK, credits_body("free", entitled))
                            }
                            CreditsFixtureMode::Outage => (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error":"synthetic metadata outage"}).to_string(),
                            ),
                            CreditsFixtureMode::MalformedJson => (
                                StatusCode::OK,
                                r#"{"data":{"plan":"#.to_string(),
                            ),
                            CreditsFixtureMode::MissingNestedFields => (
                                StatusCode::OK,
                                json!({
                                    "data": {
                                        "plan": {
                                            "tier": "free",
                                            "free_core": { "models": [{}] }
                                        }
                                    }
                                })
                                .to_string(),
                            ),
                            CreditsFixtureMode::UnknownPlanTier => {
                                (StatusCode::OK, credits_body("enterprise", entitled))
                            }
                        };
                        (status, body)
                    }
                }),
            )
            .route(
                "/api/plan-discounts",
                get(|| async {
                    Json(json!({
                        "models": [
                            {"slug":"deepseek-v4.1-flash","free":0.0,"pro":50.0,"max":75.0,"ultra":100.0},
                            {"slug":"deepseek-v4.1-flash-1017","free":0.0,"pro":100.0,"max":100.0,"ultra":100.0},
                            {"slug":"gpt-6-luna","free":100.0,"pro":100.0,"max":100.0,"ultra":100.0}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let chat_calls = Arc::clone(&chat_for_probe);
                    let seen_upstream = Arc::clone(&seen_for_chat);
                    async move {
                        chat_calls.fetch_add(1, Ordering::SeqCst);
                        let model = body["model"].as_str().unwrap_or("").to_owned();
                        seen_upstream.lock().unwrap().push(model.clone());
                        Json(json!({
                            "id":"ok",
                            "object":"chat.completion",
                            "model":model,
                            "choices":[{"index":0,"message":{"role":"assistant","content":"served"},"finish_reason":"stop"}]
                        }))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    (server, entitled, credits_mode, chat_calls, seen_upstream)
}

fn bare_model_config(
    base_url: &str,
    provider_keyref: &str,
    free_client_keyref: &str,
    general_client_keyref: &str,
    admin_keyref: &str,
    leg_state_path: &std::path::Path,
    request_log: &std::path::Path,
) -> String {
    let mut models = String::new();
    for (priority, (name, id)) in BARE_MODELS.iter().enumerate() {
        models.push_str(&format!(
            r#"
[[models]]
name = "{name}"
[[models.deployments]]
id = "{id}"
credential = "xp-key"
base_url = "{base_url}"
upstream_model = "{BARE_UPSTREAM}"
priority = {priority}
billing = "free"
"#
        ));
    }
    format!(
        r#"
[server]
client_keys = ["{free_client_keyref}", "{general_client_keyref}"]
dashboard_key = "{admin_keyref}"
leg_state_path = "{}"
leg_state_poll_interval_secs = 0
request_log = "{}"

[[server.key_policies]]
key = "{free_client_keyref}"
free_only = true

[[credentials]]
id = "xp-key"
kind = "api_key"
provider = "openai_compat"
key = "{provider_keyref}"
{models}

[[models]]
name = "deepseek-v4.1-flash-1017"
[[models.deployments]]
id = "deepseek-v4.1-flash-1017-0"
credential = "xp-key"
base_url = "{base_url}"
upstream_model = "deepseek-v4.1-flash-1017"
priority = 0
billing = "free"

[[models]]
name = "gpt-6-luna"
[[models.deployments]]
id = "gpt-6-luna-0"
credential = "xp-key"
base_url = "{base_url}"
upstream_model = "gpt-6-luna"
priority = 0
billing = "free"

[[models]]
name = "other-host-deepseek-v4.1-flash"
[[models.deployments]]
id = "other-host-deepseek-v4.1-flash-0"
credential = "xp-key"
base_url = "https://xplabs-copy.invalid/v1"
upstream_model = "{BARE_UPSTREAM}"
priority = 0
billing = "free"
"#,
        leg_state_path.display(),
        request_log.display(),
    )
}

struct GuardLayout {
    _dir: tempfile::TempDir,
    scan_key: std::path::PathBuf,
    provider_key: std::path::PathBuf,
    leg_state: std::path::PathBuf,
    scan_config: std::path::PathBuf,
    runtime_config: std::path::PathBuf,
}

fn write_guard_layout(fixture_url: &str) -> GuardLayout {
    let dir = tempfile::tempdir().unwrap();
    let scan_key = dir.path().join("scan-key");
    std::fs::write(&scan_key, "synthetic-xplabs-scan\n").unwrap();
    let provider_key = dir.path().join("provider-key");
    std::fs::write(&provider_key, "synthetic-xplabs-provider\n").unwrap();
    let free_client_key = dir.path().join("free-client-key");
    std::fs::write(&free_client_key, "free-client-key\n").unwrap();
    let general_client_key = dir.path().join("general-client-key");
    std::fs::write(&general_client_key, "general-client-key\n").unwrap();
    let admin_key = dir.path().join("admin-key");
    std::fs::write(&admin_key, "admin-key\n").unwrap();
    let provider_keyref = format!("file:{}", provider_key.display());
    let free_client_keyref = format!("file:{}", free_client_key.display());
    let general_client_keyref = format!("file:{}", general_client_key.display());
    let admin_keyref = format!("file:{}", admin_key.display());
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, OTHER_PROVIDER_ROW).unwrap();
    let request_log = dir.path().join("requests.jsonl");
    let scan_config = dir.path().join("scan-llmux.toml");
    std::fs::write(
        &scan_config,
        bare_model_config(
            EXPERLABS_HOST_BASE,
            &provider_keyref,
            &free_client_keyref,
            &general_client_keyref,
            &admin_keyref,
            &leg_state,
            &request_log,
        ),
    )
    .unwrap();
    let runtime_config = dir.path().join("runtime-llmux.toml");
    std::fs::write(
        &runtime_config,
        bare_model_config(
            &format!("{fixture_url}/v1"),
            &provider_keyref,
            &free_client_keyref,
            &general_client_keyref,
            &admin_keyref,
            &leg_state,
            &request_log,
        ),
    )
    .unwrap();
    GuardLayout {
        _dir: dir,
        scan_key,
        provider_key,
        leg_state,
        scan_config,
        runtime_config,
    }
}

fn metadata_scan_output_for_credential(
    fixture_url: &str,
    scan_key: &std::path::Path,
    leg_state: &std::path::Path,
    scan_config: &std::path::Path,
    scan_credential: Option<&str>,
) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .args(["--scan-free", "experlabs"])
        .arg("--scan-page-url")
        .arg(format!("{fixture_url}/models"))
        .arg("--scan-probe-base")
        .arg(format!("{fixture_url}/v1"))
        .arg("--scan-metadata-only")
        .arg("--scan-key-file")
        .arg(scan_key)
        .arg("--leg-state")
        .arg(leg_state)
        .arg("--scan-config")
        .arg(scan_config);
    if let Some(scan_credential) = scan_credential {
        command.arg("--scan-credential").arg(scan_credential);
    }
    command.output().unwrap()
}

fn metadata_scan_output(
    fixture_url: &str,
    scan_key: &std::path::Path,
    leg_state: &std::path::Path,
    scan_config: &std::path::Path,
) -> std::process::Output {
    metadata_scan_output_for_credential(fixture_url, scan_key, leg_state, scan_config, None)
}

fn run_metadata_scan(
    fixture_url: &str,
    scan_key: &std::path::Path,
    leg_state: &std::path::Path,
    scan_config: &std::path::Path,
) {
    let out = metadata_scan_output(fixture_url, scan_key, leg_state, scan_config);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn call(
    client: &GuardHttpClient,
    method: &str,
    url: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(url)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let response = client
        .request(
            request
                .body(Full::new(Bytes::from(
                    serde_json::to_vec(&body.unwrap_or_else(|| json!({}))).unwrap(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(json!(null)))
}

async fn post_chat(
    client: &GuardHttpClient,
    gateway: &TestServer,
    key: &str,
    model: &str,
) -> (StatusCode, Value) {
    call(
        client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some(key),
        Some(json!({"model":model,"messages":[{"role":"user","content":"hi"}]})),
    )
    .await
}

async fn exercise_bare_models(
    client: &GuardHttpClient,
    gateway: &TestServer,
    keys: &[(&str, &str)],
) -> Vec<(String, String, StatusCode, String)> {
    let mut outcomes = Vec::new();
    for (key_label, key) in keys {
        for (model, _) in BARE_MODELS {
            let (status, body) = post_chat(client, gateway, key, model).await;
            outcomes.push((
                (*model).to_owned(),
                (*key_label).to_owned(),
                status,
                body["error"]["code"].as_str().unwrap_or("none").to_owned(),
            ));
        }
    }
    outcomes
}

fn assert_bare_requests_blocked(outcomes: &[(String, String, StatusCode, String)], label: &str) {
    for (model, key_label, status, code) in outcomes {
        assert_eq!(
            *status,
            StatusCode::TOO_MANY_REQUESTS,
            "{label}: {model} through {key_label} must stop before dispatch"
        );
        assert_eq!(
            code, "rate_limit_exceeded",
            "{label}: {model} through {key_label}"
        );
    }
}

async fn reload_gateway(client: &GuardHttpClient, gateway: &TestServer) {
    let (status, body) = call(
        client,
        "POST",
        &format!("{}/admin/reload", gateway.url()),
        Some("admin-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn listed_model_ids(
    client: &GuardHttpClient,
    gateway: &TestServer,
    key: &str,
) -> Vec<String> {
    let (status, body) = call(
        client,
        "GET",
        &format!("{}/v1/models", gateway.url()),
        Some(key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]
        .as_array()
        .expect("model list")
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

fn assert_scan_rows(leg_state: &std::path::Path, state: LegState, reason: Option<ParkReason>) {
    let file = LegStateFile::load(leg_state).unwrap();
    for (_, id) in BARE_MODELS {
        let row = file
            .leg(id)
            .unwrap_or_else(|| panic!("missing row for {id}"));
        assert_eq!(row.state, state, "{id}: {row:?}");
        assert_eq!(row.reason, reason, "{id}: {row:?}");
    }
    for preserved in ["deepseek-v4.1-flash-1017-0", "gpt-6-luna-0"] {
        assert_ne!(
            file.leg(preserved).map(|row| row.state),
            Some(LegState::Parked),
            "{preserved} must not inherit the bare-flash verdict"
        );
    }
    assert!(
        file.leg("other-host-deepseek-v4.1-flash-0").is_none(),
        "the same upstream spelling on another host must stay outside this scan: {file:?}"
    );
    assert_eq!(
        file.leg("other-provider-free-leg").map(|row| row.state),
        Some(LegState::Active),
        "an unrelated provider row must survive the Experiential verdict: {file:?}"
    );
}

/// The account-level entitlement verdict covers every deployment that sends
/// exact upstream `deepseek-v4.1-flash` on the scanned Experiential host,
/// whatever customer-facing name the deployment has. A newly added alias is
/// represented by `futurelab/deepseek-v4.1-flash`; it is not a hard-coded id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xplabs_bare_flash_guard_blocks_every_same_upstream_alias_end_to_end() {
    let (xplabs, entitled, _credits_mode, chat_calls, seen_upstream) =
        xplabs_dispatch_fixture().await;
    let layout = write_guard_layout(&xplabs.url());
    run_metadata_scan(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    let router = llmux_server::app_with_path(
        RuntimeConfig::load(&layout.runtime_config).unwrap(),
        Some(layout.runtime_config.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let both_keys = [
        ("free", "free-client-key"),
        ("general", "general-client-key"),
    ];

    // (a) Balance recovery: the loopback upstream is already willing to
    // answer 200 with the same key. The park, not the upstream balance,
    // decides whether a request may dispatch.
    chat_calls.store(0, Ordering::SeqCst);
    let outcomes = exercise_bare_models(&client, &gateway, &both_keys).await;
    let balance_recovery_dispatch = chat_calls.load(Ordering::SeqCst);
    assert_eq!(
        balance_recovery_dispatch, 0,
        "(a) balance recovery dispatched bare upstream calls despite the entitlement park; outcomes: {outcomes:?}"
    );
    assert_bare_requests_blocked(&outcomes, "(a) balance recovery");

    // (b) Key regeneration: replace the provider key material and reload.
    // A fresh key that would answer 200 upstream still cannot reopen the
    // account-level unpaid bare-flash legs.
    std::fs::write(&layout.provider_key, "synthetic-xplabs-regenerated\n").unwrap();
    reload_gateway(&client, &gateway).await;
    chat_calls.store(0, Ordering::SeqCst);
    let outcomes = exercise_bare_models(&client, &gateway, &both_keys).await;
    let key_regeneration_dispatch = chat_calls.load(Ordering::SeqCst);
    assert_eq!(
        key_regeneration_dispatch, 0,
        "(b) key regeneration dispatched bare upstream calls despite the entitlement park; outcomes: {outcomes:?}"
    );
    assert_bare_requests_blocked(&outcomes, "(b) key regeneration");

    // `/v1/models` is key-dependent: a free-only key sees only currently
    // usable free supply, while the ordinary catalog still exposes configured
    // spellings even when their free supply is parked. The guard proof for
    // ordinary traffic is therefore the zero-dispatch assertion above, not
    // disappearance from that catalog. Exact 1017 and Luna stay listed and
    // dispatch only their own exact upstream ids.
    let free_listed = listed_model_ids(&client, &gateway, "free-client-key").await;
    for (model, _) in BARE_MODELS {
        assert!(
            !free_listed.iter().any(|id| id == model),
            "free-only still lists guarded bare-flash spelling {model}: {free_listed:?}"
        );
    }
    let general_listed = listed_model_ids(&client, &gateway, "general-client-key").await;
    for (model, _) in BARE_MODELS {
        assert!(
            general_listed.iter().any(|id| id == model),
            concat!(
                "the ordinary catalog no longer exposes the configured spelling {}; ",
                "if that hiding is intentional, update this comparison and keep ",
                "the zero-dispatch assertions: {:?}"
            ),
            model,
            general_listed
        );
    }
    for (key, listed) in [
        ("free-client-key", &free_listed),
        ("general-client-key", &general_listed),
    ] {
        for preserved in ["deepseek-v4.1-flash-1017", "gpt-6-luna"] {
            assert!(
                listed.iter().any(|id| id == preserved),
                "{key} lost preserved model {preserved}: {listed:?}"
            );
        }
    }
    seen_upstream.lock().unwrap().clear();
    chat_calls.store(0, Ordering::SeqCst);
    for model in ["deepseek-v4.1-flash-1017", "gpt-6-luna"] {
        let (status, body) = post_chat(&client, &gateway, "general-client-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    assert_eq!(
        seen_upstream.lock().unwrap().as_slice(),
        ["deepseek-v4.1-flash-1017", "gpt-6-luna"],
        "preserved legs must dispatch only their exact upstream ids"
    );

    // (d) Entitlement returns: the scan's free verdict recovers every
    // structural target, including the future alias, and exact upstream
    // dispatch becomes possible again without any model rewrite.
    *entitled.lock().unwrap() = true;
    run_metadata_scan(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    reload_gateway(&client, &gateway).await;
    assert_scan_rows(&layout.leg_state, LegState::Active, None);
    seen_upstream.lock().unwrap().clear();
    chat_calls.store(0, Ordering::SeqCst);
    for (model, _) in BARE_MODELS {
        let (status, body) = post_chat(&client, &gateway, "general-client-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    for model in ["deepseek-v4.1-flash-1017", "gpt-6-luna"] {
        let (status, body) = post_chat(&client, &gateway, "general-client-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    let mut expected_upstream = vec![BARE_UPSTREAM.to_owned(); BARE_MODELS.len()];
    expected_upstream.push("deepseek-v4.1-flash-1017".to_owned());
    expected_upstream.push("gpt-6-luna".to_owned());
    assert_eq!(
        seen_upstream.lock().unwrap().as_slice(),
        expected_upstream.as_slice(),
        "(d) entitlement recovery must dispatch each spelling only as its exact upstream id"
    );
    assert_eq!(
        chat_calls.load(Ordering::SeqCst),
        expected_upstream.len(),
        "(d) entitlement recovery dispatch count"
    );

    // (e) Entitlement disappears again: every structural target parks again,
    // for free-only and ordinary traffic alike.
    *entitled.lock().unwrap() = false;
    run_metadata_scan(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    reload_gateway(&client, &gateway).await;
    assert_scan_rows(
        &layout.leg_state,
        LegState::Parked,
        Some(ParkReason::PaidNow),
    );
    chat_calls.store(0, Ordering::SeqCst);
    let outcomes = exercise_bare_models(&client, &gateway, &both_keys).await;
    let entitlement_relost_dispatch = chat_calls.load(Ordering::SeqCst);
    assert_eq!(
        entitlement_relost_dispatch, 0,
        "(e) entitlement re-loss dispatched bare upstream calls despite the renewed park; outcomes: {outcomes:?}"
    );
    assert_bare_requests_blocked(&outcomes, "(e) entitlement re-loss");
}

/// A metadata read that cannot establish the bare-flash entitlement fails
/// closed: the scan still exits as a failure for the journal, but first it
/// parks every structural target. A later successful free scan can lift that
/// park; silence never reopens the legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xplabs_metadata_scan_not_established_parks_same_upstream_structurally() {
    let (xplabs, entitled, credits_mode, _chat_calls, _seen_upstream) =
        xplabs_dispatch_fixture().await;
    *credits_mode.lock().unwrap() = CreditsFixtureMode::Outage;
    let layout = write_guard_layout(&xplabs.url());

    let out = metadata_scan_output(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    assert!(
        !out.status.success(),
        "a metadata outage must remain a visible scan failure; stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_scan_rows(
        &layout.leg_state,
        LegState::Parked,
        Some(ParkReason::PaidNow),
    );

    *credits_mode.lock().unwrap() = CreditsFixtureMode::Valid;
    *entitled.lock().unwrap() = true;
    run_metadata_scan(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    assert_scan_rows(&layout.leg_state, LegState::Active, None);

    let missing_key = layout.leg_state.with_file_name("missing-scan-key");
    let out = metadata_scan_output(
        &xplabs.url(),
        &missing_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    assert!(
        !out.status.success(),
        "an unreadable scan key must remain a visible scan failure; stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_scan_rows(
        &layout.leg_state,
        LegState::Parked,
        Some(ParkReason::PaidNow),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xplabs_credits_shape_damage_parks_without_dispatch() {
    let (xplabs, entitled, credits_mode, chat_calls, _seen_upstream) =
        xplabs_dispatch_fixture().await;
    *entitled.lock().unwrap() = true;
    let layout = write_guard_layout(&xplabs.url());
    run_metadata_scan(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    assert_scan_rows(&layout.leg_state, LegState::Active, None);
    let router = llmux_server::app_with_path(
        RuntimeConfig::load(&layout.runtime_config).unwrap(),
        Some(layout.runtime_config.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let both_keys = [
        ("free", "free-client-key"),
        ("general", "general-client-key"),
    ];

    for mode in [
        CreditsFixtureMode::MalformedJson,
        CreditsFixtureMode::MissingNestedFields,
        CreditsFixtureMode::UnknownPlanTier,
    ] {
        *credits_mode.lock().unwrap() = mode;
        let out = metadata_scan_output(
            &xplabs.url(),
            &layout.scan_key,
            &layout.leg_state,
            &layout.scan_config,
        );
        assert!(
            !out.status.success(),
            "a damaged credits shape must remain a visible scan failure; stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_scan_rows(
            &layout.leg_state,
            LegState::Parked,
            Some(ParkReason::PaidNow),
        );
        reload_gateway(&client, &gateway).await;
        chat_calls.store(0, Ordering::SeqCst);
        let outcomes = exercise_bare_models(&client, &gateway, &both_keys).await;
        assert_eq!(
            chat_calls.load(Ordering::SeqCst),
            0,
            "damaged credits metadata dispatched bare upstream calls; outcomes: {outcomes:?}"
        );
        assert_bare_requests_blocked(&outcomes, "damaged credits metadata");

        *credits_mode.lock().unwrap() = CreditsFixtureMode::Valid;
        run_metadata_scan(
            &xplabs.url(),
            &layout.scan_key,
            &layout.leg_state,
            &layout.scan_config,
        );
        assert_scan_rows(&layout.leg_state, LegState::Active, None);
        reload_gateway(&client, &gateway).await;
    }

    assert_eq!(
        chat_calls.load(Ordering::SeqCst),
        0,
        "metadata scans must not become chat-completion probes"
    );
}

/// Entitlement evidence belongs to one Experiential account. Naming
/// `xp-key` must not park or recover the same upstream spelling on
/// `xp-other`; when the account is ambiguous and no credential is named,
/// the scan is an operator error and closes every structural target because
/// none of the accounts has positive free evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xplabs_entitlement_verdict_stays_inside_the_scanned_credential() {
    let (xplabs, _entitled, _credits_mode, _chat_calls, _seen_upstream) =
        xplabs_dispatch_fixture().await;
    let layout = write_guard_layout(&xplabs.url());
    let other_key = layout.leg_state.with_file_name("other-provider-key");
    std::fs::write(&other_key, "synthetic-xplabs-other\n").unwrap();
    let mut scan_text = std::fs::read_to_string(&layout.scan_config).unwrap();
    let future_deployment = concat!(
        "id = \"futurealias-deepseek-v4.1-flash-0\"\n",
        "credential = \"xp-key\""
    );
    assert!(scan_text.contains(future_deployment));
    scan_text = scan_text.replacen(
        future_deployment,
        concat!(
            "id = \"futurealias-deepseek-v4.1-flash-0\"\n",
            "credential = \"xp-other\""
        ),
        1,
    );
    let other_credential = format!(
        "\n[[credentials]]\nid = \"xp-other\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\n",
        other_key.display()
    );
    scan_text = scan_text.replacen("\n[[models]]", &(other_credential + "\n[[models]]"), 1);
    std::fs::write(&layout.scan_config, scan_text).unwrap();

    let out = metadata_scan_output_for_credential(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
        Some("xp-key"),
    );
    assert!(
        out.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let file = LegStateFile::load(&layout.leg_state).unwrap();
    for (_, id) in BARE_MODELS.iter().take(BARE_MODELS.len() - 1) {
        assert_eq!(
            file.leg(id).map(|row| row.state),
            Some(LegState::Parked),
            "{id} uses the scanned credential"
        );
    }
    assert!(
        file.leg("futurealias-deepseek-v4.1-flash-0").is_none(),
        "the other account must not inherit the scanned verdict: {file:?}"
    );

    let out = metadata_scan_output(
        &xplabs.url(),
        &layout.scan_key,
        &layout.leg_state,
        &layout.scan_config,
    );
    assert!(
        !out.status.success(),
        "an ambiguous account must remain a visible scan failure; stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_scan_rows(
        &layout.leg_state,
        LegState::Parked,
        Some(ParkReason::PaidNow),
    );
}
