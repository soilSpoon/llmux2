//! Replay comparison for the character filter, through the real gateway
//! streaming path. No provider is called: a mock upstream replays recorded
//! SSE events with a fixed pace, and the client records when each event
//! arrives. Run with `--nocapture`; every measurement is printed as JSON.
//!
//! ```text
//! cargo test -p llmux-server --test char_filter_replay -- --nocapture
//! ```
use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use futures_util::stream;
use http::{header, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

/// One recorded upstream event: the text delta and the pace before it.
const REPLAY: &[(&str, u64)] = &[
    ("안녕하세요. ", 0),
    ("오늘은 中", 40),
    ("文과 한글을 ", 40),
    ("섞어서 설명합니다. ", 40),
    ("이름은 闲", 40),
    ("鱼이고, 코드는:\n", 40),
    ("```python\nprint('中')\n```", 40),
    ("\n다시 산문 中", 40),
    ("文 끝.", 40),
];

#[derive(Clone)]
struct Mock {
    /// Instant each upstream chunk was written, in microseconds since the
    /// request arrived.
    sent: Arc<Mutex<Vec<(u64, &'static str)>>>,
}

async fn upstream(State(mock): State<Mock>, body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["stream"], true);
    let began = std::time::Instant::now();
    let sent = Arc::clone(&mock.sent);
    let stream = stream::unfold(0usize, move |index| {
        let began = began;
        let sent = Arc::clone(&sent);
        async move {
            let (text, pause) = REPLAY.get(index)?;
            tokio::time::sleep(Duration::from_millis(*pause)).await;
            let text = *text;
            sent.lock()
                .unwrap()
                .push((began.elapsed().as_micros() as u64, text));
            let event = json!({
                "id": "c", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
            });
            let frame = format!("data: {event}\n\n");
            let next = index + 1;
            let frame = if next == REPLAY.len() {
                format!(
                    "{frame}data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                )
            } else {
                frame
            };
            Some((Ok::<_, Infallible>(Bytes::from(frame)), next))
        }
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

async fn run(filters: &'static str) -> Value {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(Mock {
                sent: Arc::clone(&sent),
            }),
    )
    .await
    .unwrap();
    let upstream_url = remote.url();
    let dir = tempfile::tempdir().unwrap();
    for (file, value) in [("owner", "owner-key"), ("admin", "admin-key")] {
        std::fs::write(dir.path().join(file), value).unwrap();
    }
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/owner"]
dashboard_key = "file:{dir}/admin"
{filters}
[[models]]
name = "m"
capabilities = {{ stream = true, max_context = 100000 }}
[[models.deployments]]
id = "dep"
auth = "none"
provider = "openai_compat"
base_url = "{upstream_url}/v1"
upstream_model = "up"
"#,
        dir = dir.path().display()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let gateway_url = gateway.url();

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let began = std::time::Instant::now();
    let response = client
        .request(
            Request::post(format!("{gateway_url}/v1/chat/completions"))
                .header(header::AUTHORIZATION, "Bearer owner-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":"m","stream":true,"messages":[{"role":"user","content":"Hello"}]}).to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut arrivals = Vec::new();
    let mut text = String::new();
    let mut first_content_us = None;
    let mut finish_us = None;
    while let Some(frame) = body.frame().await {
        let at = began.elapsed().as_micros() as u64;
        let data = frame.unwrap().into_data().unwrap();
        let chunk = String::from_utf8(data.to_vec()).unwrap();
        for line in chunk.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if data == "[DONE]" {
                finish_us = Some(at);
                continue;
            }
            let value: Value = serde_json::from_str(data).unwrap();
            let delta = value["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("");
            if !delta.is_empty() && first_content_us.is_none() {
                first_content_us = Some(at);
            }
            text.push_str(delta);
            arrivals.push(json!({"at_us": at, "text": delta}));
        }
    }
    let status = client
        .request(
            Request::get(format!("{gateway_url}/admin/status"))
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status: Value =
        serde_json::from_slice(&status.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sent = sent.lock().unwrap().clone();
    // Events pair up by order: the filter changes a delta's text, never
    // merges or drops an event. So one lag per upstream chunk is the time
    // from the upstream write to the client's arrival of the same event.
    // The trailing `finish_reason` chunk carries an empty delta; it is
    // counted but not paired with a content chunk.
    let trailing = arrivals.iter().filter(|a| a["text"] == "").count();
    let content = arrivals
        .iter()
        .filter(|a| a["text"] != "")
        .collect::<Vec<_>>();
    assert_eq!(
        content.len(),
        REPLAY.len(),
        "one client event per upstream event"
    );
    assert_eq!(trailing, 1, "exactly one trailing finish event");
    assert_eq!(sent.len(), REPLAY.len());
    let lags = content
        .iter()
        .zip(&sent)
        .map(|(arrival, (sent_at, text))| {
            let at = arrival["at_us"].as_u64().unwrap();
            json!({"upstream_text": text, "client_text": arrival["text"], "lag_us": at - sent_at})
        })
        .collect::<Vec<_>>();
    json!({
        "filter": filters,
        "text": text,
        // The replay text contains only these two banned characters.
        "banned_left": text.chars().filter(|c| matches!(c, '中' | '文')).count(),
        "first_content_us": first_content_us,
        "finish_us": finish_us,
        "arrivals": arrivals,
        "lag": lags,
        "status_char_filter": status["char_filter"],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_off_and_on() {
    let off = run("").await;
    let on = run("[[server.char_filters]]\nmodels = [\"m\"]\nnames = [\"闲鱼\"]\n").await;
    println!("REPLAY {}", json!({"off": off, "on": on}));
    // The comparison itself: the same upstream events, two outputs.
    assert!(
        off["banned_left"].as_u64().unwrap() > 0,
        "off must still carry banned characters"
    );
    // Only the `中` inside the fenced code block survives the filter.
    assert_eq!(on["banned_left"], 1);
    assert!(on["text"].as_str().unwrap().contains("闲鱼"));
    assert!(on["text"].as_str().unwrap().contains("print('中')"));
    assert_eq!(on["status_char_filter"][0]["removed_chars"], 4);
}
