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
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{advance, pause, resume},
};

async fn upstream(
    State(seen): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    seen.lock().unwrap().push(body);
    Json(json!({
        "id":"ok","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    }))
}

/// Answers without a usage block, so token windows keep the admission
/// estimate and catalog boundaries stay at the estimated cost.
async fn upstream_without_usage(
    State(seen): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    seen.lock().unwrap().push(body);
    Json(json!({
        "id":"ok","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]
    }))
}

fn config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
models = ["claude-*", "vendor/*", "exact?y"]
blocked = ["vendor/blocked-*"]

[[models]]
name = "claude-good"
aliases = ["claude-alias"]
[[models.deployments]]
id = "claude"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-claude"
[[models]]
name = "other-model"
[[models.deployments]]
id = "other"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-other"
[[models]]
name = "*"
[[models.deployments]]
id = "catch-all"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "*"
"#
    )
}

async fn fixture() -> (
    tempfile::TempDir,
    TestServer,
    TestServer,
    Arc<Mutex<Vec<Value>>>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let app = llmux_server::app(RuntimeConfig::parse(&config(&remote.url(), dir.path())).unwrap())
        .await
        .unwrap();
    let gateway = TestServer::start(app).await.unwrap();
    (dir, remote, gateway, seen)
}

async fn chat_with_content_response(
    gateway: &str,
    key: &str,
    model: &str,
    content: &str,
) -> (StatusCode, HeaderMap, Value) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/v1/chat/completions"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"model":model,"messages":[{"role":"user","content":content}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    (status, headers, body)
}

async fn chat_with_content(
    gateway: &str,
    key: &str,
    model: &str,
    content: &str,
) -> (StatusCode, Value) {
    let (status, _headers, body) = chat_with_content_response(gateway, key, model, content).await;
    (status, body)
}

async fn chat(gateway: &str, key: &str, model: &str) -> (StatusCode, Value) {
    chat_with_content(gateway, key, model, "hi").await
}

async fn empty_chat(gateway: &str, key: &str, model: &str) -> (StatusCode, Value) {
    chat_with_content(gateway, key, model, "").await
}

fn seen_models(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|body| body["model"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn restricted_key_may_only_request_names_matching_its_policy() {
    let (_dir, _remote, gateway, seen) = fixture().await;
    for (model, expected) in [
        ("claude-good", StatusCode::OK), // configured name matching `claude-*`
        ("claude-alias", StatusCode::OK), // the requested alias text still matches `claude-*`
        ("vendor/x", StatusCode::OK), // an unknown name allowed by `vendor/*`, routed by the catch-all
        ("exactly", StatusCode::OK),  // `?` matches the single character `l`
        ("exactx", StatusCode::FORBIDDEN), // `?` cannot match nothing
        ("other-model", StatusCode::FORBIDDEN), // a configured name outside the allowlist
        ("gpt-4", StatusCode::FORBIDDEN),
        ("vendor/blocked-x", StatusCode::FORBIDDEN), // `blocked` wins over `vendor/*`
    ] {
        let (status, body) = chat(&gateway.url(), "ci-key", model).await;
        assert_eq!(status, expected, "{model}: {body}");
        if expected == StatusCode::FORBIDDEN {
            assert_eq!(body["error"]["code"], "model_not_allowed", "{model}");
        }
    }
    assert_eq!(
        seen_models(&seen),
        ["up-claude", "up-claude", "vendor/x", "exactly"],
        "only allowed requests may reach an upstream"
    );

    // /v1/responses shares the same enforcement and identity.
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    for (model, expected) in [
        ("gpt-4", StatusCode::FORBIDDEN),
        ("claude-good", StatusCode::OK),
    ] {
        let response = client
            .request(
                Request::post(format!("{}/v1/responses", gateway.url()))
                    .header(header::AUTHORIZATION, "Bearer ci-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from(
                        json!({"model":model,"input":"hi"}).to_string(),
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{model}");
        if expected == StatusCode::FORBIDDEN {
            let body: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["error"]["code"], "model_not_allowed");
        }
    }
    assert_eq!(seen_models(&seen).last().unwrap(), "up-claude");
}

#[tokio::test]
async fn unrestricted_key_keeps_current_behavior_including_catch_all() {
    let (_dir, _remote, gateway, seen) = fixture().await;
    for (model, expected) in [
        ("claude-good", StatusCode::OK),
        ("other-model", StatusCode::OK),
        ("vendor/blocked-x", StatusCode::OK), // an unknown name passes through the catch-all
        ("gpt-4", StatusCode::OK),
        ("*", StatusCode::BAD_REQUEST), // a literal `*` stays an invalid model id
    ] {
        let (status, body) = chat(&gateway.url(), "owner-key", model).await;
        assert_eq!(status, expected, "{model}: {body}");
    }
    assert_eq!(
        seen_models(&seen),
        ["up-claude", "up-other", "vendor/blocked-x", "gpt-4"]
    );
}

#[tokio::test]
async fn restricted_key_applies_to_anthropic_messages_identity() {
    let (_dir, _remote, gateway, seen) = fixture().await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let messages = |model: &str| {
        Request::post(format!("{}/v1/messages", gateway.url()))
            .header("x-api-key", "ci-key")
            .header("anthropic-version", "2023-06-01")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(
                json!({"model":model,"max_tokens":1,"messages":[]}).to_string(),
            )))
            .unwrap()
    };
    let denied = client.request(messages("other-model")).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let body: Value =
        serde_json::from_slice(&denied.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["error"]["type"], "permission_error");
    assert!(seen.lock().unwrap().is_empty(), "no upstream call");

    let allowed = client.request(messages("claude-good")).await.unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(seen_models(&seen), ["up-claude"]);
}

async fn listed(gateway: &str, key: &str) -> Vec<String> {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::get(format!("{gateway}/v1/models"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let listing: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The catalog entries as `(id, billing)`. The deploy handoff counts
/// canonical `billing = "free"` entries, so the label is part of the
/// contract a free-only upgrade relies on, not decoration.
async fn catalog(gateway: &str, key: &str) -> Vec<(String, String)> {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::get(format!("{gateway}/v1/models"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let listing: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap().to_owned(),
                entry["billing"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn models_listing_is_filtered_by_the_requesting_key_policy() {
    let (_dir, _remote, gateway, _seen) = fixture().await;
    assert_eq!(
        listed(&gateway.url(), "ci-key").await,
        ["claude-alias", "claude-good"]
    );
    assert_eq!(
        listed(&gateway.url(), "owner-key").await,
        ["claude-alias", "claude-good", "other-model"]
    );
}

fn free_only_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "billed-only"
[[models.deployments]]
id = "billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-billed"
billing = "billed"
[[models]]
name = "free-servable"
[[models.deployments]]
id = "free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "mixed"
[[models.deployments]]
id = "mixed-billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-mixed-billed"
billing = "billed"
[[models.deployments]]
id = "mixed-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-mixed-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

#[tokio::test]
async fn free_only_key_sees_no_billed_only_models() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    // ci key: billed-only models are treated as if they do not exist —
    // absent from the list and unroutable — while any model with a usable
    // free leg (including shared billed/free models) stays advertised.
    assert_eq!(listed(&gateway, "ci-key").await, ["free-servable", "mixed"]);
    assert_eq!(
        listed(&gateway, "owner-key").await,
        ["billed-only", "free-servable", "mixed"]
    );

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let messages = |model: &str, key: &str| {
        Request::post(format!("{gateway}/v1/chat/completions"))
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(
                json!({"model":model,"messages":[{"role":"user","content":"hi"}]}).to_string(),
            )))
            .unwrap()
    };

    // The free-only key never spends on a billed leg — billed-only models
    // are unknown to it (404) without an upstream call, and mixed models hit
    // only the free leg.
    let response = client
        .request(messages("billed-only", "ci-key"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(seen.lock().unwrap().is_empty(), "no upstream call");

    let response = client.request(messages("mixed", "ci-key")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen_models(&seen), ["up-mixed-free"]);
}

/// K at the HTTP boundary: a leg marked free whose provider meter draws a
/// prepaid balance is money, so a free-only key must not see it in the
/// catalog or reach it, while a key without the free-only policy still
/// routes it.
#[tokio::test]
async fn balance_gate_a_free_only_key_does_not_see_or_reach_a_metered_free_leg() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&metered_free_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    // The free-only key is not offered the metered leg: it is absent from
    // the list, and naming it is unknown (404) without an upstream call.
    assert_eq!(listed(&gateway, "ci-key").await, ["free-servable"]);
    assert_eq!(
        listed(&gateway, "owner-key").await,
        ["free-servable", "metered-free"]
    );
    // The aggregate label answers "is every non-fallback leg marked free",
    // which is the deploy handoff's count (`billing = "free"` entries). A
    // metered leg changes only the free-only offer, so an ordinary caller
    // still reads the class the config states.
    assert_eq!(
        catalog(&gateway, "owner-key").await,
        [
            ("free-servable".to_owned(), "free".to_owned()),
            ("metered-free".to_owned(), "free".to_owned())
        ]
    );

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let messages = |model: &str, key: &str| {
        Request::post(format!("{gateway}/v1/chat/completions"))
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(
                json!({"model":model,"messages":[{"role":"user","content":"hi"}]}).to_string(),
            )))
            .unwrap()
    };
    let response = client
        .request(messages("metered-free", "ci-key"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(seen.lock().unwrap().is_empty(), "no upstream call");

    // Without the free-only policy the leg still serves, unchanged.
    let response = client
        .request(messages("metered-free", "owner-key"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen_models(&seen), ["up-metered-free"]);
}

/// Devin review: a model with one `billing = "free"` leg whose meter draws a
/// prepaid balance and one unmarked free leg still answers a free-only chat
/// through the unmarked leg. The deploy handoff counts canonical
/// `billing = "free"` entries, so the aggregate label must stay `free`:
/// relabeling it `billed` reads as a lost free model on upgrade.
#[tokio::test]
async fn balance_gate_a_mixed_model_keeps_the_free_label_the_handoff_counts() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&mixed_free_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(
        catalog(&gateway, "ci-key").await,
        [("mixed".to_owned(), "free".to_owned())]
    );
    assert_eq!(
        catalog(&gateway, "owner-key").await,
        [("mixed".to_owned(), "free".to_owned())]
    );

    // The metered leg is first in candidate order. A free-only key must skip
    // it and still answer through the unmarked free leg.
    let (status, _) = chat(&gateway, "ci-key", "mixed").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seen_models(&seen), ["up-mixed-free"]);
}

fn mixed_free_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "mixed"
[[models.deployments]]
id = "mixed-metered"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-mixed-metered"
billing = "free"
balance_consuming = true
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models.deployments]]
id = "mixed-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-mixed-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

fn metered_free_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "free-servable"
[[models.deployments]]
id = "free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "metered-free"
[[models.deployments]]
id = "metered"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-metered-free"
billing = "free"
balance_consuming = true
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

/// The plain unknown-allowance case at the HTTP boundary: the free leg is
/// lower priority, not hidden, so the model stays in the free-only catalog
/// and a request naming it reaches the upstream.
#[tokio::test]
async fn free_only_key_reaches_a_free_leg_without_a_stated_allowance() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let config = free_only_config(&remote.url(), dir.path()).replacen(
        r#"quota = { fixed = [ { unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }"#,
        "",
        1,
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["free-servable", "mixed"]);

    let (status, body) = chat(&gateway, "ci-key", "free-servable").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen_models(&seen), ["up-free"]);
}

#[tokio::test]
async fn free_only_key_billed_allow_is_scoped_to_exact_configured_names() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let config = free_only_config(&remote.url(), dir.path())
        .replace(
            "free_only = true",
            "free_only = true\nbilled_allow = [\"billed-only\", \"not-configured\", \"listed-mixed\"]",
        )
        .replace(
            "name = \"billed-only\"",
            "name = \"billed-only\"\naliases = [\"billed-alias\"]",
        )
        .replace("name = \"mixed\"", "name = \"mixed\"\naliases = [\"listed-mixed\"]")
        + &format!(
            r#"
[[models]]
name = "*"
[[models.deployments]]
id = "billed-catch-all"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "*"
"#,
            remote.url()
        );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(
        listed(&gateway, "ci-key").await,
        ["billed-only", "free-servable", "listed-mixed", "mixed"]
    );
    for (model, expected) in [
        ("billed-only", StatusCode::OK),
        ("billed-alias", StatusCode::NOT_FOUND),
        ("not-configured", StatusCode::NOT_FOUND),
        ("mixed", StatusCode::OK),
        ("listed-mixed", StatusCode::OK),
        ("listed-mixed", StatusCode::OK),
    ] {
        let (status, body) = chat(&gateway, "ci-key", model).await;
        assert_eq!(status, expected, "{model}: {body}");
    }

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/v1/chat/completions"))
                .header(header::AUTHORIZATION, "Bearer ci-key")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-llmux-free-only", "true")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"billed-only","messages":[{"role":"user","content":"hi"}]}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        seen_models(&seen),
        [
            "up-billed",
            "up-mixed-free",
            "up-mixed-free",
            "up-mixed-free"
        ]
    );
}

#[test]
fn billed_allow_requires_free_only_and_exact_model_ids() {
    let dir = tempfile::tempdir().unwrap();
    let config = free_only_config("http://127.0.0.1:1234", dir.path());
    for policy in [
        "billed_allow = [\"billed-only\"]",
        "free_only = true\nbilled_allow = [\"\"]",
        "free_only = true\nbilled_allow = [\"vendor/*\"]",
        "free_only = true\nbilled_allow = [\"gpt-?\"]",
    ] {
        let config = config.replace("free_only = true", policy);
        let error = RuntimeConfig::parse(&config)
            .err()
            .expect("accepted invalid billed_allow policy")
            .to_string();
        assert!(error.contains("billed_allow"), "{error}");
    }
}

fn free_only_quota_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "quota-draining"
[[models.deployments]]
id = "free-quota"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free-quota"
billing = "free"
# The per-minute window is what the test drains; the fixed token window
# keeps the leg in the stated-allowance tier.
quota = {{ rpm = 1, fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

#[tokio::test]
async fn exhausted_free_leg_stops_counting_for_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_quota_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["quota-draining"]);
    let (status, _) = chat(&gateway, "ci-key", "quota-draining").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seen_models(&seen), ["up-free-quota"]);

    let (status, _) = chat(&gateway, "ci-key", "quota-draining").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        seen_models(&seen),
        ["up-free-quota"],
        "no second upstream call"
    );

    let empty: Vec<String> = Vec::new();
    assert_eq!(listed(&gateway, "ci-key").await, empty);
    assert_eq!(listed(&gateway, "owner-key").await, ["quota-draining"]);
}

struct CoolingUpstream {
    seen: Mutex<Vec<Value>>,
}

async fn cooling_upstream(
    State(state): State<Arc<CoolingUpstream>>,
    Json(body): Json<Value>,
) -> Response {
    state.seen.lock().unwrap().push(body);
    if state.seen.lock().unwrap().len() == 1 {
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "3600")],
        )
            .into_response()
    } else {
        Json(json!({
            "id":"ok","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        }))
        .into_response()
    }
}

fn free_only_cooldown_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "cooling-free"
[[models.deployments]]
id = "cooling-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-cooling-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

#[tokio::test]
async fn cooling_free_leg_leaves_and_returns_to_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let upstream_state = Arc::new(CoolingUpstream {
        seen: Mutex::new(Vec::new()),
    });
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(cooling_upstream))
            .with_state(upstream_state.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_cooldown_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["cooling-free"]);
    let (status, body) = chat(&gateway, "ci-key", "cooling-free").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(upstream_state.seen.lock().unwrap().len(), 1);

    let empty: Vec<String> = Vec::new();
    assert_eq!(
        listed(&gateway, "ci-key").await,
        empty,
        "cooling free leg still counted for the free catalog"
    );
    assert_eq!(listed(&gateway, "owner-key").await, ["cooling-free"]);

    pause();
    advance(Duration::from_secs(3601)).await;
    resume();

    assert_eq!(listed(&gateway, "ci-key").await, ["cooling-free"]);
    let (status, body) = chat(&gateway, "ci-key", "cooling-free").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(upstream_state.seen.lock().unwrap().len(), 2);
}

/// A free-marked leg whose provider answers 402 with a balance code: the
/// provider still advertises the model as free, but this account cannot use
/// it without paying. Body and code are the CanTrust `tencent/hy3` answer
/// quoted in the 2026-12-05 work order.
struct Balance402Upstream {
    seen: Mutex<Vec<Value>>,
}

async fn balance_402_upstream(
    State(state): State<Arc<Balance402Upstream>>,
    Json(body): Json<Value>,
) -> Response {
    state.seen.lock().unwrap().push(body);
    let message = "need 921.87, have 0";
    (
        StatusCode::PAYMENT_REQUIRED,
        Json(json!({
            "error": {"code": "insufficient_balance", "message": message}
        })),
    )
        .into_response()
}

#[tokio::test]
async fn free_marked_leg_answered_402_insufficient_balance_leaves_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let upstream_state = Arc::new(Balance402Upstream {
        seen: Mutex::new(Vec::new()),
    });
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(balance_402_upstream))
            .with_state(upstream_state.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_cooldown_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    // Before any answer the leg is free and usable, so the free-only key
    // is offered the model.
    assert_eq!(listed(&gateway, "ci-key").await, ["cooling-free"]);
    assert_eq!(listed(&gateway, "owner-key").await, ["cooling-free"]);

    // The provider's 402: the leg is free-marked, but it is not usable for
    // free. The chat gets the gateway's own "nothing free is left" answer.
    let (status, body) = chat(&gateway, "ci-key", "cooling-free").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(upstream_state.seen.lock().unwrap().len(), 1);

    // A model whose only free leg answered 402 has no free path left, so it
    // is not advertised to a free-only key. The owner key still sees it:
    // the model exists; only its free path is closed.
    let empty: Vec<String> = Vec::new();
    assert_eq!(
        listed(&gateway, "ci-key").await,
        empty,
        "a free-marked leg that answered 402 insufficient_balance still counted for the free catalog"
    );
    assert_eq!(listed(&gateway, "owner-key").await, ["cooling-free"]);
}

struct DelayState {
    entered: Notify,
    release: Notify,
    seen: Mutex<Vec<Value>>,
}

async fn delayed_upstream(
    State(state): State<Arc<DelayState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.entered.notify_one();
    state.release.notified().await;
    state.seen.lock().unwrap().push(body);
    Json(json!({
        "id":"ok","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    }))
}

fn free_only_concurrency_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "busy-free"
[[models.deployments]]
id = "busy-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-busy-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ], concurrent = 1 }}
"#
    )
}

#[tokio::test]
async fn full_concurrency_hides_then_releases_the_free_catalog_entry() {
    let dir = tempfile::tempdir().unwrap();
    let upstream_state = Arc::new(DelayState {
        entered: Notify::new(),
        release: Notify::new(),
        seen: Mutex::new(Vec::new()),
    });
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(delayed_upstream))
            .with_state(upstream_state.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_concurrency_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["busy-free"]);
    let first_gateway = gateway.clone();
    let first = tokio::spawn(async move { chat(&first_gateway, "ci-key", "busy-free").await });
    upstream_state.entered.notified().await;

    let empty: Vec<String> = Vec::new();
    assert_eq!(
        listed(&gateway, "ci-key").await,
        empty,
        "busy free leg stayed advertised while its only concurrency slot was full"
    );
    assert_eq!(listed(&gateway, "owner-key").await, ["busy-free"]);
    let (status, body) = chat(&gateway, "ci-key", "busy-free").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(upstream_state.seen.lock().unwrap().len(), 0);
    upstream_state.release.notify_one();

    let (first_status, first_body) = first.await.unwrap();
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    assert_eq!(listed(&gateway, "ci-key").await, ["busy-free"]);
}

async fn no_api_allowance_upstream(
    State(seen): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> Response {
    seen.lock().unwrap().push(body);
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error":{"code":"no_api_allowance","message":"no api allowance"}})),
    )
        .into_response()
}

fn free_only_expiry_parking_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "expired-free"
[[models.deployments]]
id = "expired-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-expired-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
expires_at = 2000-01-01T00:00:00Z

[[models]]
name = "parking-free"
[[models.deployments]]
id = "parking-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-parking-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

#[tokio::test]
async fn expired_and_parked_free_legs_leave_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(no_api_allowance_upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_expiry_parking_config(&remote.url(), dir.path()))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["parking-free"]);
    assert_eq!(
        listed(&gateway, "owner-key").await,
        ["expired-free", "parking-free"]
    );

    let (_status, _body) = chat(&gateway, "ci-key", "parking-free").await;
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "parking probe missed upstream"
    );

    let empty: Vec<String> = Vec::new();
    assert_eq!(
        listed(&gateway, "ci-key").await,
        empty,
        "expired or parked free legs still counted for the free catalog"
    );
    assert_eq!(
        listed(&gateway, "owner-key").await,
        ["expired-free", "parking-free"]
    );
}

/// `pool_budget` writes `budget_micros` into the `coding` pool when Some.
fn free_only_pool_config(url: &str, dir: &std::path::Path, pool_budget: Option<u64>) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    let budget = pool_budget.map_or(String::new(), |micros| {
        format!("budget_micros = {micros}\n")
    });
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[credit_pools]]
name = "coding"
reserve_micros_per_request = 1000
{budget}reset_at = 2099-01-01T00:00:00Z
valid_until = 2099-01-01T00:00:00Z

[[models]]
name = "pool-backed-free"
[[models.deployments]]
id = "pool-backed-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-pool-backed-free"
billing = "free"
shared_quota = "coding"
"#
    )
}

/// A free leg bound to a credit pool with a budget states an allowance the
/// same way at load, in `/v1/models` and at request time: a free-only key
/// that names it reaches the upstream instead of a 404. Before the fix the
/// catalog listed it (the core predicate saw the pool) while the request
/// prefilter refused it (the config predicate did not).
#[tokio::test]
async fn free_only_key_reaches_a_free_leg_bound_to_a_pool_with_a_budget() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_pool_config(
                &remote.url(),
                dir.path(),
                Some(10_000),
            ))
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert_eq!(listed(&gateway, "ci-key").await, ["pool-backed-free"]);

    let (status, _body) = chat(&gateway, "ci-key", "pool-backed-free").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the pool's budget is the leg's allowance"
    );
    assert_eq!(seen_models(&seen), ["up-pool-backed-free"]);
}

/// Without a budget the pool states no allowance, but that now lowers the
/// leg instead of hiding it as an unknown model. The missing credit input
/// still fails closed before any upstream call, so the catalog omits the
/// unusable leg while the request is a retryable credit refusal rather than
/// a 404. The load-time unknown-allowance list remains the operator's cue
/// to add the missing budget.
#[tokio::test]
async fn free_only_key_gets_a_credit_refusal_from_a_pool_without_a_budget() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_pool_config(&remote.url(), dir.path(), None)).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    let empty: Vec<String> = Vec::new();
    assert_eq!(
        listed(&gateway, "ci-key").await,
        empty,
        "missing credit input is not usable free capacity"
    );

    let (status, headers, body) =
        chat_with_content_response(&gateway, "ci-key", "pool-backed-free", "hi").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(
        headers.get(header::RETRY_AFTER).is_none(),
        "missing credit input cannot recover by itself: {headers:?}"
    );
    assert!(seen.lock().unwrap().is_empty(), "no upstream call");
}

/// A wider free leg whose credit input is missing must not suppress
/// middle-out truncation to a narrower usable free leg: it cannot admit any
/// request until an operator corrects the trusted input, so it does not count
/// for the context limit.
fn free_only_middleout_unbudgeted_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[credit_pools]]
name = "coding"
reserve_micros_per_request = 1000
reset_at = 2099-01-01T00:00:00Z
valid_until = 2099-01-01T00:00:00Z

[[models]]
name = "middleout-free"
[[models.deployments]]
id = "narrow-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-narrow-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
max_context = 30

[[models.deployments]]
id = "wide-unbudgeted"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-wide-unbudgeted"
billing = "free"
shared_quota = "coding"
max_context = 100000
"#
    )
}

#[tokio::test]
async fn middleout_ignores_a_wider_free_leg_whose_credit_input_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_middleout_unbudgeted_config(
                &remote.url(),
                dir.path(),
            ))
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();

    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer ci-key")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-llmux-context-overflow", "middle-out")
                .body(Full::new(Bytes::from(
                    json!({
                        "model":"middleout-free",
                        "max_tokens":5,
                        "messages":[
                            {"role":"system","content":"Hello"},
                            {"role":"user","content":"x".repeat(200)},
                            {"role":"assistant","content":"y".repeat(200)},
                            {"role":"user","content":"latest"}
                        ]
                    })
                    .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen_models(&seen), ["up-narrow-free"]);
}

fn free_only_token_window_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("token-cred", "synthetic-token-cred"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[shared_quotas]]
name = "token-family"
tpm = 6

[[credentials]]
id = "token-cred"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/token-cred"
quota = {{ tpd = 6 }}

[[models]]
name = "deployment-token-starved"
[[models.deployments]]
id = "deployment-token"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-deployment-token"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ], tpm = 6 }}

[[models]]
name = "deployment-token-tight"
[[models.deployments]]
id = "deployment-token-tight"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-deployment-token-tight"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ], tpm = 9 }}

[[models]]
name = "deployment-token-exact"
[[models.deployments]]
id = "deployment-token-exact"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-deployment-token-exact"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ], tpm = 10 }}

[[models]]
name = "credential-token-starved"
[[models.deployments]]
id = "credential-token"
credential = "token-cred"
base_url = "{url}/v1"
upstream_model = "up-credential-token"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}

[[models]]
name = "shared-token-starved"
[[models.deployments]]
id = "shared-token"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-shared-token"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
shared_quota = "token-family"
"#
    )
}

#[tokio::test]
async fn token_starved_free_legs_stop_counting_for_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream_without_usage))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_token_window_config(&remote.url(), dir.path()))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    for model in [
        "deployment-token-starved",
        "credential-token-starved",
        "shared-token-starved",
        "deployment-token-tight",
        "deployment-token-exact",
    ] {
        assert!(listed(&gateway, "ci-key").await.contains(&model.to_owned()));
    }

    // A lower boundary: after the first minimal chat the tight model has four
    // units left. A cost-1 probe would still admit, but another minimal chat
    // must not, so the model must leave the catalog.
    let tight = "deployment-token-tight";
    let before = seen.lock().unwrap().len();
    let (status, _) = chat(&gateway, "ci-key", tight).await;
    assert_eq!(status, StatusCode::OK, "{tight}: first minimal chat");
    assert_eq!(seen.lock().unwrap().len(), before + 1);
    let (status, _) = chat(&gateway, "ci-key", tight).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "{tight}: four units cannot admit another minimal chat"
    );
    assert_eq!(seen.lock().unwrap().len(), before + 1);
    assert!(!listed(&gateway, "ci-key").await.contains(&tight.to_owned()));

    // A positive boundary: after the first minimal chat the exact model has
    // five units left, exactly the minimum OpenAI chat admission cost, so it
    // must remain advertised and admit the second minimal chat.
    let exact = "deployment-token-exact";
    let before = seen.lock().unwrap().len();
    let (status, _) = chat(&gateway, "ci-key", exact).await;
    assert_eq!(status, StatusCode::OK, "{exact}: first minimal chat");
    assert_eq!(seen.lock().unwrap().len(), before + 1);
    assert!(listed(&gateway, "ci-key").await.contains(&exact.to_owned()));
    let (status, _) = chat(&gateway, "ci-key", exact).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{exact}: exact remaining minimum cost"
    );
    assert_eq!(seen.lock().unwrap().len(), before + 2);

    let mut wrongly_advertised = Vec::new();
    for model in [
        "deployment-token-starved",
        "credential-token-starved",
        "shared-token-starved",
    ] {
        let before = seen.lock().unwrap().len();
        let (status, _) = chat(&gateway, "ci-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: first minimal chat");
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 1,
            "{model}: first chat reached upstream"
        );

        let (status, _) = chat(&gateway, "ci-key", model).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "{model}: second minimal chat has only one token unit left"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 1,
            "{model}: token-starved second chat made an upstream call"
        );
        if listed(&gateway, "ci-key").await.contains(&model.to_owned()) {
            wrongly_advertised.push(model);
        }
    }
    assert!(
        wrongly_advertised.is_empty(),
        "token-starved models still advertised: {wrongly_advertised:?}"
    );
}

fn free_only_tiny_context_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [("owner", "owner-key"), ("ci", "ci-key")] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[models]]
name = "tiny-context"
[[models.deployments]]
id = "tiny-context"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-tiny-context"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
max_context = 4
"#
    )
}

#[tokio::test]
async fn context_too_small_for_minimal_chat_is_not_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_tiny_context_config(&remote.url(), dir.path()))
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    assert!(
        !listed(&gateway, "ci-key")
            .await
            .contains(&"tiny-context".to_owned()),
        "max_context=4 cannot fit the minimal OpenAI chat cost but was advertised"
    );
    let (status, body) = chat(&gateway, "ci-key", "tiny-context").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "max_context=4 minimal chat: {body}"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        0,
        "max_context=4 chat reached upstream"
    );
}

fn token_floor_config(url: &str, dir: &std::path::Path, cap: u32) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("token-cred", "synthetic-token-cred"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[credentials]]
id = "token-cred"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/token-cred"
quota = {{ tpm = {cap} }}

[[models]]
name = "token-floor"
[[models.deployments]]
id = "token-floor"
credential = "token-cred"
base_url = "{url}/v1"
upstream_model = "up-token-floor"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

#[tokio::test]
async fn subfive_openai_chat_estimates_use_the_five_token_floor() {
    for cap in [4_u32, 5] {
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let remote = TestServer::start(
            Router::new()
                .route("/v1/chat/completions", post(upstream))
                .with_state(seen.clone()),
        )
        .await
        .unwrap();
        let gateway = TestServer::start(
            llmux_server::app(
                RuntimeConfig::parse(&token_floor_config(&remote.url(), dir.path(), cap)).unwrap(),
            )
            .await
            .unwrap(),
        )
        .await
        .unwrap();
        let gateway = gateway.url();

        let advertised = listed(&gateway, "ci-key")
            .await
            .contains(&"token-floor".to_owned());
        let (status, body) = empty_chat(&gateway, "ci-key", "token-floor").await;
        let upstream_calls = seen.lock().unwrap().len();
        if cap == 4 {
            assert!(!advertised, "cap 4 advertised a sub-five-token chat");
            assert_eq!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "cap 4 empty chat: {body}"
            );
            assert_eq!(upstream_calls, 0, "cap 4 empty chat reached upstream");
        } else {
            assert!(advertised, "cap 5 did not advertise the exact floor cost");
            assert_eq!(status, StatusCode::OK, "cap 5 empty chat: {body}");
            assert_eq!(upstream_calls, 1, "cap 5 empty chat missed upstream");
        }
    }
}

fn free_only_cred_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("admin", "admin-key"),
        ("free-cred", "synthetic-free"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]
dashboard_key = "file:{dir}/admin"

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true

[[credentials]]
id = "free-cred"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/free-cred"

[[models]]
name = "free-cred-model"
[[models.deployments]]
id = "free-cred-dep"
credential = "free-cred"
base_url = "{url}/v1"
upstream_model = "up-free-cred"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
    )
}

async fn set_disabled(gateway: &str, id: &str, disabled: bool) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{gateway}/admin/credentials/{id}/disabled"))
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({"disabled": disabled}).to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn disabling_a_free_legs_credential_removes_it_from_the_free_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_cred_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    // Baseline: the credential-backed free leg makes the model free for ci.
    assert_eq!(listed(&gateway, "ci-key").await, ["free-cred-model"]);
    assert_eq!(listed(&gateway, "owner-key").await, ["free-cred-model"]);

    // Disabling the credential behind its only free leg takes the model out
    // of the free-only key's catalog — an expired plan stops counting.
    set_disabled(&gateway, "free-cred", true).await;
    let empty: Vec<String> = Vec::new();
    assert_eq!(listed(&gateway, "ci-key").await, empty);
    // The unrestricted key still sees the model; disable is a routing state,
    // not a config removal.
    assert_eq!(listed(&gateway, "owner-key").await, ["free-cred-model"]);

    // Re-enabling restores the leg and the model returns for the free key.
    set_disabled(&gateway, "free-cred", false).await;
    assert_eq!(listed(&gateway, "ci-key").await, ["free-cred-model"]);
}

static FLAKY_REJECTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static FLAKY_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Serves until `FLAKY_REJECTS` is set, then rejects authentication.
async fn flaky_upstream(Json(_body): Json<Value>) -> Response {
    FLAKY_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if FLAKY_REJECTS.load(std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":{"message":"bad key"}})),
        )
            .into_response();
    }
    Json(json!({
        "id":"ok","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    }))
    .into_response()
}

/// The ci seller key as deployed: free-only, no `models` allowlist, only a
/// `blocked` list. One model per class of the WO-240 "allowed but not
/// servable" audit, plus a parked leg that must stay requestable.
fn free_only_servable_config(url: &str, dir: &std::path::Path) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("admin", "admin-key"),
        ("off-cred", "synthetic-off"),
        ("park-cred", "synthetic-park"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci"]
dashboard_key = "file:{dir}/admin"
request_log = "{dir}/requests.jsonl"

[[server.key_policies]]
key = "file:{dir}/ci"
blocked = ["vendor/blocked-*"]
free_only = true

[[credentials]]
id = "off-cred"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/off-cred"
disabled = true

[[credentials]]
id = "park-cred"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/park-cred"

[[models]]
name = "billed-only"
[[models.deployments]]
id = "billed"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-billed"
billing = "billed"
[[models]]
name = "free-servable"
aliases = ["free-alias"]
[[models.deployments]]
id = "free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "free-off-cred"
[[models.deployments]]
id = "free-off"
credential = "off-cred"
base_url = "{url}/flaky/v1"
upstream_model = "up-free-off"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "free-expired"
[[models.deployments]]
id = "free-expired"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free-expired"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
expires_at = 2020-01-01T00:00:00Z
[[models]]
name = "free-parked"
[[models.deployments]]
id = "free-parked"
credential = "park-cred"
base_url = "{url}/v1"
upstream_model = "up-free-parked"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "free-fallback-only"
[[models.deployments]]
id = "free-fallback"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-free-fallback"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
fallback = true
[[models]]
name = "vendor/blocked-free"
[[models.deployments]]
id = "blocked-free"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "up-blocked-free"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models]]
name = "*"
[[models.deployments]]
id = "catch-all"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "*"
"#
    )
}

#[tokio::test]
async fn free_only_key_is_offered_exactly_the_models_with_free_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .route("/flaky/v1/chat/completions", post(flaky_upstream))
            .with_state(seen.clone()),
    )
    .await
    .unwrap();
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&free_only_servable_config(&remote.url(), dir.path())).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    let gateway = gateway.url();

    // With no allowlist the free-only key's catalog is computed from free
    // legs alone: canonical and alias names that have one, minus `blocked`.
    assert_eq!(
        listed(&gateway, "ci-key").await,
        ["free-alias", "free-parked", "free-servable"]
    );

    // Names the catalog does not offer are not offered for requests either:
    // a model with no free leg the config keeps eligible answers 404 like an
    // unknown model, so a buyer stops retrying it, and no upstream is called.
    for (model, expected, code) in [
        ("billed-only", StatusCode::NOT_FOUND, "model_not_found"),
        ("free-off-cred", StatusCode::NOT_FOUND, "model_not_found"),
        ("free-expired", StatusCode::NOT_FOUND, "model_not_found"),
        (
            "free-fallback-only",
            StatusCode::NOT_FOUND,
            "model_not_found",
        ),
        ("unlisted/model", StatusCode::NOT_FOUND, "model_not_found"),
        (
            "vendor/blocked-free",
            StatusCode::FORBIDDEN,
            "model_not_allowed",
        ),
    ] {
        let (status, body) = chat(&gateway, "ci-key", model).await;
        assert_eq!(status, expected, "{model}: {body}");
        assert_eq!(body["error"]["code"], code, "{model}: {body}");
    }
    assert!(seen.lock().unwrap().is_empty(), "no upstream call");
    // Refused names stay in the request log as zero-attempt unknown-model
    // rows, so demand for unserved models is still measurable.
    let refused = [
        "billed-only",
        "free-off-cred",
        "free-expired",
        "free-fallback-only",
        "unlisted/model",
    ];
    let mut rows: Vec<Value> = Vec::new();
    for _ in 0..40 {
        rows = std::fs::read_to_string(dir.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if rows.len() >= refused.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let logged: Vec<_> = rows
        .iter()
        .map(|row| {
            assert_eq!(row["error_kind"], "unknown_model", "{row}");
            assert_eq!(row["attempts"], 0, "{row}");
            assert!(row.get("deployment").is_none(), "{row}");
            row["model"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(logged, refused);

    for model in ["free-servable", "free-alias", "free-parked"] {
        let (status, body) = chat(&gateway, "ci-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
    assert_eq!(seen_models(&seen), ["up-free", "up-free", "up-free-parked"]);

    // A parked free leg is a temporary state, not a removal: the model leaves
    // the catalog and its requests stay retryable (429), then both come back
    // on their own when the leg is usable again.
    set_disabled(&gateway, "park-cred", true).await;
    assert_eq!(
        listed(&gateway, "ci-key").await,
        ["free-alias", "free-servable"]
    );
    let (status, body) = chat(&gateway, "ci-key", "free-parked").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    set_disabled(&gateway, "park-cred", false).await;
    assert_eq!(
        listed(&gateway, "ci-key").await,
        ["free-alias", "free-parked", "free-servable"]
    );
    let (status, body) = chat(&gateway, "ci-key", "free-parked").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A credential disabled in config is a standing decision, but an admin
    // override that re-enables it until the next reload re-offers the model.
    set_disabled(&gateway, "off-cred", false).await;
    assert_eq!(
        listed(&gateway, "ci-key").await,
        [
            "free-alias",
            "free-off-cred",
            "free-parked",
            "free-servable"
        ]
    );
    let (status, body) = chat(&gateway, "ci-key", "free-off-cred").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // An auth failure then parks that credential. The admin's re-enable still
    // stands, so the model stays requestable and answers a retryable 429
    // without another upstream call — not a terminal 404.
    FLAKY_REJECTS.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _) = chat(&gateway, "ci-key", "free-off-cred").await;
    assert_ne!(status, StatusCode::OK);
    let calls = FLAKY_CALLS.load(std::sync::atomic::Ordering::SeqCst);
    let (status, body) = chat(&gateway, "ci-key", "free-off-cred").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(FLAKY_CALLS.load(std::sync::atomic::Ordering::SeqCst), calls);

    // Keys without the flag keep routing billed and catch-all names.
    for model in ["billed-only", "unlisted/model"] {
        let (status, body) = chat(&gateway, "owner-key", model).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }
}

#[test]
fn key_policies_must_reference_a_client_key() {
    let dir = tempfile::tempdir().unwrap();
    // `other` resolves to a real secret but is not in `client_keys`.
    std::fs::write(dir.path().join("other"), "other-key").unwrap();
    let text = config("http://127.0.0.1:1", dir.path()).replace(
        &format!("key = \"file:{}/ci\"", dir.path().display()),
        &format!("key = \"file:{}/other\"", dir.path().display()),
    );
    let err = RuntimeConfig::parse(&text)
        .err()
        .expect("a policy for a key outside client_keys must be rejected");
    assert!(err.to_string().contains("client_keys"), "{err}");
}
