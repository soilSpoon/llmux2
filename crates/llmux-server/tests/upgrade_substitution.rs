use axum::{body::Bytes, extract::State, response::IntoResponse, routing::post, Json, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    fs,
    sync::{Arc, Mutex},
};

#[tokio::test]
async fn explicit_upgrade_supply_waits_behind_same_version_and_is_logged() {
    async fn exact_limited(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        seen.lock()
            .unwrap()
            .push(body["model"].as_str().unwrap().to_owned());
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"synthetic exact capacity"}})),
        )
    }
    async fn upgrade_ok(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        seen.lock()
            .unwrap()
            .push(body["model"].as_str().unwrap().to_owned());
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
    }
    let exact_seen = Arc::new(Mutex::new(Vec::new()));
    let upgrade_seen = Arc::new(Mutex::new(Vec::new()));
    let exact = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(exact_limited))
            .with_state(exact_seen.clone()),
    )
    .await
    .unwrap();
    let upgrade = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upgrade_ok))
            .with_state(upgrade_seen.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let log_path = dir.path().join("requests.jsonl");
    let config = format!(
        r#"
[server]
client_keys = ["file:{}/client"]
request_log = "{}"
[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "exact"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "muse-spark-1.2"
priority = 0
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "muse-spark-1.3"
priority = -10
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir.path().display(),
        log_path.display(),
        exact.url(),
        upgrade.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":"muse-spark-1.2","messages":[{"role":"user","content":"hi"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    assert_eq!(*exact_seen.lock().unwrap(), ["muse-spark-1.2"]);
    assert_eq!(*upgrade_seen.lock().unwrap(), ["muse-spark-1.3"]);
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect::<Vec<Value>>();
        if rows.len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["model"], "muse-spark-1.2");
    assert_eq!(rows[0]["upstream_model"], "muse-spark-1.3");
    assert_eq!(rows[0]["legs"][0]["upstream_model"], "muse-spark-1.2");
    assert_eq!(rows[0]["legs"][1]["upstream_model"], "muse-spark-1.3");
}
