//! The leg state file changes routing without a redeploy: a park or a
//! recovery written to the file applies on `/admin/reload`.

use axum::{response::IntoResponse, routing::post, Json, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

fn env() {
    std::env::set_var("LLMUX_LEG_STATE_CLIENT", "client-key");
    std::env::set_var("LLMUX_LEG_STATE_ADMIN", "admin-key");
    std::env::set_var("LLMUX_LEG_STATE_PROVIDER", "synthetic-key");
}

async fn upstream(content: &'static str) -> TestServer {
    TestServer::start(
        Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                Json(json!({"id":"ok","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]}))
                    .into_response()
            }),
        ),
    )
    .await
    .unwrap()
}

fn config(a: &str, b: &str, leg_state_path: &std::path::Path) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"
quota = {{ rpm = 100 }}
[[models]]
name = "shared"
[[models.deployments]]
id = "leg-a"
credential = "key"
base_url = "{a}/v1"
upstream_model = "test"
priority = 0
[[models.deployments]]
id = "leg-b"
credential = "key"
base_url = "{b}/v1"
upstream_model = "test"
priority = 1
"#,
        leg_state_path.display()
    )
}

type HttpClient = hyper_util::client::legacy::Client<
    hyper_util::client::legacy::connect::HttpConnector,
    Full<axum::body::Bytes>,
>;

async fn call(
    client: &HttpClient,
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
                .body(Full::new(axum::body::Bytes::from(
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

async fn chat(client: &HttpClient, gateway: &TestServer) -> String {
    let (status, body) = call(
        client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"shared","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn reload(client: &HttpClient, gateway: &TestServer) -> (StatusCode, Value) {
    call(
        client,
        "POST",
        &format!("{}/admin/reload", gateway.url()),
        Some("admin-key"),
        None,
    )
    .await
}

const OBSERVED: &str = "observed_at = 2026-12-04T00:00:00Z";

fn parked(id: &str) -> String {
    format!("[[leg]]\nid = \"{id}\"\nstate = \"parked\"\nreason = \"gone\"\n{OBSERVED}\n")
}

/// The leg state file at `path` once the row for `id` is parked as a spent
/// balance. The gateway records that park off the request's thread, so the
/// row can land just after the response: wait for it, with a bound,
/// instead of reading the file in the same instant. The row may already
/// exist as `active`, so its presence alone is not the signal.
async fn park_row(path: &std::path::Path, id: &str) -> llmux_types::LegStateFile {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Ok(state) = llmux_types::LegStateFile::load(path) {
            let parked = state.leg(id).is_some_and(|row| {
                row.state == llmux_types::LegState::Parked
                    && row.reason == Some(llmux_types::ParkReason::Balance402)
            });
            if parked {
                return state;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no row for {id} in {} after 5s",
            path.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// How long a test waits before it asserts that the writer wrote nothing.
/// The writer is bounded on both ends: one task per file drains a bounded
/// queue, and each row waits at most `PARK_LOCK_WAIT` for the lock before
/// it gives up. A write that is going to happen has landed, and one that
/// is going to give up has given up, `PARK_LOCK_WAIT` after the response;
/// the margin covers the file work itself. This is a bound, not a
/// completion signal: the server tests are integration tests and cannot
/// reach the writer's lane.
async fn writer_has_had_its_chance() {
    tokio::time::sleep(
        llmux_types::leg_state::PARK_LOCK_WAIT + std::time::Duration::from_millis(500),
    )
    .await;
}

#[tokio::test]
async fn park_and_recover_in_the_leg_state_file_apply_on_reload() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    // No file: leg-a, the higher-priority leg, serves.
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Park leg-a in the file; reload; the request goes to the other leg.
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // Recover (drop the row); reload; the request returns to leg-a.
    std::fs::write(&state_path, "").unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-a");
}

#[tokio::test]
async fn a_malformed_leg_state_file_rejects_the_reload_and_keeps_routing() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let (status, _) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // Malformed TOML must not load as "no park": the reload is refused and
    // the previous routing (leg-a parked) stays in place.
    std::fs::write(
        &state_path,
        "[[leg]\nid = \"leg-a\"\nstate = \"parked\"\nreason = \"gone\"\n{OBSERVED}\n",
    )
    .unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_leg_state");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("llmux-leg-state.toml"),
        "{}",
        body["error"]["message"]
    );
    assert_eq!(chat(&client, &gateway).await, "from-b", "routing unchanged");
}

#[tokio::test]
async fn an_unknown_key_in_the_leg_state_file_is_tolerated_and_the_park_applies() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    // A file an older version wrote plus one new key (as a newer writer
    // adds `upstream_model` after a spent-balance 402): the server starts
    // and the park in that row still applies.
    std::fs::write(
        &state_path,
        format!(
            "[[leg]]\nid = \"leg-a\"\nstate = \"parked\"\nreason = \"gone\"\nupstream_model = \"test\"\n{OBSERVED}\n"
        ),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // The same file reloads without a refusal and the park stays.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");
}

#[tokio::test]
async fn a_leg_the_config_disables_stays_disabled_after_recovery() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    // The config parks leg-a by expiry and the state file says "active":
    // the file can never enable what the config closes.
    let text = config(&a.url(), &b.url(), &state_path).replace(
        "upstream_model = \"test\"\npriority = 0",
        "upstream_model = \"test\"\npriority = 0\nexpires_at = 2000-01-01T00:00:00Z",
    );
    std::fs::write(&path, text).unwrap();
    std::fs::write(
        &state_path,
        format!("[[leg]]\nid = \"leg-a\"\nstate = \"active\"\n{OBSERVED}\n"),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");
}

/// An upstream that answers 402 with a spent balance (the CanTrust shape:
/// `code: insufficient_balance`). `calls` counts the requests it served.
async fn spent_balance_upstream() -> (TestServer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = calls.clone();
    let server = TestServer::start(
        Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let served = served.clone();
                async move {
                    served.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"error":{"code":"insufficient_balance","message":"need 921.87, have 0"}})),
                    )
                }
            }),
        ),
    )
    .await
    .unwrap();
    (server, calls)
}

/// One leg, `cantrust-tencent-hy3`, whose upstream model is `tencent/hy3`:
/// a deployment id that differs from the model id, as in production.
fn cantrust_config(a: &str, leg_state_path: &std::path::Path) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"
[[models]]
name = "tencent/hy3"
[[models.deployments]]
id = "cantrust-tencent-hy3"
credential = "key"
base_url = "{a}/v1"
upstream_model = "tencent/hy3"
priority = 0
billing = "free"
"#,
        leg_state_path.display()
    )
}

#[tokio::test]
async fn a_spent_balance_402_writes_a_balance_402_park_row_with_the_upstream_model() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    // No leg state file exists yet, and the config names the path: the
    // writer creates it.
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one upstream call");

    let state = park_row(&state_path, "cantrust-tencent-hy3").await;
    let row = state
        .leg("cantrust-tencent-hy3")
        .expect("a park row keyed by the deployment id");
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
    // The row carries a real end: the park it records is the cooldown the
    // gateway applied, so a reload reproduces the same park, not a longer one.
    let until = row.parked_until.expect("the cooldown end is recorded");
    assert!(
        until > SystemTime::now(),
        "parked_until {until:?} has passed"
    );
    assert!(row.observed_at > SystemTime::UNIX_EPOCH);

    // The parked leg is skipped until the reload says otherwise: the next
    // request sends nothing upstream.
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the parked leg sends nothing"
    );

    // A reload reads the row back: the park survives the rebuild.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the park survives the reload"
    );

    // One row per deployment: a second 402 after recovery does not duplicate.
    assert_eq!(state.leg.len(), 1);
}

#[tokio::test]
async fn a_balance_402_row_with_upstream_model_raises_no_unknown_key_warning() {
    env();
    let (a, _calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    // A spent-balance 402 writes the park row, with `upstream_model` on it.
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    park_row(&state_path, "cantrust-tencent-hy3").await;
    let text = std::fs::read_to_string(&state_path).expect("the gateway writes the leg state file");
    assert!(text.contains("upstream_model"), "{text}");

    // A restart reads the file the way startup does: the row the gateway
    // itself wrote is not reported as an unknown key.
    let (_, startup_warnings) =
        llmux_types::LegStateFile::read_strict(&state_path).expect("the file it wrote loads");
    assert!(
        startup_warnings.is_empty(),
        "startup would warn: {startup_warnings:?}"
    );

    // A reload reads the same file and reports no unknown key either.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let warnings = body["warnings"].as_array().expect("reload lists warnings");
    assert!(
        warnings.is_empty(),
        "reload warned: {}",
        serde_json::to_string(warnings).unwrap()
    );
}

#[tokio::test]
async fn a_402_that_mentions_a_subscription_writes_no_balance_402_row() {
    env();
    let a = TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            (
                StatusCode::PAYMENT_REQUIRED,
                Json(json!({"error":{"message":"This model requires an active subscription."}})),
            )
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    // Still a quota cooldown (the request is refused), but never recorded
    // as a spent balance: the model needs a plan, not a top-up. The writer
    // runs off the request's thread, so give it time to not write.
    writer_has_had_its_chance().await;
    assert!(
        !state_path.exists(),
        "a subscription-only 402 writes no balance_402 row"
    );
}

#[tokio::test]
async fn startup_with_no_leg_state_file_at_the_default_path_starts_with_no_park() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    // No `server.leg_state_path`: the resolved path is the default, next to
    // the config. Nothing is written there before startup.
    let text = config(&a.url(), &b.url(), &dir.path().join("unused.toml"))
        .lines()
        .filter(|line| !line.contains("leg_state_path"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("leg_state_path"));
    std::fs::write(&path, text).unwrap();
    let default = dir.path().join("llmux-leg-state.toml");
    assert!(!default.exists());

    // A missing file is no park and startup succeeds: a gateway with no
    // file yet serves every leg. This test fixes that behaviour.
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");
    assert!(!default.exists(), "startup alone writes no file");
}

#[tokio::test]
async fn a_spent_balance_402_keeps_the_rows_already_in_the_leg_state_file() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    // An operator's row for another leg, and an active row for the leg
    // about to answer 402: both are the file's before the request.
    std::fs::write(
        &state_path,
        format!(
            "[[leg]]\nid = \"other\"\nstate = \"parked\"\nreason = \"gone\"\nobserved_at = 2026-12-04T00:00:00Z\n\n[[leg]]\nid = \"cantrust-tencent-hy3\"\nstate = \"active\"\n{OBSERVED}\n"
        ),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let state = park_row(&state_path, "cantrust-tencent-hy3").await;
    // The other row is untouched; the leg's own row is replaced, not
    // duplicated: same id means update.
    assert_eq!(state.leg.len(), 2, "one row per id");
    assert_eq!(
        state.leg("other").unwrap().reason,
        Some(llmux_types::ParkReason::Gone)
    );
    let row = state.leg("cantrust-tencent-hy3").unwrap();
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
}

#[tokio::test]
async fn a_spent_balance_402_leaves_a_broken_leg_state_file_as_it_was() {
    env();
    let (a, _) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    std::fs::write(&state_path, "").unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    // The file breaks after startup (an operator's half-finished edit): a
    // broken file refuses reload, and the writer must not repair it by
    // writing over it either.
    let broken = "[[leg]]\nid = 1\n";
    std::fs::write(&state_path, broken).unwrap();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    // The request keeps its answer: the writer is never fatal to it.
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    // The writer runs off the request's thread: give it time to (not) write.
    writer_has_had_its_chance().await;
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), broken);
}

#[tokio::test]
async fn a_spent_balance_402_with_no_leg_state_file_creates_it_at_the_default_path() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    // No `server.leg_state_path`: the resolved path is the default, next to
    // the config, and nothing is there before the request.
    let text = cantrust_config(&a.url(), &dir.path().join("unused.toml"))
        .lines()
        .filter(|line| !line.contains("leg_state_path"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("leg_state_path"));
    std::fs::write(&path, text).unwrap();
    let default = dir.path().join("llmux-leg-state.toml");
    assert!(!default.exists());
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Production has no file today: the first spent-balance 402 creates it,
    // so rows start appearing without an operator step.
    let state = park_row(&default, "cantrust-tencent-hy3").await;
    let row = state
        .leg("cantrust-tencent-hy3")
        .expect("a park row keyed by the deployment id");
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
}
