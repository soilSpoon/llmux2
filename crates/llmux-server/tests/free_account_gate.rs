//! A free-only key's catalog lists a free model only while the account is
//! confirmed to qualify for the offer. A direct request for a model the
//! catalog does not list for that reason is unknown (404), like a name with
//! no leg, and not a retryable 429. A model the catalog does not list
//! because its leg is parked stays offered: the executor answers 429.

use axum::{response::IntoResponse, routing::post, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};

fn env() {
    std::env::set_var("LLMUX_GATE_CLIENT", "gate-key");
    std::env::set_var("LLMUX_GATE_PROVIDER", "provider-key");
}

async fn upstream() -> TestServer {
    TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"id":"ok","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"served"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":0}}"#,
            )
                .into_response()
        }),
    ))
    .await
    .unwrap()
}

/// One free-only key and one free model on one credential.
fn config(upstream: &str, state_path: &std::path::Path) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_GATE_CLIENT"]
leg_state_path = "{}"

[[server.key_policies]]
key = "env:LLMUX_GATE_CLIENT"
free_only = true

[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_GATE_PROVIDER"

[[models]]
name = "gated"
[[models.deployments]]
id = "gated-leg"
credential = "key"
base_url = "{upstream}/v1"
upstream_model = "test"
billing = "free"
priority = 0
"#,
        state_path.display()
    )
}

/// A ledger that meters `gated-leg` and states an account requirement,
/// confirmed (`account_eligible = true`) or not (omitted).
fn ledger(eligible: Option<bool>, used: u64) -> String {
    let eligible =
        eligible.map_or_else(String::new, |value| format!("account_eligible = {value}\n"));
    format!(
        "[[ledger]]\nid = \"gated-leg\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = {used}\naccount_requirement = \"Apinex: $7 or more in lifetime top-ups\"\n{eligible}"
    )
}

type HttpClient =
    Client<hyper_util::client::legacy::connect::HttpConnector, Full<axum::body::Bytes>>;

struct Fixture {
    gateway: TestServer,
    client: HttpClient,
    _dir: tempfile::TempDir,
}

async fn start(upstream: &TestServer, state: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&upstream.url(), &state_path)).unwrap();
    std::fs::write(&state_path, state).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    Fixture {
        gateway,
        client,
        _dir: dir,
    }
}

/// The model ids `/v1/models` lists for the free-only key.
async fn listed(client: &HttpClient, gateway: &TestServer) -> Vec<String> {
    let request = Request::builder()
        .method("GET")
        .uri(format!("{}/v1/models", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer gate-key")
        .body(Full::new(axum::body::Bytes::new()))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect()
}

async fn chat(client: &HttpClient, gateway: &TestServer) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer gate-key")
        .body(Full::new(axum::body::Bytes::from(
            serde_json::to_vec(
                &json!({"model":"gated","messages":[{"role":"user","content":"hi"}]}),
            )
            .unwrap(),
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or(json!(null));
    (status, body)
}

/// The account is not confirmed to qualify: the catalog does not list the
/// model, and a direct request is unknown (404), not a retryable 429.
#[tokio::test]
async fn an_unconfirmed_account_makes_a_free_model_unknown() {
    env();
    let upstream = upstream().await;
    let f = start(&upstream, &ledger(None, 0)).await;
    assert!(
        !listed(&f.client, &f.gateway)
            .await
            .contains(&"gated".to_owned()),
        "an unconfirmed offer must not be listed"
    );
    let (status, body) = chat(&f.client, &f.gateway).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "model_not_found", "{body}");
}

/// The account qualifies, so the model is offered. Its leg is parked at
/// 90% of the ledger, so the catalog does not list it, but a direct
/// request is still offered and the executor answers 429, not 404.
#[tokio::test]
async fn a_parked_but_qualified_free_model_is_rate_limited() {
    env();
    let upstream = upstream().await;
    let f = start(&upstream, &ledger(Some(true), 950)).await;
    assert!(
        !listed(&f.client, &f.gateway)
            .await
            .contains(&"gated".to_owned()),
        "a parked leg must not be listed as usable"
    );
    let (status, body) = chat(&f.client, &f.gateway).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded", "{body}");
}

/// The control: a confirmed account with the leg under the line is listed
/// and served, so the gate above does not close a working free path.
#[tokio::test]
async fn a_confirmed_under_the_line_free_model_is_listed_and_served() {
    env();
    let upstream = upstream().await;
    let f = start(&upstream, &ledger(Some(true), 0)).await;
    assert!(listed(&f.client, &f.gateway)
        .await
        .contains(&"gated".to_owned()));
    let (status, body) = chat(&f.client, &f.gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "served");
}
