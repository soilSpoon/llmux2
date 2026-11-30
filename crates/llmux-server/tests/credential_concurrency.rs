//! A credential's `quota.concurrent` is one in-flight cap shared by every
//! deployment on the credential — providers that limit concurrent requests
//! per account (for example freemodel.in) cannot be overspent by spreading
//! traffic across the account's models. Overflow falls back to the next leg.

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::StatusCode;
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<String>>,
    /// Holds only the first request that arrives, so the occupying stream
    /// does not also trap the fallback leg's send.
    hold: Option<(Notify, Notify, AtomicBool)>,
}

async fn upstream(State(state): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response {
    state
        .seen
        .lock()
        .unwrap()
        .push(body["model"].as_str().unwrap().to_owned());
    if let Some((entered, release, armed)) = &state.hold {
        if armed.swap(false, Ordering::Relaxed) {
            entered.notify_one();
            release.notified().await;
        }
    }
    Json(json!({
        "id":"ok","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    }))
    .into_response()
}

/// `m-b` gets a fallback leg on a second credential when `fallback` is set,
/// and credential `fm` gets a subscription guard at `guard` concurrent when
/// one is given.
fn config(
    url: &str,
    dir: &std::path::Path,
    fallback: bool,
    cap: u32,
    guard: Option<u32>,
) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("fm", "fm-secret"),
        ("alt", "alt-secret"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    let fallback = if fallback {
        format!(
            r#"
[[models.deployments]]
id = "m-b-alt"
credential = "alt"
base_url = "{url}/v1"
upstream_model = "m-b-alt"
priority = 10
"#
        )
    } else {
        String::new()
    };
    let guard = if let Some(concurrent) = guard {
        format!(
            "[[subscription_guards]]\ncredential = \"fm\"\nconcurrent = {concurrent}\nrpm = 600\nrph = 6000\nrpd = 60000\n"
        )
    } else {
        String::new()
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner"]

[[credentials]]
id = "fm"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/fm"
quota = {{ concurrent = {cap} }}

[[credentials]]
id = "alt"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/alt"
{guard}
[[models]]
name = "m-a"
[[models.deployments]]
id = "m-a-fm"
credential = "fm"
base_url = "{url}/v1"
upstream_model = "m-a-fm"

[[models]]
name = "m-b"
[[models.deployments]]
id = "m-b-fm"
credential = "fm"
base_url = "{url}/v1"
upstream_model = "m-b-fm"
priority = 0
{fallback}"#
    )
}

async fn start(
    state: Arc<Upstream>,
    fallback: bool,
    cap: u32,
    guard: Option<u32>,
) -> (tempfile::TempDir, TestServer, TestServer) {
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(state),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg =
        RuntimeConfig::parse(&config(&remote.url(), dir.path(), fallback, cap, guard)).unwrap();
    let gateway = TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap();
    (dir, remote, gateway)
}

async fn chat(gateway: &str, model: &str) -> StatusCode {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Full<axum::body::Bytes>>();
    let response = client
        .request(
            http::Request::post(format!("{gateway}/v1/chat/completions"))
                .header(http::header::AUTHORIZATION, "Bearer owner-key")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(http_body_util::Full::new(axum::body::Bytes::from(
                    json!({"model":model,"messages":[{"role":"user","content":"hi"}]}).to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let _ = http_body_util::BodyExt::collect(response.into_body()).await;
    status
}

fn seen(state: &Upstream) -> Vec<String> {
    state.seen.lock().unwrap().clone()
}

#[tokio::test]
async fn credential_concurrency_cap_is_shared_across_the_accounts_models() {
    let state = Arc::new(Upstream {
        hold: Some((Notify::new(), Notify::new(), AtomicBool::new(true))),
        ..Default::default()
    });
    let (_dir, _remote, gateway) = start(state.clone(), false, 1, None).await;
    let gateway = gateway.url();

    let first_gateway = gateway.clone();
    let first = tokio::spawn(async move { chat(&first_gateway, "m-a").await });
    let (entered, release, _) = state.hold.as_ref().unwrap();
    entered.notified().await;

    // concurrent = 1 belongs to the account, not to one model's leg: a
    // request for a different model on the same credential cannot open a
    // second upstream stream.
    let second = tokio::time::timeout(Duration::from_secs(5), chat(&gateway, "m-b"))
        .await
        .expect("a second stream on the account was opened instead of refused");
    assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(seen(&state), ["m-a-fm"]);
    release.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn credential_concurrency_overflow_falls_back_to_the_next_leg() {
    let state = Arc::new(Upstream {
        hold: Some((Notify::new(), Notify::new(), AtomicBool::new(true))),
        ..Default::default()
    });
    let (_dir, _remote, gateway) = start(state.clone(), true, 1, None).await;
    let gateway = gateway.url();

    let first_gateway = gateway.clone();
    let first = tokio::spawn(async move { chat(&first_gateway, "m-a").await });
    let (entered, release, _) = state.hold.as_ref().unwrap();
    entered.notified().await;

    // The gated leg is skipped, not waited on: the request takes the
    // next-priority leg on the other credential instead of queueing for the
    // account's in-flight slot.
    assert_eq!(chat(&gateway, "m-b").await, StatusCode::OK);
    assert_eq!(seen(&state), ["m-a-fm", "m-b-alt"]);
    release.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
}

/// A credential carrying both a `quota.concurrent` and a subscription guard
/// gets the tighter of the two caps, whichever side is lower.
#[tokio::test]
async fn credential_concurrency_takes_the_tighter_of_guard_and_quota_caps() {
    for (cap, guard) in [(1, 2), (3, 1)] {
        let state = Arc::new(Upstream {
            hold: Some((Notify::new(), Notify::new(), AtomicBool::new(true))),
            ..Default::default()
        });
        let (_dir, _remote, gateway) = start(state.clone(), false, cap, Some(guard)).await;
        let gateway = gateway.url();

        let first_gateway = gateway.clone();
        let first = tokio::spawn(async move { chat(&first_gateway, "m-a").await });
        let (entered, release, _) = state.hold.as_ref().unwrap();
        entered.notified().await;

        // min(cap, guard) = 1 in both orderings: a second stream on the
        // account is refused, so neither the quota-only nor the guard-only
        // cap — nor the looser of the two — is what applies.
        let second = tokio::time::timeout(Duration::from_secs(5), chat(&gateway, "m-b"))
            .await
            .expect("a second stream on the account was opened instead of refused");
        assert_eq!(
            second,
            StatusCode::TOO_MANY_REQUESTS,
            "cap {cap}, guard {guard}"
        );
        assert_eq!(seen(&state), ["m-a-fm"]);
        release.notify_one();
        assert_eq!(first.await.unwrap(), StatusCode::OK);
    }
}
