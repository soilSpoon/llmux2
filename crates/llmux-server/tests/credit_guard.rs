//! Synthetic shared-credit pools fail closed, stay isolated, and reserve
//! budget atomically before any upstream call. All upstreams are loopback.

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
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;

const MODEL: &str = "claude-sonnet-5.5";
const FUTURE: &str = "2099-01-01T00:00:00Z";
const PAST: &str = "2000-01-01T00:00:00Z";

#[derive(Default)]
struct Upstream {
    hits: AtomicUsize,
    statuses: Mutex<Vec<StatusCode>>,
    hold: Option<(Notify, Notify, AtomicBool)>,
}

async fn upstream(State(state): State<Arc<Upstream>>, Json(_body): Json<Value>) -> Response {
    state.hits.fetch_add(1, Ordering::Relaxed);
    if let Some((entered, release, armed)) = &state.hold {
        if armed.swap(false, Ordering::Relaxed) {
            entered.notify_one();
            release.notified().await;
        }
    }
    let status = state
        .statuses
        .lock()
        .unwrap()
        .pop()
        .unwrap_or(StatusCode::OK);
    if status == StatusCode::OK {
        Json(json!({
            "id":"ok","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        })).into_response()
    } else {
        (
            status,
            Json(json!({"error":{"type":"synthetic_upstream_error","message":"synthetic"}})),
        )
            .into_response()
    }
}

fn pool(name: &str, budget: Option<u64>, reset: Option<&str>, valid: Option<&str>) -> String {
    let budget = budget.map_or(String::new(), |micros| {
        format!("budget_micros = {micros}\n")
    });
    let reset = reset.map_or(String::new(), |stamp| format!("reset_at = {stamp}\n"));
    let valid = valid.map_or(String::new(), |stamp| format!("valid_until = {stamp}\n"));
    format!("[[credit_pools]]\nname = \"{name}\"\nreserve_micros_per_request = 1000\n{budget}{reset}{valid}")
}

/// `legs` is `(priority, pool)` for the exact Sonnet model. `extra_top_probe`
/// adds a second opaque model bound only to the valid top pool.
fn config(
    url: &str,
    dir: &std::path::Path,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
) -> String {
    std::fs::write(dir.join("owner"), "owner-key").unwrap();
    std::fs::write(dir.join("opendesign"), "synthetic-opendesign-key").unwrap();
    let dir = dir.display();
    let deployments = legs
        .iter()
        .map(|(priority, pool)| {
            format!(
                r#"
[[models.deployments]]
id = "sonnet-{pool}-{priority}"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "{MODEL}"
shared_quota = "{pool}"
priority = {priority}
"#
            )
        })
        .collect::<String>();
    let probe = if extra_top_probe {
        format!(
            r#"

[[models]]
name = "top-probe"
[[models.deployments]]
id = "top-probe-leg"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "opendesign-top-probe"
shared_quota = "top"
priority = 0
"#
        )
    } else {
        String::new()
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner"]

[[credentials]]
id = "opendesign"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/opendesign"

{}

[[models]]
name = "{MODEL}"
{}
{}
"#,
        pools.join("\n"),
        deployments,
        probe
    )
}

async fn start(
    state: Arc<Upstream>,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
) -> (tempfile::TempDir, TestServer, TestServer) {
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(state),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = RuntimeConfig::parse(&config(
        &remote.url(),
        dir.path(),
        pools,
        legs,
        extra_top_probe,
    ))
    .unwrap();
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

fn valid(name: &str, budget: u64) -> String {
    pool(name, Some(budget), Some(FUTURE), Some(FUTURE))
}

#[tokio::test]
async fn missing_trusted_budget_or_reset_blocks_before_upstream() {
    let state = Arc::new(Upstream::default());
    let pools = [pool("coding", None, None, None)];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    assert_eq!(
        chat(&gateway.url(), MODEL).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn stale_trusted_budget_or_reset_blocks_before_upstream() {
    let state = Arc::new(Upstream::default());
    let pools = [pool("coding", Some(1_000), Some(PAST), Some(PAST))];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    assert_eq!(
        chat(&gateway.url(), MODEL).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn exhausted_pool_neither_reserves_nor_falls_through_to_the_other_pool() {
    let state = Arc::new(Upstream::default());
    let pools = [valid("coding", 0), valid("top", 1_000)];
    let (_dir, _remote, gateway) =
        start(state.clone(), &pools, &[(0, "coding"), (1, "top")], true).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.hits.load(Ordering::Relaxed), 0);
    assert_eq!(
        chat(&gateway, "top-probe").await,
        StatusCode::OK,
        "the top pool reservation was not spent by the blocked Sonnet request"
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn concurrent_admission_cannot_double_reserve_the_same_budget() {
    let state = Arc::new(Upstream {
        hold: Some((Notify::new(), Notify::new(), AtomicBool::new(true))),
        ..Default::default()
    });
    let pools = [valid("coding", 1_000)];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    let gateway = gateway.url();
    let first_gateway = gateway.clone();
    let first = tokio::spawn(async move { chat(&first_gateway, MODEL).await });
    let (entered, release, _) = state.hold.as_ref().unwrap();
    entered.notified().await;
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
    release.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn upstream_429_does_not_burn_the_other_pool() {
    let state = Arc::new(Upstream {
        statuses: Mutex::new(vec![StatusCode::TOO_MANY_REQUESTS]),
        ..Default::default()
    });
    let pools = [valid("coding", 10_000), valid("top", 1_000)];
    let (_dir, _remote, gateway) =
        start(state.clone(), &pools, &[(0, "coding"), (1, "top")], true).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        state.hits.load(Ordering::Relaxed),
        1,
        "no fallback send into the top pool"
    );
    assert_eq!(
        chat(&gateway, "top-probe").await,
        StatusCode::OK,
        "top's reservation remains available"
    );
}

#[tokio::test]
async fn upstream_502_and_503_use_existing_failover_not_endless_retry() {
    for status in [StatusCode::BAD_GATEWAY, StatusCode::SERVICE_UNAVAILABLE] {
        let state = Arc::new(Upstream {
            statuses: Mutex::new(vec![status]),
            ..Default::default()
        });
        let pools = [valid("coding", 10_000), valid("top", 10_000)];
        let (_dir, _remote, gateway) =
            start(state.clone(), &pools, &[(0, "coding"), (1, "top")], false).await;
        assert_eq!(chat(&gateway.url(), MODEL).await, StatusCode::OK);
        assert_eq!(
            state.hits.load(Ordering::Relaxed),
            2,
            "one transient failure, one failover send, no retry loop"
        );
    }
}
