//! Contract between the existing OpenAI-compatible connections and the
//! ChatGPT Dot bridge gateway (Magpie plugin `chatgpt-dot-bridge`).
//!
//! The fixtures under `fixtures/dot_bridge/` are bodies recorded from an
//! isolated copy of the gateway at
//! DaBinBinah/chatgpt-dot-bridge@323ba346e1052aaeabb2f1327821951726308c61,
//! driven by a fake upstream. No real request leaves the host. Response ids
//! were replaced and sequence numbers blanked; nothing else was edited.
//!
//! The first block checks that the gateway's success shapes pass through the
//! existing connections. The second block records how those connections
//! classify the gateway's failure shapes today. The gateway names every
//! failure `server_error`, so the classification loses the upstream's
//! 403 / 429 / 401 meaning; those tests assert what the code does now and are
//! named for the resulting defect, so a fix has a red test to turn green.

use axum::{body::Bytes, response::IntoResponse, routing::post, Router};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc};

const MODEL: &str = "gpt-5.6-luna";

const DENIED_403: &str = include_str!("fixtures/dot_bridge/denied_403.json");
const RATE_LIMITED_429: &str = include_str!("fixtures/dot_bridge/rate_limited_429.json");
const EXPIRED_401: &str = include_str!("fixtures/dot_bridge/expired_401.json");
/// In-stream failures, indexed by [`Wire::index`].
const DENIED_IN_STREAM: [&str; 2] = [
    include_str!("fixtures/dot_bridge/denied_in_stream_responses.txt"),
    include_str!("fixtures/dot_bridge/denied_in_stream_chat.txt"),
];
const RATE_LIMITED_IN_STREAM: [&str; 2] = [
    include_str!("fixtures/dot_bridge/rate_limited_in_stream_responses.txt"),
    include_str!("fixtures/dot_bridge/rate_limited_in_stream_chat.txt"),
];
const TOOL_CALL_IN_STREAM: [&str; 2] = [
    include_str!("fixtures/dot_bridge/tool_responses_stream.txt"),
    include_str!("fixtures/dot_bridge/tool_chat_stream.txt"),
];

/// Answer the gateway sends for one scenario: status, content type, body.
struct Answer {
    status: StatusCode,
    content_type: &'static str,
    body: &'static str,
}

const fn ok_json(body: &'static str) -> Answer {
    Answer {
        status: StatusCode::OK,
        content_type: "application/json",
        body,
    }
}

const fn ok_sse(body: &'static str) -> Answer {
    Answer {
        status: StatusCode::OK,
        content_type: "text/event-stream; charset=utf-8",
        body,
    }
}

fn failure(status: StatusCode, body: &'static str) -> Answer {
    Answer {
        status,
        content_type: "application/json",
        body,
    }
}

#[derive(Clone, Copy, Debug)]
enum Wire {
    Responses,
    Chat,
}

impl Wire {
    const BOTH: [Wire; 2] = [Wire::Responses, Wire::Chat];

    /// Index into the in-stream fixture pairs.
    fn index(self) -> usize {
        match self {
            Wire::Responses => 0,
            Wire::Chat => 1,
        }
    }

    fn route(self) -> &'static str {
        match self {
            Wire::Responses => "/v1/responses",
            Wire::Chat => "/v1/chat/completions",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Wire::Responses => "responses",
            Wire::Chat => "chat/completions",
        }
    }

    fn provider(self) -> &'static str {
        match self {
            Wire::Responses => "openai_responses",
            Wire::Chat => "openai_compat",
        }
    }

    fn request(self, stream: bool) -> Value {
        match self {
            Wire::Responses => json!({"model":"dot","input":"hi","stream":stream}),
            Wire::Chat => {
                json!({"model":"dot","messages":[{"role":"user","content":"hi"}],"stream":stream})
            }
        }
    }
}

/// `owned` marks the leg as an owned subscription under a guard, the shape
/// in which a non-reusable auth failure trips and disables the credential.
fn config(url: &str, dir: &Path, wire: Wire, owned: bool) -> String {
    for (file, value) in [
        ("key", "dot-bridge-caller-key"),
        ("owner", "owner-key"),
        ("admin", "admin-key"),
    ] {
        fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    let billing = if owned {
        "owned_subscription"
    } else {
        "billed"
    };
    let guard = if owned {
        format!(
            r#"
[[subscription_guards]]
credential = "dot"
concurrent = 2
rpm = 60
rph = 600
rpd = 6000
trip_file = "{dir}/dot.tripped"
"#
        )
    } else {
        String::new()
    };
    // An owned-subscription leg serves only a key that opted in.
    let policy = if owned {
        format!(
            r#"
[[server.key_policies]]
key = "file:{dir}/owner"
free_only = true
owned_subscription = true
"#
        )
    } else {
        String::new()
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner"]
dashboard_key = "file:{dir}/admin"
{policy}
[[credentials]]
id = "dot"
kind = "api_key"
provider = "{provider}"
key = "file:{dir}/key"
{guard}
[[models]]
name = "dot"
[[models.deployments]]
id = "dot-bridge"
credential = "dot"
base_url = "{url}/v1"
upstream_model = "{MODEL}"
billing = "{billing}"
"#,
        provider = wire.provider(),
    )
}

/// Starts llmux2 in front of a stub that answers with one recorded gateway body.
async fn gateway(
    answer: Answer,
    wire: Wire,
    owned: bool,
) -> (
    tempfile::TempDir,
    TestServer,
    TestServer,
    Arc<std::sync::Mutex<usize>>,
) {
    let calls = Arc::new(std::sync::Mutex::new(0));
    let seen = calls.clone();
    let upstream = TestServer::start(Router::new().route(
        wire.route(),
        post(move |headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                // The gateway's caller key is the credential llmux2 sends.
                assert_eq!(
                    headers[header::AUTHORIZATION],
                    "Bearer dot-bridge-caller-key"
                );
                *seen.lock().unwrap() += 1;
                (
                    answer.status,
                    [(header::CONTENT_TYPE, answer.content_type)],
                    answer.body,
                )
                    .into_response()
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let text = config(&upstream.url(), dir.path(), wire, owned);
    let app = llmux_server::app(RuntimeConfig::parse(&text).unwrap())
        .await
        .unwrap();
    let server = TestServer::start(app).await.unwrap();
    // The upstream is returned too: its task is aborted on drop, so a test
    // must keep it alive for as long as it talks to llmux2.
    (dir, server, upstream, calls)
}

async fn send(url: &str, path: &str, body: &Value) -> (StatusCode, String) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{url}/v1/{path}"))
                .header(header::AUTHORIZATION, "Bearer owner-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Whether llmux2 now treats the `dot` credential as disabled.
async fn credential_disabled(url: &str) -> bool {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::get(format!("{url}/admin/credentials"))
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    let entry = value["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "dot")
        .expect("the dot credential is listed");
    entry["disabled"] == true
}

// --- Success shapes pass through unchanged --------------------------------

/// The responses connection always asks the bridge for a stream, even for a
/// non-stream request, and assembles the answer from `response.completed`.
#[tokio::test]
async fn responses_json_answer_is_assembled_from_the_bridge_stream() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_sse(include_str!("fixtures/dot_bridge/responses_sse.txt")),
        Wire::Responses,
        false,
    )
    .await;
    let (status, text) = send(
        &server.url(),
        Wire::Responses.path(),
        &Wire::Responses.request(false),
    )
    .await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["status"], "completed");
    assert_eq!(value["output_text"], "PONG");
    assert_eq!(value["usage"]["input_tokens"], 100);
    assert_eq!(*calls.lock().unwrap(), 1);
}

#[tokio::test]
async fn responses_sse_body_is_relayed() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_sse(include_str!("fixtures/dot_bridge/responses_sse.txt")),
        Wire::Responses,
        false,
    )
    .await;
    let (status, text) = send(
        &server.url(),
        Wire::Responses.path(),
        &Wire::Responses.request(true),
    )
    .await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("PONG"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
}

#[tokio::test]
async fn chat_json_answer_is_relayed() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_json(include_str!("fixtures/dot_bridge/chat_nonstream.json")),
        Wire::Chat,
        false,
    )
    .await;
    let (status, text) = send(&server.url(), Wire::Chat.path(), &Wire::Chat.request(false)).await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["object"], "chat.completion");
    assert_eq!(value["choices"][0]["message"]["content"], "PONG");
}

#[tokio::test]
async fn chat_sse_body_is_relayed() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_sse(include_str!("fixtures/dot_bridge/chat_sse.txt")),
        Wire::Chat,
        false,
    )
    .await;
    let (status, text) = send(&server.url(), Wire::Chat.path(), &Wire::Chat.request(true)).await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("PONG"), "{text}");
    assert!(text.contains("[DONE]"), "{text}");
}

/// A non-stream request: the bridge answers a JSON tool call and the buyer
/// receives it as one.
#[tokio::test]
async fn chat_tool_call_is_relayed() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_json(include_str!("fixtures/dot_bridge/tool_chat.json")),
        Wire::Chat,
        false,
    )
    .await;
    let mut body = Wire::Chat.request(false);
    body["tools"] = json!([{"type":"function","function":{"name":"get_weather","parameters":{"type":"object"}}}]);
    let (status, text) = send(&server.url(), Wire::Chat.path(), &body).await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        value["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );
    assert_eq!(
        value["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        "{\"city\":\"Seoul\"}"
    );
}

/// A non-stream request on the responses connection: the bridge answers a
/// stream that carries the tool call, and llmux2 assembles it into one
/// `function_call` item with its call id and arguments.
#[tokio::test]
async fn responses_tool_call_is_assembled_from_the_bridge_stream() {
    let (_dir, server, _upstream, calls) = gateway(
        ok_sse(TOOL_CALL_IN_STREAM[Wire::Responses.index()]),
        Wire::Responses,
        false,
    )
    .await;
    let mut body = Wire::Responses.request(false);
    body["tools"] =
        json!([{"type":"function","name":"get_weather","parameters":{"type":"object"}}]);
    let (status, text) = send(&server.url(), Wire::Responses.path(), &body).await;
    // The stub answered: a 502 here is a classified answer, not a dead stub.
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    let call = value["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("function_call item");
    assert_eq!(call["name"], "get_weather");
    assert_eq!(call["call_id"], "call-1");
    assert_eq!(call["arguments"], "{\"city\":\"Seoul\"}");
}

/// A stream request on either connection: the bridge's tool-call chunks are
/// relayed, so a streaming buyer still sees the call.
#[tokio::test]
async fn tool_calls_inside_a_stream_are_relayed() {
    for wire in Wire::BOTH {
        let (_dir, server, _upstream, calls) =
            gateway(ok_sse(TOOL_CALL_IN_STREAM[wire.index()]), wire, false).await;
        let mut body = wire.request(true);
        body["tools"] = match wire {
            Wire::Responses => {
                json!([{"type":"function","name":"get_weather","parameters":{"type":"object"}}])
            }
            Wire::Chat => {
                json!([{"type":"function","function":{"name":"get_weather","parameters":{"type":"object"}}}])
            }
        };
        let (status, text) = send(&server.url(), wire.path(), &body).await;
        // The stub answered: a 502 here is a classified answer, not a dead stub.
        assert_eq!(*calls.lock().unwrap(), 1, "{text}");
        assert_eq!(status, StatusCode::OK, "{wire:?}: {text}");
        assert!(text.contains("get_weather"), "{wire:?}: {text}");
        assert!(text.contains("call-1"), "{wire:?}: {text}");
    }
}

// --- How today's code classifies the gateway's failure shapes -------------
//
// The gateway passes the upstream's status through before the stream starts
// but names every failure `server_error`, so llmux2 falls back to the status
// alone. These tests assert what the code does now; they are named for the
// resulting defect so a fix has a red test to turn green.

/// A plain leg: a 403 reaches the buyer as a 429, and the credential
/// is closed by an auth park (see `assert_auth_park_closes_the_credential`).
async fn assert_denial_on_a_plain_leg(wire: Wire) {
    let (_dir, server, _upstream, calls) =
        gateway(failure(StatusCode::FORBIDDEN, DENIED_403), wire, false).await;
    let (status, text) = send(&server.url(), wire.path(), &wire.request(false)).await;
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{wire:?}: {text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value["error"]["code"], "rate_limit_exceeded",
        "{wire:?}: {text}"
    );
    assert_auth_park_closes_the_credential(&server, &calls, wire, &text).await;
}

/// The second request is a local 429 with no new upstream call.
/// The admin disabled flag stays false: a park ends at its re-check,
/// a manual disable does not.
async fn assert_auth_park_closes_the_credential(
    server: &TestServer,
    calls: &Arc<std::sync::Mutex<usize>>,
    wire: Wire,
    first_text: &str,
) {
    let (status, text) = send(&server.url(), wire.path(), &wire.request(false)).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "{wire:?}: a closed credential must not serve ({text})"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        1,
        "{wire:?}: the closed leg must not be called again ({first_text})"
    );
    assert!(
        !credential_disabled(&server.url()).await,
        "{wire:?}: an auth park is not a manual disable ({first_text})"
    );
}

#[tokio::test]
async fn bridge_denial_before_stream_is_reported_as_a_rate_limit_and_closes_the_credential_on_responses(
) {
    assert_denial_on_a_plain_leg(Wire::Responses).await;
}

#[tokio::test]
async fn bridge_denial_before_stream_is_reported_as_a_rate_limit_and_closes_the_credential_on_chat()
{
    assert_denial_on_a_plain_leg(Wire::Chat).await;
}

/// A leg billed as an owned subscription: the 403 is reported as a rate
/// limit like on a plain leg, and one such answer disables the credential.
/// llmux2 applies a non-reusable auth error as a dead account, and the
/// subscription guard records the trip; the bridge labels the upstream's
/// 403 `server_error`, so a refused request is read as a dead account.
async fn assert_denial_trips_an_owned_subscription(wire: Wire) {
    let (_dir, server, _upstream, calls) =
        gateway(failure(StatusCode::FORBIDDEN, DENIED_403), wire, true).await;
    let (status, text) = send(&server.url(), wire.path(), &wire.request(false)).await;
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{wire:?}: {text}");
    let disabled = credential_disabled(&server.url()).await;
    assert!(
        disabled,
        "{wire:?}: one bridge 403 did not disable the owned-subscription credential ({text})"
    );
}

#[tokio::test]
async fn bridge_denial_before_stream_disables_an_owned_subscription_credential_on_responses() {
    assert_denial_trips_an_owned_subscription(Wire::Responses).await;
}

#[tokio::test]
async fn bridge_denial_before_stream_disables_an_owned_subscription_credential_on_chat() {
    assert_denial_trips_an_owned_subscription(Wire::Chat).await;
}

/// A 429 before the stream carries no retry hint and no quota code, so it is
/// a plain rate limit for the attempt: the leg cools down, and the buyer
/// gets llmux2's own 429. That answer states no reset instant, so a spent
/// plan window is neither surfaced nor parked.
async fn assert_rate_limit_before_stream(wire: Wire) {
    let (_dir, server, _upstream, calls) = gateway(
        failure(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED_429),
        wire,
        false,
    )
    .await;
    let (status, text) = send(&server.url(), wire.path(), &wire.request(false)).await;
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{wire:?}: {text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value["error"]["code"], "rate_limit_exceeded",
        "{wire:?}: {text}"
    );
    assert!(!credential_disabled(&server.url()).await);
}

#[tokio::test]
async fn bridge_rate_limit_before_stream_is_reported_as_a_rate_limit_on_responses() {
    assert_rate_limit_before_stream(Wire::Responses).await;
}

#[tokio::test]
async fn bridge_rate_limit_before_stream_is_reported_as_a_rate_limit_on_chat() {
    assert_rate_limit_before_stream(Wire::Chat).await;
}

/// The bridge answers 200 and reports the failure inside the stream body.
/// On either connection the upstream's 403 or 429 is lost; the two
/// connections lose it differently, so each is recorded on its own.
///
/// The chat connection holds the bridge's role-only first chunk back, so the
/// error frame that follows is caught before anything is sent: the buyer
/// gets a generic 502.
async fn assert_chat_in_stream_failure_is_a_502(body: &'static str, label: &str) {
    let (_dir, server, _upstream, calls) = gateway(ok_sse(body), Wire::Chat, false).await;
    let (status, text) = send(&server.url(), Wire::Chat.path(), &Wire::Chat.request(true)).await;
    assert_eq!(*calls.lock().unwrap(), 1, "{label}: {text}");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{label}: {text}");
    assert!(!credential_disabled(&server.url()).await);
}

/// The responses connection: the bridge's first event carries no
/// `choices`, so llmux2 commits on it and answers 200. The failure that
/// follows is relayed as a generic `stream_broken` error event after the
/// 200, and the upstream's status never reaches the buyer as a status.
async fn assert_responses_in_stream_failure_is_a_200_with_an_error_event(
    body: &'static str,
    label: &str,
) {
    let (_dir, server, _upstream, calls) = gateway(ok_sse(body), Wire::Responses, false).await;
    let (status, text) = send(
        &server.url(),
        Wire::Responses.path(),
        &Wire::Responses.request(true),
    )
    .await;
    assert_eq!(*calls.lock().unwrap(), 1, "{label}: {text}");
    assert_eq!(status, StatusCode::OK, "{label}: {text}");
    let error = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|value| value["type"] == "error")
        .unwrap_or_else(|| panic!("no error event in {text}"));
    assert_eq!(error["code"], "stream_broken", "{label}: {text}");
    assert!(!text.contains("PONG"), "{label}: {text}");
    assert!(!credential_disabled(&server.url()).await);
}

#[tokio::test]
async fn bridge_denial_inside_a_chat_stream_becomes_a_transient_server_error() {
    assert_chat_in_stream_failure_is_a_502(DENIED_IN_STREAM[Wire::Chat.index()], "denied").await;
}

#[tokio::test]
async fn bridge_rate_limit_inside_a_chat_stream_becomes_a_transient_server_error() {
    assert_chat_in_stream_failure_is_a_502(
        RATE_LIMITED_IN_STREAM[Wire::Chat.index()],
        "rate limited",
    )
    .await;
}

#[tokio::test]
async fn bridge_denial_inside_a_responses_stream_is_relayed_after_a_200() {
    assert_responses_in_stream_failure_is_a_200_with_an_error_event(
        DENIED_IN_STREAM[Wire::Responses.index()],
        "denied",
    )
    .await;
}

#[tokio::test]
async fn bridge_rate_limit_inside_a_responses_stream_is_relayed_after_a_200() {
    assert_responses_in_stream_failure_is_a_200_with_an_error_event(
        RATE_LIMITED_IN_STREAM[Wire::Responses.index()],
        "rate limited",
    )
    .await;
}

/// An expired login is a refreshable auth error, but an api_key leg has
/// nothing to refresh, so llmux2 applies it the same way as a refusal: the
/// buyer gets a 429 and the credential is closed by an auth park.
async fn assert_expired_login_closes_the_credential(wire: Wire) {
    let (_dir, server, _upstream, calls) =
        gateway(failure(StatusCode::UNAUTHORIZED, EXPIRED_401), wire, false).await;
    let (status, text) = send(&server.url(), wire.path(), &wire.request(false)).await;
    assert_eq!(*calls.lock().unwrap(), 1, "{text}");
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{wire:?}: {text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value["error"]["code"], "rate_limit_exceeded",
        "{wire:?}: {text}"
    );
    assert_auth_park_closes_the_credential(&server, &calls, wire, &text).await;
}

#[tokio::test]
async fn expired_login_before_stream_is_reported_as_a_rate_limit_and_closes_the_credential_on_responses(
) {
    assert_expired_login_closes_the_credential(Wire::Responses).await;
}

#[tokio::test]
async fn expired_login_before_stream_is_reported_as_a_rate_limit_and_closes_the_credential_on_chat()
{
    assert_expired_login_closes_the_credential(Wire::Chat).await;
}
