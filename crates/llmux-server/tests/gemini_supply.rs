//! Gemini official-auth supply behavior, measured at loopback upstreams.

use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::Full;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone, Default)]
struct Capture {
    calls: Arc<AtomicUsize>,
    authorizations: Arc<Mutex<Vec<String>>>,
    models: Arc<Mutex<Vec<String>>>,
}

impl Capture {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    fn authorizations(&self) -> Vec<String> {
        self.authorizations.lock().unwrap().clone()
    }

    fn models(&self) -> Vec<String> {
        self.models.lock().unwrap().clone()
    }
}

async fn capture_completion(
    State(capture): State<Capture>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture.calls.fetch_add(1, Ordering::Relaxed);
    capture.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>")
            .to_owned(),
    );
    let request: Value = serde_json::from_slice(&body).unwrap();
    capture
        .models
        .lock()
        .unwrap()
        .push(request["model"].as_str().unwrap().to_owned());
    Json(json!({
        "id": "gemini-completion",
        "object": "chat.completion",
        "choices": [{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
    }))
    .into_response()
}

async fn completion_upstream() -> (TestServer, Capture) {
    let capture = Capture::default();
    let server = TestServer::start(
        Router::new()
            .route("/v1beta/openai/chat/completions", post(capture_completion))
            .with_state(capture.clone()),
    )
    .await
    .unwrap();
    (server, capture)
}

fn write_secret(dir: &tempfile::TempDir, name: &str, value: &str) {
    fs::write(dir.path().join(name), value).unwrap();
}

async fn chat_status(gateway: &str, key: Option<&str>, model: &str) -> StatusCode {
    let mut request = Request::post(format!("{gateway}/v1/chat/completions"));
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let request = request
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "model": model,
                "stream": false,
                "messages": [{"role":"user","content":"hi"}],
            }))
            .unwrap(),
        )))
        .unwrap();
    Client::builder(TokioExecutor::new())
        .build_http::<Full<Bytes>>()
        .request(request)
        .await
        .unwrap()
        .status()
}

fn single_account_config(
    dir: &tempfile::TempDir,
    upstream_url: &str,
    upstream_key_file: &str,
    disabled: bool,
) -> String {
    format!(
        r#"[server]
client_keys = ["file:{}/client"]
[[credentials]]
id = "gemini-a"
kind = "api_key"
provider = "openai_compat"
key = "file:{}/{}"
disabled = {}
[[models]]
name = "gemini-4-carbon"
[[models.deployments]]
id = "gemini-a"
credential = "gemini-a"
base_url = "{}/v1beta/openai"
upstream_model = "gemini-4-carbon"
"#,
        dir.path().display(),
        dir.path().display(),
        upstream_key_file,
        disabled,
        upstream_url,
    )
}

#[tokio::test]
async fn enabled_official_gemini_api_key_route_transmits_exactly_once() {
    let (_upstream, capture) = completion_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    write_secret(&dir, "account-a", "account-a-key");
    let config = single_account_config(&dir, &_upstream.url(), "account-a", false);
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();

    assert_eq!(
        chat_status(&gateway.url(), Some("test-client"), "gemini-4-carbon").await,
        StatusCode::OK
    );
    assert_eq!(capture.calls(), 1);
    assert_eq!(
        capture.authorizations(),
        vec!["Bearer account-a-key".to_owned()]
    );
    assert_eq!(capture.models(), vec!["gemini-4-carbon".to_owned()]);

    let before_unauthenticated = capture.calls();
    for key in [None, Some("wrong-client")] {
        assert_eq!(
            chat_status(&gateway.url(), key, "gemini-4-carbon").await,
            StatusCode::UNAUTHORIZED
        );
    }
    let unauthenticated_delta = capture.calls() - before_unauthenticated;
    assert_eq!(unauthenticated_delta, 0);
    let before_mismatch = capture.calls();
    assert_eq!(
        chat_status(&gateway.url(), Some("test-client"), "gemini-4-neon").await,
        StatusCode::BAD_REQUEST
    );
    let mismatch_delta = capture.calls() - before_mismatch;
    assert_eq!(mismatch_delta, 0);
    eprintln!(
        "evidence enabled_official_transmissions={} unauthenticated_delta={} model_mismatch_delta={}",
        capture.calls(),
        unauthenticated_delta,
        mismatch_delta
    );
}

#[tokio::test]
async fn disabled_gemini_supply_does_not_transmit() {
    let (_upstream, capture) = completion_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    write_secret(&dir, "account-a", "account-a-key");
    let config = single_account_config(&dir, &_upstream.url(), "account-a", true);
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        chat_status(&gateway.url(), Some("test-client"), "gemini-4-carbon").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(capture.calls(), 0);
    eprintln!(
        "evidence disabled_credential_transmissions={}",
        capture.calls()
    );
}

#[tokio::test]
async fn gemini_accounts_use_their_own_targets_and_credentials() {
    let (_upstream_a, capture_a) = completion_upstream().await;
    let (_upstream_b, capture_b) = completion_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    write_secret(&dir, "account-a", "account-a-key");
    write_secret(&dir, "account-b", "account-b-key");
    let config = format!(
        r#"[server]
client_keys = ["file:{}/client"]
[[credentials]]
id = "gemini-a"
kind = "api_key"
provider = "openai_compat"
key = "file:{}/account-a"
[[credentials]]
id = "gemini-b"
kind = "api_key"
provider = "openai_compat"
key = "file:{}/account-b"
[[models]]
name = "gemini-4-carbon"
[[models.deployments]]
id = "gemini-a"
credential = "gemini-a"
base_url = "{}/v1beta/openai"
upstream_model = "gemini-4-carbon"
[[models]]
name = "gemini-4-neon"
[[models.deployments]]
id = "gemini-b"
credential = "gemini-b"
base_url = "{}/v1beta/openai"
upstream_model = "gemini-4-neon"
"#,
        dir.path().display(),
        dir.path().display(),
        dir.path().display(),
        _upstream_a.url(),
        _upstream_b.url(),
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        chat_status(&gateway.url(), Some("test-client"), "gemini-4-carbon").await,
        StatusCode::OK
    );
    assert_eq!(
        chat_status(&gateway.url(), Some("test-client"), "gemini-4-neon").await,
        StatusCode::OK
    );
    assert_eq!(capture_a.calls(), 1);
    assert_eq!(capture_b.calls(), 1);
    assert_eq!(
        capture_a.authorizations(),
        vec!["Bearer account-a-key".to_owned()]
    );
    assert_eq!(
        capture_b.authorizations(),
        vec!["Bearer account-b-key".to_owned()]
    );
    assert_eq!(capture_a.models(), vec!["gemini-4-carbon".to_owned()]);
    assert_eq!(capture_b.models(), vec!["gemini-4-neon".to_owned()]);
    eprintln!(
        "evidence account_a_transmissions={} account_b_transmissions={}",
        capture_a.calls(),
        capture_b.calls()
    );
}

#[tokio::test]
async fn wrong_account_model_binding_is_rejected_before_any_transmission() {
    let (_upstream, capture) = completion_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    write_secret(&dir, "account-a", "account-a-key");
    let config = format!(
        r#"[server]
client_keys = ["file:{}/client"]
[[credentials]]
id = "gemini-a"
kind = "api_key"
provider = "openai_compat"
key = "file:{}/account-a"
allowed_upstream_models = ["gemini-4-carbon"]
[[models]]
name = "gemini-4-neon"
[[models.deployments]]
id = "gemini-a"
credential = "gemini-a"
base_url = "{}/v1beta/openai"
upstream_model = "gemini-4-neon"
"#,
        dir.path().display(),
        dir.path().display(),
        _upstream.url(),
    );
    let error = RuntimeConfig::parse(&config)
        .err()
        .expect("an account allowance mismatch must not load");
    assert!(
        error.to_string().contains("allowed_upstream_models"),
        "{error}"
    );
    assert_eq!(capture.calls(), 0);
    eprintln!(
        "evidence wrong_account_binding_transmissions={}",
        capture.calls()
    );
}

#[derive(Clone, Default)]
struct CloudCapture {
    calls: Arc<AtomicUsize>,
    authorizations: Arc<Mutex<Vec<String>>>,
    user_agents: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn capture_cloud_code(
    State(capture): State<CloudCapture>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture.calls.fetch_add(1, Ordering::Relaxed);
    capture.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>")
            .to_owned(),
    );
    capture.user_agents.lock().unwrap().push(
        headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>")
            .to_owned(),
    );
    capture
        .bodies
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap());
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":1,\"totalTokenCount\":4}}}\r\n\r\n",
    )
        .into_response()
}

#[tokio::test]
async fn gemini_cli_cloud_code_route_regression_transmits_exactly_once() {
    let capture = CloudCapture::default();
    let upstream = TestServer::start(
        Router::new()
            .route(
                "/v1internal:streamGenerateContent",
                post(capture_cloud_code),
            )
            .with_state(capture.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    write_secret(&dir, "cloud", "gemini-cli-token");
    let config = format!(
        r#"[server]
client_keys = ["file:{}/client"]
[[credentials]]
id = "gemini-cli"
kind = "api_key"
provider = "gemini-cli"
key = "file:{}/cloud"
[[models]]
name = "gemini-cli/gemini-4-carbon"
[[models.deployments]]
id = "gemini-cli"
credential = "gemini-cli"
base_url = "{}"
upstream_model = "gemini-4-carbon"
headers = {{ x-llmux-project = "synthetic-project" }}
"#,
        dir.path().display(),
        dir.path().display(),
        upstream.url(),
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        chat_status(
            &gateway.url(),
            Some("test-client"),
            "gemini-cli/gemini-4-carbon",
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(capture.calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        capture.authorizations.lock().unwrap().as_slice(),
        ["Bearer gemini-cli-token".to_owned()]
    );
    let user_agents = capture.user_agents.lock().unwrap();
    assert_eq!(user_agents.len(), 1);
    assert!(
        user_agents[0].starts_with("GeminiCLI/"),
        "unexpected Gemini CLI user agent: {}",
        user_agents[0]
    );
    drop(user_agents);
    let bodies = capture.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["project"], "synthetic-project");
    assert_eq!(body["model"], "gemini-4-carbon");
    assert!(body["request"]["session_id"].is_string());
    assert!(body["request"].get("sessionId").is_none());
    assert!(body.get("userAgent").is_none());
    assert!(body.get("requestType").is_none());
    eprintln!(
        "evidence gemini_cli_cloud_code_transmissions={}",
        capture.calls.load(Ordering::Relaxed)
    );
}

#[tokio::test]
async fn missing_upstream_credential_fails_before_any_transmission() {
    let (_upstream, capture) = completion_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_secret(&dir, "client", "test-client");
    let config = single_account_config(&dir, &_upstream.url(), "missing-account", false);
    assert!(RuntimeConfig::parse(&config).is_err());
    assert_eq!(capture.calls(), 0);
    eprintln!(
        "evidence missing_upstream_credential_transmissions={}",
        capture.calls()
    );
}
