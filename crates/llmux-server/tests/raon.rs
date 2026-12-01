use axum::{extract::State, response::{IntoResponse, Response}, routing::post, Json, Router};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};

#[derive(Default)]
struct RaonMock { calls: AtomicUsize }

async fn chat(State(mock): State<Arc<RaonMock>>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    mock.calls.fetch_add(1, Ordering::SeqCst);
    assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-raon-key");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["model"], "raon-1-mini");
    Json(json!({
        "id":"chatcmpl-raon","object":"chat.completion","created":1,"model":"raon-1-mini",
        "choices":[{"index":0,"message":{"role":"assistant","content":"visible answer","reasoning":"synthetic reasoning"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
    })).into_response()
}

#[tokio::test]
async fn raon_chat_completions_loopback_uses_the_exact_model_and_preserves_reasoning() {
    let mock = Arc::new(RaonMock::default());
    let upstream = TestServer::start(Router::new().route("/v1/chat/completions", post(chat)).with_state(mock.clone())).await.unwrap();
    let config = format!(r#"
[server]
client_keys = ["literal-client-key"]
[[credentials]]
id = "raon"
kind = "api_key"
provider = "openai_compat"
key = "synthetic-raon-key"
[[models]]
name = "raon-mini"
[[models.deployments]]
id = "raon-mini"
credential = "raon"
base_url = "{}/v1"
upstream_model = "raon-1-mini"
"#, upstream.url());
    let gateway = TestServer::start(llmux_server::app(RuntimeConfig::parse(&config).unwrap()).await.unwrap()).await.unwrap();
    let request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer literal-client-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(serde_json::to_vec(&json!({"model":"raon-mini","messages":[{"role":"user","content":"hi"}]})).unwrap())).unwrap();
    let response = Client::builder(TokioExecutor::new()).build_http().request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["model"], "raon-1-mini");
    assert_eq!(body["choices"][0]["message"]["content"], "visible answer");
    assert_eq!(body["choices"][0]["message"]["reasoning"], "synthetic reasoning");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}
