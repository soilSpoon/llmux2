//! The character filter through the real gateway: off by default, on for one
//! model or one key, with the proper-noun exception and the per-request
//! counters.
use axum::{
    body::{Body, Bytes},
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use futures_util::stream;
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
};

/// Chunks the mock upstream sends, split so that a fence and a name straddle
/// events.
const CHUNKS: [&str; 7] = [
    "안녕하세요. ",
    "중국어 中",
    "국 어",
    "제 이름은 闲",
    "鱼 입니다. ",
    "코드:\n``",
    "`python\n중문 = 1\n```\n끝 😀",
];

#[derive(Clone)]
struct Mock {
    calls: Arc<Mutex<usize>>,
}

async fn upstream(State(mock): State<Mock>, body: Bytes) -> Response {
    *mock.calls.lock().unwrap() += 1;
    let request: Value = serde_json::from_slice(&body).unwrap();
    if request["stream"] != true {
        return (
            StatusCode::BAD_REQUEST,
            format!("stream={}", request["stream"]),
        )
            .into_response();
    }
    let json_mode = request["response_format"]["type"] == "json_object";
    let owned_chunks;
    let chunks: &[&str] = if json_mode {
        owned_chunks = ["{\"quote\":\"He said \\\"中文\\\"\",\"value\":\"中\"}"];
        &owned_chunks
    } else {
        &CHUNKS
    };
    let events = chunks
        .iter()
        .map(|chunk| {
            format!(
                "data: {}\n\n",
                json!({"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":chunk},"finish_reason":null}]})
            )
        })
        .chain([
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned(),
            "data: [DONE]\n\n".to_owned(),
        ])
        .collect::<Vec<_>>()
        .concat();
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream::once(async move {
            Ok::<_, Infallible>(Bytes::from(events))
        })),
    )
        .into_response()
}

/// The config text with key file paths removed, for a failure message.
fn redact(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.contains("file:") {
                "<secret reference>"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn config(url: &str, dir: &std::path::Path, filters: &str) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("admin", "admin-key"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]
dashboard_key = "file:{dir}/admin"
request_timeout_ms = 4000
{filters}
[[models]]
name = "filtered-model"
capabilities = {{ stream = true, max_context = 100000 }}
[[models.deployments]]
id = "dep"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up"
[[models]]
name = "plain-model"
capabilities = {{ stream = true, max_context = 100000 }}
[[models.deployments]]
id = "dep-plain"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up"
"#
    )
}

/// Returns the upstream too: dropping it would stop the mock server.
async fn fixture(filters: &str) -> (tempfile::TempDir, TestServer, TestServer, Arc<Mutex<usize>>) {
    let calls = Arc::new(Mutex::new(0));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(Mock {
                calls: Arc::clone(&calls),
            }),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let filters = filters.replace("{dir}", &dir.path().display().to_string());
    let text = config(&remote.url(), dir.path(), &filters);
    let config =
        RuntimeConfig::parse(&text).unwrap_or_else(|err| panic!("{}: {err}", redact(&text)));
    let app = llmux_server::app(config).await.unwrap();
    let gateway = TestServer::start(app).await.unwrap();
    (dir, remote, gateway, calls)
}

async fn stream_chat(gateway: &str, key: &str, model: &str) -> (StatusCode, String) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/v1/chat/completions"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":model,"stream":true,"messages":[{"role":"user","content":"Hello"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// Concatenates the `delta.content` of every chunk in a raw SSE body.
fn content(body: &str) -> String {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| {
            serde_json::from_str::<Value>(data).unwrap()["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

async fn status(gateway: &str) -> Value {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::get(format!("{gateway}/admin/status"))
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

const OFF: &str = "";

/// The filter turned on for one model, by name.
const BY_MODEL: &str = r#"
[[server.char_filters]]
models = ["filtered-model"]
names = ["闲鱼"]
"#;

/// The filter turned on for one key only.
const BY_KEY: &str = r#"
[[server.char_filters]]
key = "file:{dir}/ci"
"#;

#[tokio::test]
async fn off_by_default_the_response_is_untouched() {
    let (_dir, _remote, gateway, calls) = fixture(OFF).await;
    let (status_code, body) = stream_chat(&gateway.url(), "owner-key", "filtered-model").await;
    assert_eq!(
        status_code,
        StatusCode::OK,
        "{body} calls={}",
        calls.lock().unwrap()
    );
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(status(&gateway.url()).await["char_filter"], json!([]));
}

#[tokio::test]
async fn on_for_one_model_banned_characters_are_removed_and_the_rest_kept() {
    let (_dir, _remote, gateway, calls) = fixture(BY_MODEL).await;
    let (status_code, body) = stream_chat(&gateway.url(), "owner-key", "filtered-model").await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(
        content(&body),
        "안녕하세요. 중국어 국 어제 이름은 闲鱼 입니다. 코드:\n```python\n중문 = 1\n```\n끝 😀"
    );
    // The same request for an unlisted model is untouched.
    let (_, plain) = stream_chat(&gateway.url(), "owner-key", "plain-model").await;
    assert_eq!(content(&plain), CHUNKS.concat());
    assert_eq!(
        *calls.lock().unwrap(),
        2,
        "one upstream call per request, no regeneration"
    );
    let rows = status(&gateway.url()).await["char_filter"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["model"], "filtered-model");
    assert_eq!(rows[0]["violating_requests"], 1);
    assert_eq!(rows[0]["removed_chars"], 1);
    assert!(rows[0]["key"].as_str().unwrap().starts_with("key_"));
}

#[tokio::test]
async fn on_for_one_key_other_keys_are_untouched() {
    let (_dir, _remote, gateway, _calls) = fixture(BY_KEY).await;
    let (_, owner) = stream_chat(&gateway.url(), "owner-key", "filtered-model").await;
    assert_eq!(content(&owner), CHUNKS.concat());
    let (_, ci) = stream_chat(&gateway.url(), "ci-key", "filtered-model").await;
    assert_eq!(
        content(&ci),
        "안녕하세요. 중국어 국 어제 이름은  입니다. 코드:\n```python\n중문 = 1\n```\n끝 😀"
    );
}

#[tokio::test]
async fn rejected_unknown_models_do_not_create_metric_rows() {
    let (_dir, _remote, gateway, _calls) = fixture(BY_KEY).await;
    let (status_code, _body) = stream_chat(&gateway.url(), "ci-key", "unknown-model").await;
    assert_ne!(status_code, StatusCode::OK);
    assert_eq!(status(&gateway.url()).await["char_filter"], json!([]));
}

#[tokio::test]
async fn an_explicitly_empty_models_list_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    let base = config("http://127.0.0.1:9", dir.path(), OFF);
    let text = base + "[[server.char_filters]]\nmodels = []\n";
    assert!(RuntimeConfig::parse(&text).is_ok());
}

#[tokio::test]
async fn json_mode_content_is_not_filtered() {
    let (_dir, _remote, gateway, _calls) = fixture(BY_MODEL).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer owner-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({
                        "model":"filtered-model",
                        "stream":true,
                        "response_format":{"type":"json_object"},
                        "messages":[{"role":"user","content":"Return JSON"}]
                    })
                    .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert_eq!(
        content(&body),
        "{\"quote\":\"He said \\\"中文\\\"\",\"value\":\"中\"}"
    );
}

#[tokio::test]
async fn an_unmatched_or_malformed_filter_entry_is_rejected_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let base = config("http://127.0.0.1:9", dir.path(), OFF);
    // A secret that exists but is not a client key.
    std::fs::write(dir.path().join("stranger"), "stranger-key").unwrap();
    let stranger = format!("{}/stranger", dir.path().display());
    let stranger_filter = format!("[[server.char_filters]]\nkey = \"file:{stranger}\"\n");
    for (filters, message) in [
        ("[[server.char_filters]]\nmodels = [\"\"]\n", "nonempty"),
        (stranger_filter.as_str(), "client_keys"),
        (
            "[[server.char_filters]]\nnames = [\"123456789\"]\n",
            "1 to 8",
        ),
        (
            "[[server.char_filters]]\nnames = [\"ok\"]\n",
            "models list or a key",
        ),
    ] {
        let text = base.clone() + filters;
        let error = RuntimeConfig::parse(&text).err().unwrap().to_string();
        assert!(error.contains(message), "{message}: {error}");
    }
}
