//! An owned subscription is one person's account. Signals that the account
//! itself is at risk stop all traffic to it automatically:
//!
//! - a 403, an account warning in an error body, or a failed token refresh
//!   trips the account until an operator clears its trip file, across
//!   reloads and restarts;
//! - repeated 429s within a day park the whole account for a day, then it
//!   recovers on its own.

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
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::{advance, pause, resume};

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<String>>,
    /// Answers to give before falling back to 200, in order.
    script: Mutex<Vec<(StatusCode, Value)>>,
    token_calls: AtomicUsize,
    /// When set, every token refresh after the first is refused.
    refuse_refresh: AtomicBool,
    /// When set, every token request is refused, the first one included.
    refuse_all: AtomicBool,
    /// Error object the Responses endpoint reports after committing text.
    responses_error: Mutex<Option<Value>>,
    /// Raw HTML page the chat endpoint serves as a firewall-style 403.
    html_403: Mutex<Option<String>>,
}

async fn upstream(State(state): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response {
    state
        .seen
        .lock()
        .unwrap()
        .push(body["model"].as_str().unwrap().to_owned());
    let html = state.html_403.lock().unwrap().take();
    if let Some(html) = html {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/html")],
            html,
        )
            .into_response();
    }
    let scripted = {
        let mut script = state.script.lock().unwrap();
        (!script.is_empty()).then(|| script.remove(0))
    };
    match scripted {
        Some((status, body)) => (status, [(header::RETRY_AFTER, "120")], Json(body)).into_response(),
        None => Json(json!({
            "id":"ok","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        }))
        .into_response(),
    }
}

/// A Responses stream that commits a text delta and then fails with the
/// Codex backend's spent-plan-window code.
async fn responses(State(state): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response {
    state
        .seen
        .lock()
        .unwrap()
        .push(body["model"].as_str().unwrap().to_owned());
    let error = state
        .responses_error
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(
            || json!({"code":"usage_limit_reached","message":"The usage limit has been reached"}),
        );
    let events = [
        json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5.5"}}),
        json!({"type":"response.output_text.delta","delta":"Hello"}),
        json!({"type":"response.failed","response":{"error":error}}),
    ];
    let body: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn token(State(state): State<Arc<Upstream>>) -> Response {
    let call = state.token_calls.fetch_add(1, Ordering::Relaxed);
    if state.refuse_all.load(Ordering::Relaxed)
        || (call > 0 && state.refuse_refresh.load(Ordering::Relaxed))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant","error_description":"refresh token revoked"})),
        )
            .into_response();
    }
    Json(json!({"access_token":"access","token_type":"Bearer","expires_in":3600})).into_response()
}

/// The account's credential: OAuth where a token refresh matters, else a
/// plain key so day-long time jumps never race a token's own expiry timer.
#[derive(Clone, Copy)]
enum Auth {
    Oauth,
    Key,
    /// A key on the Responses API (the Codex backend's wire shape), whose
    /// streams commit before they can fail.
    ResponsesKey,
}

fn config(url: &str, dir: &Path, auth: Auth, extra_guard: &str) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("refresh", "synthetic-refresh"),
        ("admin", "admin-key"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let trip = trip_file(dir);
    let dir = dir.display();
    let credential = match auth {
        Auth::Oauth => format!(
            "kind = \"oauth\"\nprovider = \"openai_compat\"\ntoken_url = \"{url}/token\"\nclient_id = \"public-client\"\nrefresh_token = \"file:{dir}/refresh\""
        ),
        Auth::Key => format!("kind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{dir}/refresh\""),
        Auth::ResponsesKey => format!("kind = \"api_key\"\nprovider = \"openai_responses\"\nkey = \"file:{dir}/refresh\""),
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]
dashboard_key = "file:{dir}/admin"

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true
owned_subscription = true

[[credentials]]
id = "acct"
{credential}

[[subscription_guards]]
credential = "acct"
concurrent = 2
rpm = 60
rph = 600
rpd = 6000
trip_file = "{trip}"
{extra_guard}

[[models]]
name = "gpt-5.5"
[[models.deployments]]
id = "acct-gpt-5.5"
credential = "acct"
base_url = "{url}/v1"
upstream_model = "gpt-5.5"
billing = "owned_subscription"

[[models]]
name = "gpt-6-sol"
[[models.deployments]]
id = "acct-gpt-6-sol"
credential = "acct"
base_url = "{url}/v1"
upstream_model = "gpt-6-sol"
billing = "owned_subscription"
"#,
        trip = trip.display()
    )
}

fn trip_file(dir: &Path) -> PathBuf {
    dir.join("acct.tripped")
}

async fn remote(state: Arc<Upstream>) -> TestServer {
    TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .route("/v1/responses", post(responses))
            .route("/token", post(token))
            .with_state(state),
    )
    .await
    .unwrap()
}

async fn start_gateway(remote: &TestServer, dir: &Path, auth: Auth) -> TestServer {
    let cfg = RuntimeConfig::parse(&config(&remote.url(), dir, auth, "")).unwrap();
    TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap()
}

async fn chat(gateway: &str, key: &str, model: &str) -> StatusCode {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/v1/chat/completions"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":model,"messages":[{"role":"user","content":"hi"}]}).to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let _ = response.into_body().collect().await;
    status
}

fn seen(state: &Upstream) -> usize {
    state.seen.lock().unwrap().len()
}

fn script(state: &Upstream, answers: Vec<(StatusCode, Value)>) {
    *state.script.lock().unwrap() = answers;
}

fn set_responses_error(state: &Upstream, error: Value) {
    *state.responses_error.lock().unwrap() = Some(error);
}

fn serve_html_403(state: &Upstream, html: &str) {
    *state.html_403.lock().unwrap() = Some(html.to_owned());
}

async fn step(secs: u64) {
    pause();
    advance(Duration::from_secs(secs)).await;
    resume();
}

/// After a hard trip neither the ci key nor the owner reaches the account,
/// on any of its models, in this process or the next one.
async fn assert_tripped(
    state: &Arc<Upstream>,
    remote: &TestServer,
    dir: &Path,
    gateway: &str,
    auth: Auth,
) {
    let before = seen(state);
    for (key, model) in [("ci-key", "gpt-6-sol"), ("owner-key", "gpt-5.5")] {
        assert_ne!(chat(gateway, key, model).await, StatusCode::OK);
    }
    assert_eq!(
        seen(state),
        before,
        "a tripped account got upstream traffic"
    );
    let recorded = std::fs::read_to_string(trip_file(dir)).expect("trip file written");
    assert!(recorded.contains("acct"), "{recorded}");
    assert!(!recorded.contains("synthetic-refresh"), "{recorded}");

    // A restart (or a slot swap) builds a fresh gateway from the same
    // config: the trip file keeps the account closed.
    let restarted = start_gateway(remote, dir, auth).await;
    assert_ne!(
        chat(&restarted.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(seen(state), before, "a restart reopened a tripped account");

    // Only the operator reopens it, by removing the trip file.
    std::fs::remove_file(trip_file(dir)).unwrap();
    let cleared = start_gateway(remote, dir, auth).await;
    assert_eq!(
        chat(&cleared.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_forbidden_owned_leg_trips_the_whole_account() {
    let state = Arc::new(Upstream::default());
    script(
        &state,
        vec![(
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"forbidden","type":"invalid_request_error"}}),
        )],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;

    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 1);
    // The marker names the account and a fixed label for the cause.
    let recorded = std::fs::read_to_string(trip_file(dir.path())).unwrap();
    assert!(recorded.contains("\"auth_failure\""), "{recorded}");
    assert_tripped(&state, &remote, dir.path(), &gateway.url(), Auth::Key).await;
}

#[tokio::test]
async fn an_account_warning_in_an_error_body_trips_the_whole_account() {
    for message in [
        "Your account has been deactivated. Contact support.",
        "This request violates our usage policies.",
        "We detected suspicious activity on your account.",
    ] {
        let state = Arc::new(Upstream::default());
        script(
            &state,
            vec![(
                StatusCode::BAD_REQUEST,
                json!({"error":{"message":message,"type":"invalid_request_error"}}),
            )],
        );
        let remote = remote(state.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;

        assert_ne!(
            chat(&gateway.url(), "ci-key", "gpt-5.5").await,
            StatusCode::OK
        );
        assert_tripped(&state, &remote, dir.path(), &gateway.url(), Auth::Key).await;
    }
}

#[tokio::test]
async fn an_ordinary_bad_request_does_not_trip_the_account() {
    let state = Arc::new(Upstream::default());
    script(
        &state,
        vec![(
            StatusCode::BAD_REQUEST,
            json!({"error":{"message":"Unsupported parameter: 'logprobs'","type":"invalid_request_error"}}),
        )],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;

    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(
        chat(&gateway.url(), "ci-key", "gpt-6-sol").await,
        StatusCode::OK
    );
    assert!(!trip_file(dir.path()).exists());
}

#[tokio::test]
async fn an_account_warning_in_a_bare_detail_trips_the_whole_account() {
    // Backends that answer `{"detail": ...}`, an `errors` array, or a bare
    // string speak about the account the same way.
    for body in [
        json!({"detail":"Your account has been suspended."}),
        json!({"errors":[{"message":"Your account has been suspended."}]}),
        json!("This account was banned for unusual activity."),
    ] {
        let state = Arc::new(Upstream::default());
        script(&state, vec![(StatusCode::BAD_REQUEST, body)]);
        let remote = remote(state.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;

        assert_ne!(
            chat(&gateway.url(), "ci-key", "gpt-5.5").await,
            StatusCode::OK
        );
        assert_tripped(&state, &remote, dir.path(), &gateway.url(), Auth::Key).await;
    }
}

#[tokio::test]
async fn a_bad_request_that_echoes_client_text_does_not_trip_the_account() {
    // Upstreams quote a rejected request's own values back. A buyer must not
    // be able to close the owner's account by naming a parameter, a tool or a
    // value after an account warning.
    for body in [
        json!({"error":{"message":"Unsupported parameter: 'banned_tools'","type":"invalid_request_error","param":"banned_tools"}}),
        json!({"error":{"message":"Invalid value for 'tool_choice': \"suspended\".","type":"invalid_request_error","param":"tool_choice"}}),
        json!({"detail":"Unknown field `terms_of_service_violation`"}),
        json!({"error":{"message":"Invalid schema for function 'report_violation': missing 'type'.","type":"invalid_request_error","code":"invalid_function_parameters"}}),
    ] {
        let state = Arc::new(Upstream::default());
        script(&state, vec![(StatusCode::BAD_REQUEST, body.clone())]);
        let remote = remote(state.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;

        assert_ne!(
            chat(&gateway.url(), "ci-key", "gpt-5.5").await,
            StatusCode::OK
        );
        assert_eq!(
            chat(&gateway.url(), "ci-key", "gpt-6-sol").await,
            StatusCode::OK,
            "{body}"
        );
        assert!(!trip_file(dir.path()).exists(), "{body}");
    }
}

#[tokio::test]
async fn a_failed_token_refresh_trips_the_whole_account() {
    let state = Arc::new(Upstream::default());
    state.refuse_refresh.store(true, Ordering::Relaxed);
    script(
        &state,
        vec![(
            StatusCode::UNAUTHORIZED,
            json!({"error":{"message":"token expired","type":"invalid_request_error"}}),
        )],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Oauth).await;

    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert!(
        state.token_calls.load(Ordering::Relaxed) >= 2,
        "refresh attempted"
    );
    state.refuse_refresh.store(false, Ordering::Relaxed);
    assert_tripped(&state, &remote, dir.path(), &gateway.url(), Auth::Oauth).await;
}

#[tokio::test]
async fn three_rate_limits_within_a_day_park_the_account_for_a_day() {
    let state = Arc::new(Upstream::default());
    let limited = (
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error":{"message":"slow down","type":"rate_limit_error"}}),
    );
    script(
        &state,
        vec![limited.clone(), limited.clone(), limited.clone()],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    let gateway = gateway.url();

    // Two 429s only park the account until each Retry-After (120 s).
    for _ in 0..2 {
        assert_ne!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
        step(121).await;
    }
    // The third within a day parks the account, every model on it, for a day.
    assert_ne!(chat(&gateway, "ci-key", "gpt-6-sol").await, StatusCode::OK);
    assert_eq!(seen(&state), 3);
    step(121).await;
    assert_ne!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
    step(3_600 * 12).await;
    assert_ne!(
        chat(&gateway, "owner-key", "gpt-6-sol").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 3, "a parked account got upstream traffic");
    // A park is not a trip: nothing needs an operator, and it reopens itself.
    assert!(!trip_file(dir.path()).exists());
    step(3_600 * 12).await;
    assert_eq!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);

    // The count restarts after a park: one new 429 is only a Retry-After pause.
    script(&state, vec![limited]);
    assert_ne!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
    step(121).await;
    assert_eq!(chat(&gateway, "ci-key", "gpt-6-sol").await, StatusCode::OK);
}

#[tokio::test]
async fn rate_limits_spread_over_more_than_a_day_do_not_park_the_account_for_a_day() {
    let state = Arc::new(Upstream::default());
    let limited = (
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error":{"message":"slow down","type":"rate_limit_error"}}),
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    let gateway = gateway.url();

    for _ in 0..3 {
        script(&state, vec![limited.clone()]);
        assert_ne!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
        step(13 * 3_600).await;
    }
    assert_eq!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
}

async fn stream(gateway: &str, model: &str) -> (StatusCode, String) {
    stream_as(gateway, "ci-key", model).await
}

async fn stream_as(gateway: &str, key: &str, model: &str) -> (StatusCode, String) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/v1/chat/completions"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":model,"stream":true,"messages":[{"role":"user","content":"hi"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn an_account_warning_inside_a_committed_responses_stream_trips_the_account() {
    // The stream commits before the account warning arrives, so the failure
    // cannot be retried or hidden from the client. It still speaks about the
    // owned subscription's account.
    let state = Arc::new(Upstream::default());
    set_responses_error(
        &state,
        json!({"code":"invalid_request_error","message":"Account suspended by upstream policy enforcement"}),
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::ResponsesKey).await;
    let gateway = gateway.url();

    let (status, body) = stream(&gateway, "gpt-5.5").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Hello"), "{body}");
    assert_eq!(seen(&state), 1);

    let recorded = std::fs::read_to_string(trip_file(dir.path())).expect("trip file written");
    assert!(recorded.contains("acct"), "{recorded}");
    assert!(recorded.contains("\"account_warning\""), "{recorded}");
    assert!(!recorded.contains("Account suspended"), "{recorded}");
    assert!(!recorded.contains("synthetic-refresh"), "{recorded}");

    let before = seen(&state);
    for (key, model) in [("ci-key", "gpt-6-sol"), ("owner-key", "gpt-5.5")] {
        let (status, body) = stream_as(&gateway, key, model).await;
        assert_ne!(status, StatusCode::OK, "{key} {model}: {body}");
        assert!(!body.contains("Hello"), "{key} {model}: {body}");
    }
    assert_eq!(
        seen(&state),
        before,
        "a tripped account got upstream traffic"
    );

    // The runtime trip latches even if the marker disappears before a reload.
    std::fs::remove_file(trip_file(dir.path())).unwrap();
    let (status, _) = stream(&gateway, "gpt-5.5").await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(
        seen(&state),
        before,
        "a latched trip reopened without a reload"
    );
}

#[tokio::test]
async fn quoted_client_text_inside_a_committed_responses_stream_does_not_trip_the_account() {
    // A buyer-controlled value quoted back by the provider is not upstream's
    // own account warning, inside a committed stream either.
    let state = Arc::new(Upstream::default());
    set_responses_error(
        &state,
        json!({"code":"invalid_request_error","message":"Invalid value for 'tool_choice': \"suspended\"."}),
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::ResponsesKey).await;
    let gateway = gateway.url();

    let (status, body) = stream(&gateway, "gpt-5.5").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Hello"), "{body}");
    let before = seen(&state);

    let (status, body) = stream(&gateway, "gpt-6-sol").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Hello"), "{body}");
    assert_eq!(
        seen(&state),
        before + 1,
        "the sibling model did not reach upstream"
    );
    assert!(!trip_file(dir.path()).exists());
}

#[tokio::test]
async fn a_firewall_html_error_page_does_not_trip_the_account() {
    // A firewall block page is transient upstream noise even when its markup
    // uses warning-shaped words such as a Terms of Service link or "rule
    // violation". It is not the provider speaking about this account.
    let state = Arc::new(Upstream::default());
    serve_html_403(
        &state,
        r#"<!doctype html><html><title>Attention required</title><body>The firewall rule violation was blocked. See the host Terms of Service.</body></html>"#,
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    let gateway = gateway.url();

    assert_ne!(chat(&gateway, "ci-key", "gpt-5.5").await, StatusCode::OK);
    assert!(!trip_file(dir.path()).exists());
    assert_eq!(
        chat(&gateway, "ci-key", "gpt-6-sol").await,
        StatusCode::OK,
        "a transient firewall page closed the whole account"
    );
    assert_eq!(seen(&state), 2);
}

#[tokio::test]
async fn a_tripped_account_does_not_block_gateway_startup() {
    // The account's token is revoked and its trip file survives: a restart
    // must neither ask the token endpoint again nor fail the whole gateway.
    let state = Arc::new(Upstream::default());
    state.refuse_all.store(true, Ordering::Relaxed);
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(trip_file(dir.path()), "{}\n").unwrap();
    let cfg = RuntimeConfig::parse(&config(&remote.url(), dir.path(), Auth::Oauth, "")).unwrap();
    let app = llmux_server::app(cfg)
        .await
        .expect("a tripped owned subscription blocked startup");
    let gateway = TestServer::start(app).await.unwrap();
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(state.token_calls.load(Ordering::Relaxed), 0);
    assert_eq!(seen(&state), 0);
}

async fn enable(gateway: &str) -> (StatusCode, String) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/admin/credentials/acct/disabled"))
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(r#"{"disabled":false}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn an_account_closed_at_startup_stays_closed_until_a_reload() {
    // Startup never asked for a token, so this executor holds no usable
    // credential: removing the marker cannot reopen it without a reload,
    // and nothing may reach upstream unauthenticated.
    let state = Arc::new(Upstream::default());
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(trip_file(dir.path()), "{}\n").unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Oauth).await;
    std::fs::remove_file(trip_file(dir.path())).unwrap();

    let (status, body) = enable(&gateway.url()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("reload"), "{body}");
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 0);
    assert_eq!(state.token_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_cleared_runtime_trip_reopens_only_through_a_reload() {
    let state = Arc::new(Upstream::default());
    script(
        &state,
        vec![(
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"forbidden","type":"invalid_request_error"}}),
        )],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    std::fs::remove_file(trip_file(dir.path())).unwrap();

    // The operator must reload or restart: the error says so.
    let (status, body) = enable(&gateway.url()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("reload"), "{body}");
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-6-sol").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 1);
}

#[tokio::test]
async fn the_admin_api_cannot_reopen_a_tripped_account() {
    let state = Arc::new(Upstream::default());
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    std::fs::write(trip_file(dir.path()), "{}\n").unwrap();

    let (status, body) = enable(&gateway.url()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("credential_tripped"), "{body}");
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 0);
}

#[tokio::test]
async fn without_a_trip_file_the_admin_conflict_names_only_the_reload() {
    // A guard without `trip_file` keeps no marker, so the operator has no
    // file to remove: the 409 must not send them looking for one.
    let state = Arc::new(Upstream::default());
    script(
        &state,
        vec![(
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"forbidden"}}),
        )],
    );
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let text = config(&remote.url(), dir.path(), Auth::Key, "");
    let text: String = text
        .lines()
        .filter(|line| !line.starts_with("trip_file"))
        .map(|line| format!("{line}\n"))
        .collect();
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&text).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );

    let (status, body) = enable(&gateway.url()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("credential_tripped"), "{body}");
    assert!(body.contains("reload"), "{body}");
    assert!(!body.contains("trip file"), "{body}");
    assert!(!trip_file(dir.path()).exists());
}

#[tokio::test]
async fn a_trip_recorded_after_load_closes_the_running_gateway() {
    // A request still running on a replaced executor (a reload) can trip the
    // account after the new executor loaded. The marker, not a per-executor
    // flag, decides: the running gateway stops at once.
    let state = Arc::new(Upstream::default());
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::Key).await;
    assert_eq!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    std::fs::write(trip_file(dir.path()), "{}\n").unwrap();
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-6-sol").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 1);
    // Once seen, the trip latches: deleting the marker without a reload
    // does not reopen the running gateway.
    std::fs::remove_file(trip_file(dir.path())).unwrap();
    assert_ne!(
        chat(&gateway.url(), "ci-key", "gpt-5.5").await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), 1);
}

#[tokio::test]
async fn limits_inside_committed_streams_count_toward_the_day_park() {
    let state = Arc::new(Upstream::default());
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::ResponsesKey).await;
    let gateway = gateway.url();

    // Each stream commits text, then reports the spent plan window.
    for _ in 0..3 {
        let (status, body) = stream(&gateway, "gpt-5.5").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Hello"), "{body}");
        step(3_700).await;
    }
    assert_eq!(seen(&state), 3);
    // Ordinary cooldowns are over; the day park still holds every model.
    step(3_600).await;
    assert_ne!(stream(&gateway, "gpt-6-sol").await.0, StatusCode::OK);
    assert_eq!(seen(&state), 3, "a parked account got upstream traffic");
    step(86_400).await;
    assert_eq!(stream(&gateway, "gpt-6-sol").await.0, StatusCode::OK);
    assert_eq!(seen(&state), 4);
}

#[tokio::test]
async fn each_limit_inside_a_committed_stream_counts_once() {
    // The committed-stream path both parks the account until the reset and
    // feeds the day counter; one stream failure must count once, so two do
    // not reach the default threshold of three.
    let state = Arc::new(Upstream::default());
    let remote = remote(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&remote, dir.path(), Auth::ResponsesKey).await;
    let gateway = gateway.url();

    for _ in 0..2 {
        let (status, body) = stream(&gateway, "gpt-5.5").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Hello"), "{body}");
        step(3_700).await;
    }
    step(3_600).await;
    assert_eq!(stream(&gateway, "gpt-6-sol").await.0, StatusCode::OK);
    assert_eq!(seen(&state), 3);
}

fn rejected(text: &str) -> String {
    RuntimeConfig::parse(text)
        .err()
        .expect("config must be rejected")
        .to_string()
}

#[test]
fn trip_settings_must_be_meaningful() {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:1";
    assert!(RuntimeConfig::parse(&config(url, dir.path(), Auth::Key, "trip_429s = 5")).is_ok());
    let err = rejected(&config(url, dir.path(), Auth::Key, "trip_429s = 0"));
    assert!(err.contains("trip_429s"), "{err}");
    let empty = config(url, dir.path(), Auth::Key, "").replace(
        &format!("trip_file = \"{}\"", trip_file(dir.path()).display()),
        "trip_file = \"\"",
    );
    let err = rejected(&empty);
    assert!(err.contains("trip_file"), "{err}");
}
