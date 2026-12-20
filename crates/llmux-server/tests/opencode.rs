use axum::{
    body::{Body, Bytes},
    extract::State,
    response::Response,
    routing::post,
    Router,
};
use futures_util::stream;
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    fs,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::timeout;

const MARKER: &str = "ZZ-PROMPT-MARKER-ZZ";

#[derive(Clone, Copy)]
enum Mode {
    Stream,
    Error(u16),
    Hanging,
}

struct Capture {
    requests: Mutex<Vec<(HeaderMap, Value)>>,
    disconnected: Arc<AtomicBool>,
    mode: Mode,
}

struct DropProbe(Arc<AtomicBool>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn json_response(status: StatusCode, payload: Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

fn sse_response(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

fn hanging_response(disconnected: Arc<AtomicBool>) -> Response {
    let events = stream::unfold(
        (DropProbe(disconnected), false),
        |(probe, sent)| async move {
            if sent {
                futures_util::future::pending::<()>().await;
                unreachable!("pending never completes")
            }
            Some((
                Ok::<_, Infallible>(Bytes::from_static(
                    br#"data: {"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":null}]}

"#,
                )),
                (probe, true),
            ))
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(events))
        .unwrap()
}

async fn capture_chat(
    State(capture): State<Arc<Capture>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    capture
        .requests
        .lock()
        .unwrap()
        .push((headers.clone(), body));
    match capture.mode {
        Mode::Stream => sse_response(gv4_sse()),
        Mode::Error(402) => json_response(
            StatusCode::PAYMENT_REQUIRED,
            json!({"error":{"type":"FreeUsageLimitError","message":"opencode: [FreeUsageLimitError] free usage limit reached"}}),
        ),
        Mode::Error(403) => json_response(
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"Free-tier models are only available from within OpenCode"}}),
        ),
        Mode::Error(429) => json_response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":{"type":"FreeUsageLimitError","message":"opencode: [FreeUsageLimitError] free usage limit reached"}}),
        ),
        Mode::Error(_) => unreachable!("unimplemented error mode"),
        Mode::Hanging => hanging_response(capture.disconnected.clone()),
    }
}

fn gv4_frames() -> Vec<String> {
    [
        r#"{"id":"chunk-role","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
        r#"{"id":"chunk-text-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hel"},"finish_reason":null}]}"#,
        r#"{"id":"chunk-text-2","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}"#,
        r#"{"id":"chunk-tool-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"a\":1"}}]},"finish_reason":null}]}"#,
        r#"{"id":"chunk-tool-2","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":",\"b\":2}"}}]},"finish_reason":null}]}"#,
        r#"{"id":"chunk-finish","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        r#"{"id":"chunk-usage","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18,"cost":0,"opencode":{"billing_source":"free","list_cost":0,"tokens":{"input":11,"output":7}}}}"#,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn gv4_sse() -> String {
    let mut out = String::new();
    for frame in gv4_frames() {
        out.push_str("data: ");
        out.push_str(&frame);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

struct Fixture {
    capture: Arc<Capture>,
    billed_calls: Arc<AtomicUsize>,
    gateway: TestServer,
    log_path: std::path::PathBuf,
    _dir: tempfile::TempDir,
    _upstream: TestServer,
    _billed_upstream: TestServer,
}

#[derive(Default)]
struct FixtureOptions {
    free_only: bool,
    request_log: bool,
    billed_allow: bool,
    paid_opencode: bool,
}

async fn start_fixture(mode: Mode, free_only: bool, request_log: bool) -> Fixture {
    start_fixture_internal(
        mode,
        FixtureOptions {
            free_only,
            request_log,
            ..FixtureOptions::default()
        },
    )
    .await
}

async fn start_fixture_with_billed_allow(
    mode: Mode,
    free_only: bool,
    request_log: bool,
    billed_allow: bool,
) -> Fixture {
    start_fixture_internal(
        mode,
        FixtureOptions {
            free_only,
            request_log,
            billed_allow,
            ..FixtureOptions::default()
        },
    )
    .await
}

async fn start_paid_opencode_fixture(mode: Mode) -> Fixture {
    start_fixture_internal(
        mode,
        FixtureOptions {
            paid_opencode: true,
            ..FixtureOptions::default()
        },
    )
    .await
}

async fn start_fixture_internal(mode: Mode, options: FixtureOptions) -> Fixture {
    let capture = Arc::new(Capture {
        requests: Mutex::new(Vec::new()),
        disconnected: Arc::new(AtomicBool::new(false)),
        mode,
    });
    let upstream = TestServer::start(
        Router::new()
            .route("/mock/openai/v1/chat/completions", post(capture_chat))
            .with_state(capture.clone()),
    )
    .await
    .unwrap();
    let billed_calls = Arc::new(AtomicUsize::new(0));
    let billed_state = billed_calls.clone();
    let billed_upstream = TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let billed_state = billed_state.clone();
            async move {
                billed_state.fetch_add(1, Ordering::SeqCst);
                json_response(
                    StatusCode::OK,
                    json!({"id":"chatcmpl-billed","choices":[{"message":{"role":"assistant","content":"billed"}}]}),
                )
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client-key\n").unwrap();
    fs::write(dir.path().join("billed"), "synthetic-upstream-key\n").unwrap();
    let opencode_credential = if options.paid_opencode {
        fs::write(dir.path().join("opencode"), "synthetic-opencode-key\n").unwrap();
        format!(
            "\n[[credentials]]\nid = \"opencode-key\"\nkind = \"api_key\"\nprovider = \"opencode\"\nkey = \"file:{}/opencode\"\n",
            dir.path().display()
        )
    } else {
        String::new()
    };
    let opencode_deployment = if options.paid_opencode {
        "credential = \"opencode-key\"".to_owned()
    } else {
        "auth = \"none\"\nprovider = \"opencode\"".to_owned()
    };
    let opencode_billing = if options.paid_opencode {
        "billed"
    } else {
        "free"
    };
    let base = dir.path().display();
    let mut policy = if options.free_only {
        format!("\n[[server.key_policies]]\nkey = \"file:{base}/client\"\nfree_only = true\n")
    } else {
        String::new()
    };
    if options.billed_allow {
        policy.push_str("billed_allow = [\"synthetic-model\"]\n");
    }
    let log_path = dir.path().join("requests.jsonl");
    let log = if options.request_log {
        format!("request_log = \"{}\"", log_path.display())
    } else {
        String::new()
    };
    let config = format!(
        r#"
[server]
client_keys = ["file:{base}/client"]
request_timeout_ms = 3000
{log}
{policy}

[routing]
fallback_on = ["quota_exhausted"]

[[credentials]]
id = "billed-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{base}/billed"
{opencode_credential}

[[models]]
name = "synthetic-model"

[[models.deployments]]
id = "opencode-free"
{opencode_deployment}
base_url = "{}/mock/openai/v1"
upstream_model = "synthetic-model"
priority = 0
billing = "{opencode_billing}"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}

[[models.deployments]]
id = "billed-fallback"
credential = "billed-key"
base_url = "{}/v1"
upstream_model = "synthetic-model"
priority = 1
billing = "billed"
"#,
        upstream.url(),
        billed_upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    Fixture {
        capture,
        billed_calls,
        gateway,
        log_path,
        _dir: dir,
        _upstream: upstream,
        _billed_upstream: billed_upstream,
    }
}

fn payload(stream: bool) -> Value {
    json!({
        "model": "synthetic-model",
        "stream": stream,
        "messages": [
            {"role":"system","content":"caller system instructions"},
            {"role":"user","content":MARKER}
        ],
        "tools": [{
            "type":"function",
            "function":{"name":"lookup","description":"look up a fact","parameters":{"type":"object","properties":{"q":{"type":"string"}}},"strict":false}
        }],
        "temperature": 0.2,
        "top_p": 0.7,
        "max_tokens": 64,
        "store": false
    })
}

async fn post_chat(fixture: &Fixture, body: Value) -> Response {
    post_json(fixture, "/v1/chat/completions", body).await
}

async fn post_json(fixture: &Fixture, path: &str, body: Value) -> Response {
    post_json_to(&fixture.gateway, path, body).await
}

async fn post_json_to(gateway: &TestServer, path: &str, body: Value) -> Response {
    let request = Request::post(format!("{}{path}", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-client-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    timeout(
        Duration::from_secs(5),
        Client::builder(TokioExecutor::new())
            .build_http()
            .request(request),
    )
    .await
    .unwrap()
    .unwrap()
    .map(Body::new)
}

async fn get_models(gateway: &TestServer) -> Value {
    let request = Request::get(format!("{}/v1/models", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-client-key")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = timeout(
        Duration::from_secs(5),
        Client::builder(TokioExecutor::new())
            .build_http()
            .request(request),
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::from_slice(
        &timeout(Duration::from_secs(5), response.into_body().collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes(),
    )
    .unwrap()
}

async fn body_string(response: Response) -> String {
    let bytes = timeout(Duration::from_secs(5), response.into_body().collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn first_request(fixture: &Fixture) -> (HeaderMap, Value) {
    fixture.capture.requests.lock().unwrap()[0].clone()
}

fn data_events(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| {
            line.strip_prefix("data:")
                .map(|data| data.trim().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn paid_opencode_uses_configured_auth_without_client_impersonation() {
    let fixture = start_paid_opencode_fixture(Mode::Stream).await;
    let response = post_chat(&fixture, payload(true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(body_string(response).await);
    let (headers, body) = first_request(&fixture);
    assert_eq!(
        headers[header::AUTHORIZATION],
        "Bearer synthetic-opencode-key"
    );
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    for name in [
        "x-opencode-client",
        "x-opencode-project",
        "x-opencode-session",
        "x-opencode-session-id",
        "x-session-affinity",
        "x-session-id",
    ] {
        assert!(!headers.contains_key(name), "unexpected {name}");
    }
    if let Some(ua) = headers.get(header::USER_AGENT) {
        assert!(!ua.to_str().unwrap().starts_with("opencode/"));
    }

    assert_eq!(body["model"], "synthetic-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["content"], "caller system instructions");
    assert_eq!(body["messages"][1]["content"], MARKER);
    let tool = &body["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["function"]["name"], "lookup");
    assert_eq!(tool["function"]["strict"], false);
}

#[tokio::test]
async fn gv2_tools_are_omitted_when_the_caller_sent_none() {
    let fixture = start_fixture(Mode::Stream, false, false).await;
    let mut body = payload(true);
    body.as_object_mut().unwrap().remove("tools");
    let response = post_chat(&fixture, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(body_string(response).await);
    let (_, upstream) = first_request(&fixture);
    assert!(upstream.get("tools").is_none());
}

#[tokio::test]
async fn gv3_caller_system_content_and_sampling_survive() {
    let fixture = start_fixture(Mode::Stream, false, false).await;
    let response = post_chat(&fixture, payload(true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(body_string(response).await);
    let (_, upstream) = first_request(&fixture);
    assert_eq!(
        upstream["messages"][0]["content"],
        "caller system instructions"
    );
    assert_eq!(upstream["messages"][1]["content"], MARKER);
    assert_eq!(upstream["temperature"], 0.2);
    assert_eq!(upstream["top_p"], 0.7);
}

#[tokio::test]
async fn gv4_stream_frames_and_opencode_usage_pass_through_in_order() {
    let fixture = start_fixture(Mode::Stream, false, false).await;
    let response = post_chat(&fixture, payload(true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = data_events(&body_string(response).await);
    let mut expected = gv4_frames();
    expected.push("[DONE]".into());
    assert_eq!(events, expected);
    let usage: Value = serde_json::from_str(&events[6]).unwrap();
    assert_eq!(usage["usage"]["cost"], 0);
    assert_eq!(usage["usage"]["opencode"]["billing_source"], "free");
    assert_eq!(usage["usage"]["total_tokens"], 18);
}

#[tokio::test]
async fn gv5_free_tier_errors_cool_the_leg_without_billed_fallback() {
    for status in [402, 403, 429] {
        let fixture = start_fixture(Mode::Error(status), true, true).await;
        let response = post_chat(&fixture, payload(false)).await;
        assert_eq!(
            response.status(),
            if status == 403 {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::TOO_MANY_REQUESTS
            },
            "status fixture {status}"
        );
        let text = body_string(response).await;
        if status == 403 {
            assert!(
                text.contains("only available from within OpenCode"),
                "{text}"
            );
        }
        assert!(!text.contains(MARKER));
        assert!(!text.contains("synthetic-client-key"));
        assert!(!text.contains("synthetic-upstream-key"));
        assert_eq!(fixture.capture.requests.lock().unwrap().len(), 1);
        assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);
        if status != 403 {
            let second = post_chat(&fixture, payload(false)).await;
            assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
            drop(body_string(second).await);
            assert_eq!(
                fixture.capture.requests.lock().unwrap().len(),
                1,
                "the opencode leg must cool down after status {status}"
            );
        }
    }
}

#[tokio::test]
async fn gv5_unrestricted_quota_errors_never_fall_through_to_billed() {
    for status in [402, 429] {
        let fixture = start_fixture(Mode::Error(status), false, true).await;
        let response = post_chat(&fixture, payload(false)).await;
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "status fixture {status}"
        );
        let text = body_string(response).await;
        let error: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(error["error"]["code"], "rate_limit_exceeded");
        assert!(!text.contains(MARKER));
        assert!(!text.contains("synthetic-client-key"));
        assert!(!text.contains("synthetic-upstream-key"));
        assert_eq!(fixture.capture.requests.lock().unwrap().len(), 1);
        assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);

        let second = post_chat(&fixture, payload(false)).await;
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(body_string(second).await);
        assert_eq!(
            fixture.capture.requests.lock().unwrap().len(),
            1,
            "the opencode leg must cool down after unrestricted status {status}"
        );
        assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn an_opencode_free_gate_refusal_does_not_call_the_billed_fallback() {
    let fixture = start_fixture(Mode::Error(403), false, true).await;
    let response = post_chat(&fixture, payload(false)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let text = body_string(response).await;
    assert!(
        text.contains("only available from within OpenCode"),
        "{text}"
    );
    assert_eq!(fixture.capture.requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restricted_static_opencode_free_paths_are_hidden_and_never_sent() {
    let restricted_calls = Arc::new(AtomicUsize::new(0));
    let default_calls = restricted_calls.clone();
    let compat_calls = restricted_calls.clone();
    let restricted_upstream = TestServer::start(
        Router::new()
            .route(
                "/inference/openai/v1/chat/completions",
                post(move || {
                    let calls = default_calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        json_response(StatusCode::FORBIDDEN, json!({"error":"restricted"}))
                    }
                }),
            )
            .route(
                "/inference/v1/chat/completions",
                post(move || {
                    let calls = compat_calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        json_response(StatusCode::FORBIDDEN, json!({"error":"restricted"}))
                    }
                }),
            ),
    )
    .await
    .unwrap();

    let paid_calls = Arc::new(AtomicUsize::new(0));
    let paid_seen = paid_calls.clone();
    let paid_upstream = TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = paid_seen.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                json_response(
                    StatusCode::OK,
                    json!({"id":"paid","choices":[{"message":{"role":"assistant","content":"paid"}}]}),
                )
            }
        }),
    ))
    .await
    .unwrap();

    let other_calls = Arc::new(AtomicUsize::new(0));
    let other_seen = other_calls.clone();
    let other_upstream = TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = other_seen.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                json_response(
                    StatusCode::OK,
                    json!({"id":"other","choices":[{"message":{"role":"assistant","content":"other"}}]}),
                )
            }
        }),
    ))
    .await
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client-key\n").unwrap();
    fs::write(dir.path().join("paid"), "synthetic-paid-key\n").unwrap();
    let base = dir.path().display();
    let config = format!(
        r#"
[server]
client_keys = ["file:{base}/client"]

[[credentials]]
id = "paid"
kind = "api_key"
provider = "openai_compat"
key = "file:{base}/paid"

[[models]]
name = "legacy-default"
[[models.deployments]]
id = "restricted-default"
auth = "none"
provider = "opencode"
base_url = "{}/inference/openai/v1"
upstream_model = "legacy-default"
billing = "free"
[[models.deployments]]
id = "paid-default-fallback"
credential = "paid"
base_url = "{}/v1"
upstream_model = "legacy-default"
billing = "billed"
fallback = true

[[models]]
name = "legacy-compat"
[[models.deployments]]
id = "restricted-compat"
auth = "none"
provider = "opencode"
base_url = "{}/inference/v1"
upstream_model = "legacy-compat"
billing = "free"
[[models.deployments]]
id = "paid-compat-fallback"
credential = "paid"
base_url = "{}/v1"
upstream_model = "legacy-compat"
billing = "billed"
fallback = true

[[models]]
name = "eligible-other"
[[models.deployments]]
id = "restricted-other"
auth = "none"
provider = "opencode"
base_url = "{}/inference/openai/v1"
upstream_model = "eligible-other"
billing = "free"
priority = 0
[[models.deployments]]
id = "other-free"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "eligible-other"
billing = "free"
priority = 1
"#,
        restricted_upstream.url(),
        paid_upstream.url(),
        restricted_upstream.url(),
        paid_upstream.url(),
        restricted_upstream.url(),
        other_upstream.url(),
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();

    let models = get_models(&gateway).await;
    let listed: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert!(!listed.contains(&"legacy-default"));
    assert!(!listed.contains(&"legacy-compat"));
    assert!(listed.contains(&"eligible-other"));
    assert_eq!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == "eligible-other")
            .unwrap()["billing"],
        "free"
    );

    for model in ["legacy-default", "legacy-compat"] {
        let mut body = payload(false);
        body["model"] = json!(model);
        let response = post_json_to(&gateway, "/v1/chat/completions", body).await;
        let status = response.status();
        let text = body_string(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{model}: {text}");
        assert!(text.contains("Invalid model format"), "{model}: {text}");
    }

    let mut body = payload(false);
    body["model"] = json!("eligible-other");
    let response = post_json_to(&gateway, "/v1/chat/completions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(body_string(response).await);
    assert_eq!(restricted_calls.load(Ordering::SeqCst), 0);
    assert_eq!(paid_calls.load(Ordering::SeqCst), 0);
    assert_eq!(other_calls.load(Ordering::SeqCst), 1);
}

async fn fixture_with_resetless_quota_park() -> Fixture {
    let fixture = start_fixture(Mode::Error(402), false, false).await;
    for (strike, wait) in [0, 31, 61, 121].into_iter().enumerate() {
        if wait > 0 {
            advance_cooldown(wait).await;
        }
        let response = post_chat(&fixture, payload(false)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(body_string(response).await);
        assert_eq!(fixture.capture.requests.lock().unwrap().len(), strike + 1);
    }
    fixture
}

async fn advance_cooldown(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn unrestricted_requests_do_not_reach_billed_during_a_resetless_quota_park() {
    let fixture = fixture_with_resetless_quota_park().await;
    advance_cooldown(31).await;
    let response = post_chat(&fixture, payload(false)).await;
    assert_eq!(
        (
            response.status(),
            fixture.billed_calls.load(Ordering::SeqCst)
        ),
        (StatusCode::TOO_MANY_REQUESTS, 0),
        "the local quota park must block billed fallback after the credential cooldown expires"
    );
    let retry_after = response.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(retry_after > 5 * 3_600);
    assert_eq!(fixture.capture.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn resetless_quota_park_does_not_block_formats_opencode_cannot_serve() {
    let fixture = fixture_with_resetless_quota_park().await;
    let requests = [
        (
            "/v1/responses",
            json!({"model":"synthetic-model","input":MARKER}),
        ),
        (
            "/v1/messages",
            json!({
                "model":"synthetic-model","max_tokens":64,
                "messages":[{"role":"user","content":MARKER}]
            }),
        ),
    ];
    for (path, body) in &requests {
        let response = post_json(&fixture, path, body.clone()).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
    }
    assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);

    advance_cooldown(31).await;
    let mut statuses = Vec::new();
    for (path, body) in requests {
        let response = post_json(&fixture, path, body).await;
        statuses.push(response.status());
    }
    assert_eq!(
        (statuses, fixture.billed_calls.load(Ordering::SeqCst)),
        (vec![StatusCode::OK; 2], 2),
        "after the credential cooldown expires, the Chat Completions park must not block other formats"
    );
    assert_eq!(fixture.capture.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn billed_allow_retry_after_waits_for_terminal_quota() {
    let fixture = start_fixture_with_billed_allow(Mode::Error(429), true, false, true).await;
    for _ in 0..2 {
        let response = post_chat(&fixture, payload(false)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = response.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(
            retry_after > 0,
            "blocked billed leg is not immediately usable"
        );
        drop(body_string(response).await);
    }
    assert_eq!(fixture.capture.requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.billed_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn image_inputs_are_rejected_before_any_upstream_call() {
    for free_only in [true, false] {
        let fixture = start_fixture(Mode::Stream, free_only, false).await;
        let mut body = payload(false);
        body["messages"][1]["content"] = json!([
            {"type":"text","text":MARKER},
            {"type":"image_url","image_url":{"url":"data:image/png;base64,aGk="}}
        ]);
        let response = post_chat(&fixture, body).await;
        let status = response.status();
        let text = body_string(response).await;
        let opencode_calls = fixture.capture.requests.lock().unwrap().len();
        let billed_calls = fixture.billed_calls.load(Ordering::SeqCst);
        assert_eq!(
            (status, opencode_calls, billed_calls),
            (StatusCode::BAD_REQUEST, 0, 0),
            "free_only={free_only}; body={text}"
        );
        let error: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(error["error"]["code"], "invalid_request_error");
        assert!(!text.contains(MARKER));
    }
}

#[tokio::test]
async fn gv6_client_disconnect_closes_upstream_without_retry_or_dead_mark() {
    let fixture = start_fixture(Mode::Hanging, false, false).await;
    let request = Request::post(format!("{}/v1/chat/completions", fixture.gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-client-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(payload(true).to_string())))
        .unwrap();
    let response = Client::builder(TokioExecutor::new())
        .build_http()
        .request(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = timeout(Duration::from_secs(3), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.into_data().is_ok());
    drop(body);
    for _ in 0..40 {
        if fixture.capture.disconnected.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(fixture.capture.disconnected.load(Ordering::SeqCst));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.capture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gv8_request_log_and_errors_hide_secrets_and_prompt_marker() {
    let fixture = start_fixture(Mode::Error(429), true, true).await;
    let response = post_chat(&fixture, payload(false)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let error = body_string(response).await;
    assert!(!error.contains(MARKER));
    assert!(!error.contains("synthetic-client-key"));
    assert!(!error.contains("synthetic-upstream-key"));
    let mut text = String::new();
    for _ in 0..40 {
        text = fs::read_to_string(&fixture.log_path).unwrap_or_default();
        if !text.trim().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!text.trim().is_empty(), "request log did not flush");
    assert!(!text.contains(MARKER), "{text}");
    assert!(!text.contains("synthetic-client-key"), "{text}");
    assert!(!text.contains("synthetic-upstream-key"), "{text}");
}
