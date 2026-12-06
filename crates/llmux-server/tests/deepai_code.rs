use axum::{body::Bytes, routing::post, Json, Router};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};

/// The DeepAI Code lane is `api-key` authenticated and requires the lane
/// version header the upstream uses to tell current clients apart; a Bearer
/// credential is refused with 401, so the gateway must never send one.
#[tokio::test]
async fn deepai_code_lane_sends_api_key_and_lane_version_and_forwards_openai_chat() {
    let upstream = TestServer::start(Router::new().route(
        "/deepai_code/chat/completions",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["api-key"], "synthetic-deepai-code");
            assert_eq!(headers["x-deepai-code-theos"], "7");
            assert!(!headers.contains_key(header::AUTHORIZATION));
            assert_eq!(body["model"], "claude-haiku-5-5");
            assert!(body.get("seed").is_none());
            Json(json!({
                "id": "gen-1",
                "object": "chat.completion",
                "model": "anthropic/claude-haiku-5.5",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "Lane response"},
                    "finish_reason": "stop"
                }]
            }))
        }),
    ))
    .await
    .unwrap();
    let secrets = tempfile::tempdir().unwrap();
    let secret = secrets.path().join("key");
    std::fs::write(&secret, "synthetic-deepai-code").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{secret}"]

[[credentials]]
id = "deepai-code"
kind = "api_key"
provider = "deepai_code"
key = "file:{secret}"

[[models]]
name = "claude-haiku-5-5"
[[models.deployments]]
id = "claude-haiku-5-5-deepai-code"
credential = "deepai-code"
base_url = "{base}/deepai_code"
upstream_model = "claude-haiku-5-5"
headers = {{ x-deepai-code-theos = "7" }}
strip_request_fields = ["seed"]
"#,
        secret = secret.display(),
        base = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-deepai-code")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(
            json!({"model":"claude-haiku-5-5","messages":[{"role":"user","content":"hello"}],"seed":42})
                .to_string(),
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["model"], "anthropic/claude-haiku-5.5");
    assert_eq!(body["choices"][0]["message"]["content"], "Lane response");
}

/// WO-SUPPLY-REPAIR (DeepAI, scope change): the leg is not wired in
/// production yet. When a route exists it must switch on with config
/// only: remove the credential's `disabled`, or move `expires_at` ahead.
/// Nothing is hard-coded in the gateway. Red: a disabled credential or a
/// past expiry hides the model; green: the same config with the credential
/// enabled and no past expiry advertises it and forwards a chat.
#[tokio::test]
async fn a_deepai_code_leg_switches_on_and_off_with_config_alone() {
    let upstream = TestServer::start(Router::new().route(
        "/deepai_code/chat/completions",
        post(|| async {
            Json(json!({
                "id": "gen-2",
                "object": "chat.completion",
                "model": "anthropic/claude-haiku-5.5",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "Lane response"},
                    "finish_reason": "stop"
                }]
            }))
        }),
    ))
    .await
    .unwrap();
    let secrets = tempfile::tempdir().unwrap();
    let secret = secrets.path().join("key");
    std::fs::write(&secret, "synthetic-deepai-code").unwrap();

    let config = |credential_extra: &str, deployment_extra: &str| {
        format!(
            r#"
[server]
client_keys = ["file:{secret}"]

[[credentials]]
id = "deepai-code"
kind = "api_key"
provider = "deepai_code"
key = "file:{secret}"
{credential_extra}

[[models]]
name = "claude-haiku-5-5"
[[models.deployments]]
id = "claude-haiku-5-5-deepai-code"
credential = "deepai-code"
base_url = "{base}/deepai_code"
upstream_model = "claude-haiku-5-5"
headers = {{ x-deepai-code-theos = "7" }}
strip_request_fields = ["seed"]
{deployment_extra}
"#,
            secret = secret.display(),
            base = upstream.url(),
        )
    };

    let advertised = |config: String| async move {
        let gateway = TestServer::start(
            llmux_server::app(RuntimeConfig::parse(&config).unwrap())
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        let client = Client::builder(TokioExecutor::new()).build_http();
        let request = Request::get(format!("{}/v1/models", gateway.url()))
            .header(header::AUTHORIZATION, "Bearer synthetic-deepai-code")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = client.request(request).await.unwrap();
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "claude-haiku-5-5")
    };

    // Red: the credential disabled in config hides the model.
    assert!(
        !advertised(config("disabled = true", "")).await,
        "a config-disabled credential keeps the leg off"
    );
    // Red: an expiry in the past closes the leg.
    assert!(
        !advertised(config("", "expires_at = 2020-01-01T00:00:00Z")).await,
        "a past expires_at keeps the leg off"
    );
    // Green: config alone, with the credential enabled and the leg open.
    assert!(
        advertised(config("", "")).await,
        "the same leg switches on with config alone"
    );

    // Green: the chat goes through on the same config.
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config("", "")).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-deepai-code")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(
            json!({"model":"claude-haiku-5-5","messages":[{"role":"user","content":"hello"}]})
                .to_string(),
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
