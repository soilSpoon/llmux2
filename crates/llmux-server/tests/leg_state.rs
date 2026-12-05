//! The leg state file changes routing without a redeploy: a park or a
//! recovery written to the file applies on `/admin/reload`.

use axum::{response::IntoResponse, routing::post, Json, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};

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
leg_state_poll_interval_secs = 1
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

/// (3a) The runtime leg state file is re-read on its own, on a timer, with
/// no reload and no redeploy: a park or a recovery written by discovery
/// applies within one poll. A poll never rebuilds the executor, so ledger
/// usage counted in memory is kept.
#[tokio::test]
async fn the_leg_state_file_applies_on_its_own_within_one_poll() {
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
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Park leg-a: the next poll applies it, without /admin/reload.
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let mut seen = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-b" {
            break;
        }
    }
    assert_eq!(seen, "from-b", "the park did not apply without a reload");

    // Recover (drop the row): the next poll returns the request to leg-a.
    std::fs::write(&state_path, "").unwrap();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-a" {
            break;
        }
    }
    assert_eq!(
        seen, "from-a",
        "the recovery did not apply without a reload"
    );
}

/// A poll that reads a malformed state file changes nothing: the previous
/// parks stay, and the error is reported, not applied as "no park".
#[tokio::test]
async fn a_malformed_leg_state_file_changes_nothing_on_poll() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");

    std::fs::write(
        &state_path,
        r#"[[leg]]
id = "leg-a"
state = "#,
    )
    .unwrap();
    // Longer than one poll: the bad file must not un-park leg-a.
    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
    assert_eq!(chat(&client, &gateway).await, "from-b", "routing unchanged");
}
