//! Startup and reload isolation for dynamic credentials.
//!
//! A credential whose remote sign-in is refused used to abort the whole
//! build (`credential refresh failed`), so one logged-out account took the
//! gateway down at the next restart. A credential the config disables was
//! contacted anyway: `disabled = true` is a routing flag, and the startup
//! source was created before routing ever saw it.

use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// An access token whose JWT `exp` is far enough away that a successful
/// sign-in is not refreshed again immediately.
const AUTOCLAW_ACCESS: &str = "h.eyJleHAiOjE5MDAwMDAwMDB9.s";
const AUTOCLAW_MODEL: &str = "zai_glm-5.3-flash";

#[derive(Default)]
struct Fake {
    /// Token-endpoint hits, split by the refresh token the form named.
    live_tokens: AtomicUsize,
    withheld_tokens: AtomicUsize,
    /// AutoClaw refresh attempts and chat calls the upstream saw.
    autoclaw_refreshes: AtomicUsize,
    autoclaw_chats: AtomicUsize,
    /// Whether the AutoClaw account still accepts its refresh token.
    logged_in: Mutex<bool>,
}

async fn oauth_token(State(fake): State<Arc<Fake>>, body: String) -> Response {
    if body.contains("refresh_token=withheld-refresh") {
        fake.withheld_tokens.fetch_add(1, Ordering::Relaxed);
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    assert!(
        body.contains("refresh_token=live-refresh"),
        "unexpected token form: {body}"
    );
    fake.live_tokens.fetch_add(1, Ordering::Relaxed);
    Json(json!({
        "access_token": "live-access",
        "token_type": "Bearer",
        "expires_in": 3600
    }))
    .into_response()
}

async fn oauth_chat() -> Json<Value> {
    Json(json!({"id": "oauth-answer"}))
}

async fn autoclaw_refresh(State(fake): State<Arc<Fake>>) -> Response {
    fake.autoclaw_refreshes.fetch_add(1, Ordering::Relaxed);
    if *fake.logged_in.lock().unwrap() {
        return (
            StatusCode::OK,
            Json(json!({"code": 0, "data": {
                "access_token": AUTOCLAW_ACCESS,
                "refresh_token": "refresh-1"
            }})),
        )
            .into_response();
    }
    (
        StatusCode::FORBIDDEN,
        Json(json!({"code": 400000, "msg": "User not logged in"})),
    )
        .into_response()
}

async fn autoclaw_chat(State(fake): State<Arc<Fake>>) -> Json<Value> {
    fake.autoclaw_chats.fetch_add(1, Ordering::Relaxed);
    Json(json!({
        "id": "glm-answer",
        "object": "chat.completion",
        "model": AUTOCLAW_MODEL,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
    }))
}

/// One upstream for every fixture: the OAuth token endpoint, the healthy
/// OpenAI-compatible leg, and the AutoClaw refresh and chat endpoints.
async fn upstream(logged_in: bool) -> (TestServer, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    *fake.logged_in.lock().unwrap() = logged_in;
    let router = Router::new()
        .route("/token", post(oauth_token))
        .route("/v1/chat/completions", post(oauth_chat))
        .route("/userapi/v1/refresh", post(autoclaw_refresh))
        .route(
            "/autoclaw-proxy/proxy/autoclaw/chat/completions",
            post(autoclaw_chat),
        )
        .with_state(fake.clone());
    (TestServer::start(router).await.unwrap(), fake)
}

fn write_file(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
}

fn write_autoclaw_state(path: &Path, base: &str) {
    // An empty access token: the saved login is never usable, so the source
    // signs in when it starts, exactly like a restart after a long idle.
    write_file(
        path,
        &json!({
            "api_base_url": base,
            "access_token": "",
            "refresh_token": "refresh-0",
            "device_id": "device-0"
        })
        .to_string(),
    );
}

/// One OAuth credential the config disables, one it does not: both point at
/// the same token endpoint, which refuses the disabled one's refresh token.
fn disabled_credential_config(dir: &Path, base: &str) -> String {
    write_file(&dir.join("client"), "gateway-key");
    write_file(&dir.join("live-refresh"), "live-refresh");
    write_file(&dir.join("withheld-refresh"), "withheld-refresh");
    format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]

[[credentials]]
id = "live"
kind = "oauth"
provider = "openai_compat"
token_url = "{base}/token"
client_id = "client-id"
refresh_token = "file:{dir}/live-refresh"

[[credentials]]
id = "withheld"
kind = "oauth"
provider = "openai_compat"
token_url = "{base}/token"
client_id = "client-id"
refresh_token = "file:{dir}/withheld-refresh"
disabled = true

[[models]]
name = "live-model"
[[models.deployments]]
id = "live-leg"
credential = "live"
base_url = "{base}/v1"
upstream_model = "upstream"

[[models]]
name = "withheld-model"
[[models.deployments]]
id = "withheld-leg"
credential = "withheld"
base_url = "{base}/v1"
upstream_model = "upstream"
"#,
        dir = dir.display(),
        base = base
    )
}

/// A logged-out AutoClaw account next to a healthy static leg.
fn autoclaw_config(dir: &Path, base: &str, state: &Path) -> String {
    write_file(&dir.join("client"), "gateway-key");
    write_file(&dir.join("app-id"), "synthetic-app-id");
    write_file(&dir.join("app-key"), "synthetic-app-key");
    write_file(&dir.join("healthy-key"), "healthy-key");
    format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]

[[credentials]]
id = "autoclaw"
kind = "autoclaw_portal"
provider = "autoclaw"
state_file = "{state}"
app_id = "file:{dir}/app-id"
app_key = "file:{dir}/app-key"

[[credentials]]
id = "healthy"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/healthy-key"

[[models]]
name = "glm"
[[models.deployments]]
id = "glm-autoclaw"
credential = "autoclaw"
base_url = "{base}/autoclaw-proxy/proxy/autoclaw"
upstream_model = "{model}"
headers = {{ x-version = "2.6.1", x-tm = "mac", x-product = "autoclaw", x-auth-appid = "synthetic-app-id", x-lang = "zh-CN", x-channel = "official", x-client-type = "pc", x_trace_id = "autoclaw-desktop" }}
billing = "free"
# A stated allowance keeps the free leg in the higher-priority tier so the
# request reaches it and its auth failure is the thing under test.
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}

[[models]]
name = "healthy-model"
[[models.deployments]]
id = "healthy-leg"
credential = "healthy"
base_url = "{base}/v1"
upstream_model = "vendor-model"
"#,
        dir = dir.display(),
        base = base,
        state = state.display(),
        model = AUTOCLAW_MODEL
    )
}

async fn chat(gateway: &TestServer, model: &str) -> (StatusCode, Bytes) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

/// A config-disabled credential is a routing decision, not a sign-in one:
/// the gateway must not call its token endpoint at load.
#[tokio::test]
async fn a_disabled_dynamic_credential_is_not_contacted_at_startup() {
    let (upstream, fake) = upstream(false).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&disabled_credential_config(dir.path(), &upstream.url())).unwrap(),
        )
        .await
        .expect("a disabled credential must not block startup"),
    )
    .await
    .unwrap();
    assert_eq!(
        fake.withheld_tokens.load(Ordering::Relaxed),
        0,
        "disabled = true must make no remote refresh call"
    );
    assert_eq!(
        fake.live_tokens.load(Ordering::Relaxed),
        1,
        "the enabled credential still signs in at startup"
    );
    let (status, body) = chat(&gateway, "live-model").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let (status, _body) = chat(&gateway, "withheld-model").await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "a disabled credential never serves"
    );
    assert_eq!(
        fake.withheld_tokens.load(Ordering::Relaxed),
        0,
        "no request may sign the disabled credential in either"
    );
    drop(gateway);
}

/// A refused remote sign-in degrades one credential instead of aborting
/// `build`: the gateway starts, the healthy legs serve, and the refused
/// credential's legs fail over without sending an unauthenticated request.
#[tokio::test]
async fn a_refused_dynamic_start_degrades_only_that_credential() {
    let (upstream, fake) = upstream(false).await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    write_autoclaw_state(&state, &upstream.url());
    let text = autoclaw_config(dir.path(), &upstream.url(), &state);
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&text).unwrap())
            .await
            .expect("a refused remote sign-in must not block startup"),
    )
    .await
    .unwrap();
    let (status, body) = chat(&gateway, "healthy-model").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let (status, body) = chat(&gateway, "glm").await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "the degraded credential's only leg is unavailable, not fatal: {body:?}"
    );
    assert_eq!(
        fake.autoclaw_chats.load(Ordering::Relaxed),
        0,
        "a leg with no material must never send an unauthenticated request"
    );
    let (status, body) = chat(&gateway, "healthy-model").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    // The failed start is one attempt and the request joins one more; the
    // background retry waits a second, so at most one can land here.
    let refreshes = fake.autoclaw_refreshes.load(Ordering::Relaxed);
    assert!(
        (2..=4).contains(&refreshes),
        "one start attempt and at most one request-driven attempt, not a retry storm: {refreshes}"
    );
    drop(gateway);
}

/// A value in the state file that no request can use is structural, not a
/// remote refusal: the load stays fail-closed instead of retrying a URL that
/// cannot work.
#[tokio::test]
async fn a_portal_state_with_an_unusable_refresh_url_fails_the_load() {
    let (upstream, fake) = upstream(false).await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    // Plain HTTP to a public name: no request can ever use it.
    write_autoclaw_state(&state, "http://portal.example.invalid");
    let text = autoclaw_config(dir.path(), &upstream.url(), &state);
    let error = match llmux_server::app(RuntimeConfig::parse(&text).unwrap()).await {
        Ok(_) => panic!("an unusable refresh URL must keep the load fail-closed"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("credential is unavailable"),
        "the load must report the structural failure, not a retryable one: {error}"
    );
    assert_eq!(
        fake.autoclaw_refreshes.load(Ordering::Relaxed),
        0,
        "local validation fails before any remote contact"
    );
}

/// The degraded credential is not parked: after the account signs in again,
/// the next request heals it in place, without a reload or an admin action.
#[tokio::test]
async fn a_degraded_credential_serves_again_after_its_login_returns() {
    let (upstream, fake) = upstream(false).await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    write_autoclaw_state(&state, &upstream.url());
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&autoclaw_config(dir.path(), &upstream.url(), &state)).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let (status, _body) = chat(&gateway, "glm").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    *fake.logged_in.lock().unwrap() = true;
    let (status, body) = chat(&gateway, "glm").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a returned login clears the degradation: {body:?}"
    );
    assert_eq!(
        fake.autoclaw_chats.load(Ordering::Relaxed),
        1,
        "exactly one authenticated chat reached the upstream"
    );
    drop(gateway);
}
