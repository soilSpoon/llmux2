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

// 2026-11-30 review blocker: eligible free candidates, exact then upgrade,
// must precede billed candidates of either class.
#[tokio::test]
async fn free_exact_then_free_upgrade_then_billed_exact_then_billed_upgrade() {
    use axum::extract::OriginalUri;
    async fn limited(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        OriginalUri(uri): OriginalUri,
        Json(_body): Json<Value>,
    ) -> impl IntoResponse {
        seen.lock().unwrap().push(uri.path().to_owned());
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"synthetic capacity"}})),
        )
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TestServer::start(
        Router::new()
            .fallback(post(limited))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "exact-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-free"
upstream_model = "muse-spark-1.2"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = 5
[[models.deployments]]
id = "exact-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-billed"
upstream_model = "muse-spark-1.2"
billing = "billed"
priority = 0
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/upgrade-free"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = -10
[[models.deployments]]
id = "upgrade-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/upgrade-billed"
upstream_model = "muse-spark-1.3"
billing = "billed"
priority = -20
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir = dir.path().display(),
        url = upstream.url()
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
    // Every leg rate-limits, so the client sees the upstream 429 (or the
    // exhausted 503) only after all four classes were tried.
    assert!(
        matches!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ),
        "{}",
        response.status()
    );
    response.into_body().collect().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/exact-free/chat/completions",
            "/upgrade-free/chat/completions",
            "/exact-billed/chat/completions",
            "/upgrade-billed/chat/completions",
        ]
    );
}

// 2026-11-30 review: discovery and free-only admission must see an upgrade-only
// model, not just routing.
#[tokio::test]
async fn upgrade_only_model_is_listed_and_admitted_for_a_free_only_key() {
    async fn ok(Json(body): Json<Value>) -> impl IntoResponse {
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
    }
    let upstream = TestServer::start(Router::new().route("/v1/chat/completions", post(ok)))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
[[server.key_policies]]
key = "file:{dir}/client"
free_only = true
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir = dir.path().display(),
        url = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let listed = client
        .request(
            Request::get(format!("{}/v1/models", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let body = listed.into_body().collect().await.unwrap().to_bytes();
    let models: Value = serde_json::from_slice(&body).unwrap();
    let ids: Vec<&str> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"muse-spark-1.2"), "{ids:?}");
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
}

// 2026-11-30 review: the context preflight must use the upgrade supply's own
// limit, not generic exhaustion, and must skip a supply leg that cannot fit.
#[tokio::test]
async fn upgrade_supply_context_limit_is_reported_and_roomier_supply_serves() {
    use axum::extract::OriginalUri;
    async fn ok(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        OriginalUri(uri): OriginalUri,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        seen.lock().unwrap().push(uri.path().to_owned());
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
    }
    fn config(root: &std::path::Path, legs: &str) -> String {
        fs::write(root.join("client"), "synthetic-client").unwrap();
        format!(
            r#"
[server]
client_keys = ["file:{dir}/client"]
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
{legs}
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
            dir = root.display()
        )
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TestServer::start(Router::new().fallback(post(ok)).with_state(seen.clone()))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let small_only = config(
        dir.path(),
        &format!(
            r#"[[models.deployments]]
id = "small"
auth = "none"
provider = "openai_compat"
base_url = "{}/small"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
max_context = 64
"#,
            upstream.url()
        ),
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&small_only).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let request_body =
        json!({"model":"muse-spark-1.2","messages":[{"role":"user","content":"x".repeat(4000)}]});
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(request_body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error_body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(error_body.to_vec()).unwrap();
    assert!(text.contains("context_length_exceeded"), "{text}");
    assert!(text.contains("64 tokens"), "{text}");
    assert!(seen.lock().unwrap().is_empty());

    let dir = tempfile::tempdir().unwrap();
    let roomy = config(
        dir.path(),
        &format!(
            r#"[[models.deployments]]
id = "small"
auth = "none"
provider = "openai_compat"
base_url = "{}/small"
upstream_model = "muse-spark-1.3"
billing = "free"
priority = 0
max_context = 64
[[models.deployments]]
id = "large"
auth = "none"
provider = "openai_compat"
base_url = "{}/large"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = 1
max_context = 32000
"#,
            upstream.url(),
            upstream.url()
        ),
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&roomy).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(request_body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    assert_eq!(*seen.lock().unwrap(), ["/large/chat/completions"]);
}

// 2026-11-30 review: an owned-subscription upgrade must not outrank an exact
// billed deployment.
#[tokio::test]
async fn owned_subscription_upgrade_waits_behind_a_billed_exact_leg() {
    use axum::extract::OriginalUri;
    async fn limited(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        OriginalUri(uri): OriginalUri,
        Json(_body): Json<Value>,
    ) -> impl IntoResponse {
        seen.lock().unwrap().push(uri.path().to_owned());
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"synthetic capacity"}})),
        )
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TestServer::start(
        Router::new()
            .fallback(post(limited))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    fs::write(dir.path().join("ag"), "synthetic-upstream").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
[[credentials]]
id = "ag"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/ag"
[[subscription_guards]]
credential = "ag"
concurrent = 1
rpm = 60
rph = 600
rpd = 1000
[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "exact-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-billed"
upstream_model = "muse-spark-1.2"
billing = "billed"
priority = 5
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade-owned"
credential = "ag"
base_url = "{url}/upgrade-owned"
upstream_model = "muse-spark-1.3"
billing = "owned_subscription"
priority = -10
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir = dir.path().display(),
        url = upstream.url()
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
    response.into_body().collect().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/exact-billed/chat/completions",
            "/upgrade-owned/chat/completions",
        ]
    );
}

// 2026-11-30 review: the deferred stream log must keep both model names.
#[tokio::test]
async fn streamed_upgrade_logs_requested_and_supplied_model() {
    async fn sse(Json(body): Json<Value>) -> impl IntoResponse {
        assert_eq!(body["model"], "muse-spark-1.3");
        (
            [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            ),
        )
            .into_response()
    }
    let upstream = TestServer::start(Router::new().route("/v1/chat/completions", post(sse)))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let log_path = dir.path().join("requests.jsonl");
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
request_log = "{log}"
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir = dir.path().display(),
        log = log_path.display(),
        url = upstream.url()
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
                    json!({"model":"muse-spark-1.2","stream":true,"messages":[{"role":"user","content":"hi"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    let mut rows: Vec<Value> = Vec::new();
    for _ in 0..100 {
        rows = fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["model"], "muse-spark-1.2");
    assert_eq!(rows[0]["upstream_model"], "muse-spark-1.3");
}

// 2026-11-30 review: a free-only key whose billed_allow names the upgrade-only
// request model reaches its billed supply, and listing follows the same rule.
#[tokio::test]
async fn billed_allow_admits_an_upgrade_only_model_through_a_billed_supply() {
    async fn ok(Json(body): Json<Value>) -> impl IntoResponse {
        assert_eq!(body["model"], "muse-spark-1.3");
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
    }
    let upstream = TestServer::start(Router::new().route("/v1/chat/completions", post(ok)))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
[[server.key_policies]]
key = "file:{dir}/client"
free_only = true
billed_allow = ["muse-spark-1.2"]
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "muse-spark-1.3"
billing = "billed"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        dir = dir.path().display(),
        url = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let listed = client
        .request(
            Request::get(format!("{}/v1/models", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let body = listed.into_body().collect().await.unwrap().to_bytes();
    let models: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "muse-spark-1.2"),
        "{models}"
    );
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
}

fn deepseek_order_config(
    root: &std::path::Path,
    url: &str,
    request: &str,
    supply: &str,
    free_only: bool,
) -> String {
    fs::write(root.join("client"), "synthetic-client").unwrap();
    let policy = if free_only {
        format!(
            "[[server.key_policies]]\nkey = \"file:{}/client\"\nfree_only = true\n",
            root.display()
        )
    } else {
        String::new()
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
{policy}
[[models]]
name = "{request}"
[[models.deployments]]
id = "exact-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-free"
upstream_model = "{request}"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = 1
[[models.deployments]]
id = "exact-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-billed"
upstream_model = "{request}"
billing = "billed"
priority = 0
[[models]]
name = "{supply}"
[[models.deployments]]
id = "upgrade-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/upgrade"
upstream_model = "{supply}"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = 0
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
supply_deployments = ["upgrade-free"]
"#,
        dir = root.display(),
        policy = policy,
        request = request,
        supply = supply,
        url = url
    )
}

async fn deepseek_order_gateway(config: &str) -> (TestServer, Arc<Mutex<Vec<String>>>, TestServer) {
    use axum::extract::OriginalUri;
    async fn exact_limited_or_upgrade_ok(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        OriginalUri(uri): OriginalUri,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        seen.lock().unwrap().push(uri.path().to_owned());
        if uri.path().starts_with("/exact") {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"synthetic exact capacity"}})),
            )
                .into_response();
        }
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
        .into_response()
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TestServer::start(
        Router::new()
            .fallback(post(exact_limited_or_upgrade_ok))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let config = config.replace("{UPSTREAM}", &upstream.url());
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    (gateway, seen, upstream)
}

async fn post_chat(gateway: &TestServer, model: &str) -> StatusCode {
    let client = Client::builder(TokioExecutor::new()).build_http();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer synthetic-client")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":model,"messages":[{"role":"user","content":"hi"}]}).to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    response.into_body().collect().await.unwrap();
    status
}

#[tokio::test]
async fn approved_deepseek_same_version_precedes_free_upgrade_for_every_direction() {
    for (request, supply) in [
        ("deepseek-v4-flash", "deepseek-v4-flash-0731"),
        ("deepseek-v4-flash", "deepseek-v4.1-flash"),
        ("deepseek-v4-flash", "deepseek-v4.1-flash-1017"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash-1017"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = deepseek_order_config(dir.path(), "{UPSTREAM}", request, supply, false);
        let (gateway, seen, _upstream) = deepseek_order_gateway(&config).await;
        assert_eq!(post_chat(&gateway, request).await, StatusCode::OK);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "/exact-free/chat/completions".to_owned(),
                "/exact-billed/chat/completions".to_owned(),
                "/upgrade/chat/completions".to_owned(),
            ],
            "{request} <- {supply} must try exact before free upgrade"
        );
    }
}

#[tokio::test]
async fn approved_deepseek_free_only_skips_billed_exact_and_uses_free_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let config = deepseek_order_config(
        dir.path(),
        "{UPSTREAM}",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-1017",
        true,
    );
    let (gateway, seen, _upstream) = deepseek_order_gateway(&config).await;
    assert_eq!(
        post_chat(&gateway, "deepseek-v4.1-flash").await,
        StatusCode::OK
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/exact-free/chat/completions".to_owned(),
            "/upgrade/chat/completions".to_owned(),
        ]
    );
}

/// RFC 3339 UTC stamp of `now + hours`, for a deployment's `expires_at`.
fn hours_from_now(hours: u64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + hours;
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let days = i64::try_from(secs / 86_400).unwrap();
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let secs_of_day = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    )
}

/// The request-log rows, once the one row of a single request is written.
async fn logged_rows(log_path: &std::path::Path) -> Vec<Value> {
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = fs::read_to_string(log_path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect::<Vec<Value>>();
        if rows.len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    rows
}

/// An upgrade pair whose supply leg lapses within a day, on two synthetic
/// upstreams that record the model each was asked for.
struct DrainingUpgradePair {
    exact_seen: Arc<Mutex<Vec<String>>>,
    upgrade_seen: Arc<Mutex<Vec<String>>>,
    _exact: TestServer,
    _upgrade: TestServer,
    gateway: TestServer,
    /// Kept alive for the request log, which is written after the response.
    _dir: tempfile::TempDir,
    log_path: std::path::PathBuf,
}

impl DrainingUpgradePair {
    /// `exact_closed` gives the exact leg a credential that starts
    /// disabled in config, which closes the leg without removing it.
    async fn start(exact_closed: bool) -> Self {
        async fn ok(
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
                .route("/v1/chat/completions", post(ok))
                .with_state(exact_seen.clone()),
        )
        .await
        .unwrap();
        let upgrade = TestServer::start(
            Router::new()
                .route("/v1/chat/completions", post(ok))
                .with_state(upgrade_seen.clone()),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("client"), "synthetic-client").unwrap();
        let log_path = dir.path().join("requests.jsonl");
        fs::write(dir.path().join("exact-closed"), "synthetic-exact-closed").unwrap();
        let config = format!(
            r#"
[server]
client_keys = ["file:{dir}/client"]
request_log = "{log}"
{exact_credential}
[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "exact"
{exact_credential_ref}
{exact_provider}
base_url = "{exact}/v1"
upstream_model = "muse-spark-1.2"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
priority = 0
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "upgrade"
auth = "none"
provider = "openai_compat"
base_url = "{upgrade}/v1"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
expires_at = {expiry}
priority = 10
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
            dir = dir.path().display(),
            log = log_path.display(),
            exact = exact.url(),
            upgrade = upgrade.url(),
            expiry = hours_from_now(23),
            exact_credential = if exact_closed {
                format!(
                    "[[credentials]]\nid = \"exact-closed\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}/exact-closed\"\ndisabled = true\n",
                    dir.path().display()
                )
            } else {
                String::new()
            },
            exact_credential_ref = if exact_closed {
                "credential = \"exact-closed\""
            } else {
                "auth = \"none\""
            },
            exact_provider = if exact_closed {
                ""
            } else {
                "provider = \"openai_compat\"\n"
            },
        );
        let gateway = TestServer::start(
            llmux_server::app(RuntimeConfig::parse(&config).unwrap())
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        Self {
            exact_seen,
            upgrade_seen,
            _exact: exact,
            _upgrade: upgrade,
            gateway,
            _dir: dir,
            log_path,
        }
    }

    /// One chat request for the requested model; the response status.
    async fn post(&self) -> StatusCode {
        let client = Client::builder(TokioExecutor::new()).build_http();
        let response = client
            .request(
                Request::post(format!("{}/v1/chat/completions", self.gateway.url()))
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
        let status = response.status();
        response.into_body().collect().await.unwrap();
        status
    }
}

/// 2026-11-30 decision (MODEL-IDENTITY-RULES.md, as the Chief of Staff
/// quoted it): "같은 버전 공급이 있으면 그쪽이 먼저이고, 상위 버전은
/// 그다음 순서다." Same-version supply goes first and a higher version
/// comes next. The drain-before-expiry promotion orders legs only among
/// candidates of the same exactness, so an upgrade leg that lapses within
/// a day still waits behind a same-version leg, and is not called.
#[tokio::test]
async fn same_version_supply_precedes_an_upgrade_leg_expiring_within_a_day() {
    let pair = DrainingUpgradePair::start(false).await;
    assert_eq!(pair.post().await, StatusCode::OK);
    assert_eq!(
        *pair.exact_seen.lock().unwrap(),
        ["muse-spark-1.2"],
        "the same-version leg serves the request"
    );
    assert_eq!(
        *pair.upgrade_seen.lock().unwrap(),
        Vec::<String>::new(),
        "the upgrade leg that lapses within a day is not called"
    );
    let rows = logged_rows(&pair.log_path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["model"], "muse-spark-1.2");
    assert_eq!(rows[0]["upstream_model"], "muse-spark-1.2");
    assert_eq!(rows[0]["legs"].as_array().map(Vec::len), Some(1));
    assert_eq!(rows[0]["legs"][0]["upstream_model"], "muse-spark-1.2");
    assert_eq!(rows[0]["legs"][0]["outcome"], "routed");
}

/// When the same-version leg is unusable (its credential is disabled in
/// config here), the upgrade leg serves the request: its own expiry inside
/// the drain window changes nothing about that.
#[tokio::test]
async fn an_upgrade_leg_serves_when_the_same_version_leg_is_closed() {
    let pair = DrainingUpgradePair::start(true).await;
    assert_eq!(pair.post().await, StatusCode::OK);
    assert_eq!(
        *pair.exact_seen.lock().unwrap(),
        Vec::<String>::new(),
        "a closed leg is not called"
    );
    assert_eq!(
        *pair.upgrade_seen.lock().unwrap(),
        ["muse-spark-1.3"],
        "the upgrade leg serves the request"
    );
    let rows = logged_rows(&pair.log_path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["model"], "muse-spark-1.2");
    assert_eq!(rows[0]["upstream_model"], "muse-spark-1.3");
    assert_eq!(rows[0]["legs"].as_array().map(Vec::len), Some(1));
    assert_eq!(rows[0]["legs"][0]["upstream_model"], "muse-spark-1.3");
    assert_eq!(rows[0]["legs"][0]["outcome"], "routed");
}
#[tokio::test]
async fn variant_direct_base_upstream_is_a_substitute_not_exact() {
    use axum::extract::OriginalUri;
    async fn exact_limited_or_substitute_ok(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        OriginalUri(uri): OriginalUri,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        seen.lock().unwrap().push(uri.path().to_owned());
        if uri.path().starts_with("/exact-billed") {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"message":"synthetic exact capacity"}})),
            )
                .into_response();
        }
        Json(
            json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
        )
        .into_response()
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TestServer::start(
        Router::new()
            .fallback(post(exact_limited_or_substitute_ok))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("client"), "synthetic-client").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]
[[models]]
name = "acme-4.1-fast"
[[models.deployments]]
id = "direct-base-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/direct-base"
upstream_model = "acme-4.1"
billing = "free"
priority = -10
[[models.deployments]]
id = "exact-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/exact-billed"
upstream_model = "acme-4.1-fast"
billing = "billed"
priority = 0
[[models]]
name = "acme-4.1"
[[models.deployments]]
id = "upgrade-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/upgrade"
upstream_model = "acme-4.1"
billing = "free"
priority = 0
[[model_upgrades]]
request = "acme-4.1-fast"
supply = "acme-4.1"
supply_deployments = ["upgrade-free"]
"#,
        dir = dir.path().display(),
        url = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(post_chat(&gateway, "acme-4.1-fast").await, StatusCode::OK);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/exact-billed/chat/completions".to_owned(),
            "/direct-base/chat/completions".to_owned(),
        ],
        "a known base-variant direct upstream must wait behind the matching fast deployment"
    );
}

// 2026-12-04 user decision ("속도+추론 변형 모두 허용"): a variant pair routes
// to the same-variant supply first and to the substitute only afterwards,
// with the free/billed order kept inside each class.
#[tokio::test]
async fn variant_substitution_tries_the_same_variant_supply_before_the_substitute() {
    for (request, supply) in [
        ("acme-4.1-fast", "acme-4.1"),
        ("acme-4.1-ultrafast", "acme-4.1"),
        ("acme-4.1-low", "acme-4.1-high"),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4.1-flash-1017-ultrafast",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = deepseek_order_config(dir.path(), "{UPSTREAM}", request, supply, false);
        let (gateway, seen, _upstream) = deepseek_order_gateway(&config).await;
        assert_eq!(post_chat(&gateway, request).await, StatusCode::OK);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "/exact-free/chat/completions".to_owned(),
                "/exact-billed/chat/completions".to_owned(),
                "/upgrade/chat/completions".to_owned(),
            ],
            "{request} <- {supply} must try the same-variant supply first"
        );
    }
}
