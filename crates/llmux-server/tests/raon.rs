use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

#[derive(Default)]
struct RaonMock {
    calls: AtomicUsize,
}

async fn chat(State(mock): State<Arc<RaonMock>>, headers: HeaderMap, body: Bytes) -> Response {
    mock.calls.fetch_add(1, Ordering::SeqCst);
    assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-raon-key");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["model"], "raon-1-mini");
    if request["stream"] == true {
        assert_eq!(request["stream_options"]["include_usage"], true);
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            concat!(
                "data: {\"id\":\"chatcmpl-raon\",\"model\":\"raon-1-mini\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"synthetic reasoning\"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-raon\",\"model\":\"raon-1-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"visible answer\"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-raon\",\"model\":\"raon-1-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"id\":\"chatcmpl-raon\",\"model\":\"raon-1-mini\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":20,\"total_tokens\":23}}\n\n",
                "data: [DONE]\n\n",
            ),
        )
            .into_response();
    }
    Json(json!({
        "id":"chatcmpl-raon",
        "object":"chat.completion",
        "created":1,
        "model":"raon-1-mini",
        "choices":[{
            "index":0,
            "message":{
                "role":"assistant",
                "content":"visible answer",
                "reasoning":"synthetic reasoning"
            },
            "finish_reason":"stop"
        }],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
    }))
    .into_response()
}

fn config(upstream: &str, stream: bool) -> String {
    std::env::set_var("RAON_TEST_CLIENT_KEY", "synthetic-client-key");
    std::env::set_var("RAON_TEST_UPSTREAM_KEY", "synthetic-raon-key");
    format!(
        r#"
[server]
client_keys = ["env:RAON_TEST_CLIENT_KEY"]
[[credentials]]
id = "raon"
kind = "api_key"
provider = "openai_compat"
key = "env:RAON_TEST_UPSTREAM_KEY"
[[models]]
name = "raon-mini"
{}
[[models.deployments]]
id = "raon-mini"
credential = "raon"
base_url = "{}/v1"
upstream_model = "raon-1-mini"
"#,
        if stream {
            "capabilities = { stream = true }"
        } else {
            ""
        },
        upstream
    )
}

async fn gateway(config: &str) -> TestServer {
    TestServer::start(
        llmux_server::app(RuntimeConfig::parse(config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn post_chat(gateway: &TestServer, outbound: Value) -> http::Response<axum::body::Body> {
    let request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-client-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&outbound).unwrap(),
        )))
        .unwrap();
    Client::builder(TokioExecutor::new())
        .build_http()
        .request(request)
        .await
        .unwrap()
        .map(axum::body::Body::new)
}

async fn mock() -> (Arc<RaonMock>, TestServer) {
    let mock = Arc::new(RaonMock::default());
    let upstream = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(chat))
            .with_state(mock.clone()),
    )
    .await
    .unwrap();
    (mock, upstream)
}

#[tokio::test]
async fn raon_chat_completions_loopback_uses_the_exact_model_and_preserves_reasoning() {
    let (mock, upstream) = mock().await;
    let gateway = gateway(&config(&upstream.url(), false)).await;
    let response = post_chat(
        &gateway,
        json!({"model":"raon-mini","messages":[{"role":"user","content":"hi"}]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["model"], "raon-1-mini");
    assert_eq!(body["choices"][0]["message"]["content"], "visible answer");
    assert_eq!(
        body["choices"][0]["message"]["reasoning"],
        "synthetic reasoning"
    );
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens":3,"completion_tokens":2,"total_tokens":5})
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn raon_sse_loopback_preserves_reasoning_deltas_and_terminal_usage() {
    let (mock, upstream) = mock().await;
    let gateway = gateway(&config(&upstream.url(), true)).await;
    let response = post_chat(
        &gateway,
        json!({
            "model":"raon-mini",
            "messages":[{"role":"user","content":"hi"}],
            "stream":true,
            "stream_options":{"include_usage":true}
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let mut data: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(data.pop(), Some("[DONE]"));
    let chunks: Vec<Value> = data
        .into_iter()
        .map(|chunk| serde_json::from_str(chunk).unwrap())
        .collect();
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["choices"][0]["delta"]["reasoning"] == "synthetic reasoning"),
        "{text}"
    );
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["choices"][0]["delta"]["content"] == "visible answer"),
        "{text}"
    );
    let usage = chunks
        .iter()
        .rev()
        .find_map(|chunk| chunk.get("usage").filter(|usage| usage.is_object()));
    assert_eq!(
        usage,
        Some(&json!({"prompt_tokens":3,"completion_tokens":20,"total_tokens":23})),
        "{text}"
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}
