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
        // A named wait makes the gateway cool this leg down, as a real
        // provider's 429 would.
        (
            status,
            [(http::header::RETRY_AFTER, "2")],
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
/// adds a second opaque model bound only to the valid top pool, and
/// `plain_sibling` a leg on the same credential that binds no pool.
fn config(
    url: &str,
    dir: &std::path::Path,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
    plain_sibling: bool,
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
    let plain = if plain_sibling {
        format!(
            r#"
[[models.deployments]]
id = "sonnet-plain"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "{MODEL}"
priority = 1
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
{}{}
"#,
        pools.join("\n"),
        deployments,
        plain,
        probe
    )
}

async fn start(
    state: Arc<Upstream>,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
) -> (tempfile::TempDir, TestServer, TestServer) {
    start_with_plain(state, pools, legs, extra_top_probe, false).await
}

async fn start_with_plain(
    state: Arc<Upstream>,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
    plain_sibling: bool,
) -> (tempfile::TempDir, TestServer, TestServer) {
    start_with(state, pools, legs, extra_top_probe, plain_sibling, |text| {
        text
    })
    .await
}

async fn start_with(
    state: Arc<Upstream>,
    pools: &[String],
    legs: &[(i32, &str)],
    extra_top_probe: bool,
    plain_sibling: bool,
    adjust: impl FnOnce(String) -> String,
) -> (tempfile::TempDir, TestServer, TestServer) {
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(state),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let text = adjust(config(
        &remote.url(),
        dir.path(),
        pools,
        legs,
        extra_top_probe,
        plain_sibling,
    ));
    let cfg = RuntimeConfig::parse(&text).unwrap();
    let gateway = TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap();
    (dir, remote, gateway)
}

/// The `billing` label a free-only probe's `/v1/models` gives `model` for the
/// owner key; `None` when that list omits the model.
async fn free_only_billing(gateway: &str, model: &str) -> Option<String> {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Full<axum::body::Bytes>>();
    let response = client
        .request(
            http::Request::get(format!("{gateway}/v1/models"))
                .header(http::header::AUTHORIZATION, "Bearer owner-key")
                .header("x-llmux-free-only", "true")
                .body(http_body_util::Full::new(axum::body::Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(response.into_parts().1)
        .await
        .unwrap()
        .to_bytes();
    let list: Value = serde_json::from_slice(&body).unwrap();
    list["data"]
        .as_array()?
        .iter()
        .find(|entry| entry["id"] == model)
        .and_then(|entry| entry["billing"].as_str())
        .map(str::to_owned)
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

/// Discovery and admission agree on credit: once the only free leg's pool
/// is spent, a free-only probe's `/v1/models` drops the model, exactly as a
/// free-only request to it is refused.
#[tokio::test]
async fn model_discovery_drops_a_model_whose_only_free_leg_is_a_spent_credit_pool() {
    let state = Arc::new(Upstream::default());
    let pools = [valid("coding", 1_000)];
    let (_dir, _remote, gateway) = start_with(
        state.clone(),
        &pools,
        &[(0, "coding")],
        false,
        false,
        |text| {
            text.replace(
                "priority = 0",
                "priority = 0\nbilling = \"free\"\nquota = { fixed = [ { unit = \"tokens\", max = 100000000, span_secs = 86400, anchor = \"2026-12-01T00:00:00Z\" } ] }",
            )
        },
    )
    .await;
    let gateway = gateway.url();
    assert_eq!(
        free_only_billing(&gateway, MODEL).await.as_deref(),
        Some("free"),
        "a pool with credit keeps its free leg listed"
    );
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        free_only_billing(&gateway, MODEL).await,
        None,
        "a spent pool's leg is not a usable free route"
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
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

/// Two legs on one credential bound to two different pools, plus a probe
/// model bound only to the second pool. The config lives in a file so
/// `/admin/reload` can rebuild the gateway from it.
async fn start_file(
    state: Arc<Upstream>,
    budget_coding: u64,
) -> (tempfile::TempDir, TestServer, TestServer) {
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(state),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let dir_path = dir.path().display();
    std::fs::write(dir.path().join("owner"), "owner-key").unwrap();
    std::fs::write(dir.path().join("admin"), "admin-key").unwrap();
    std::fs::write(dir.path().join("opendesign"), "synthetic-opendesign-key").unwrap();
    std::fs::write(
        &path,
        format!(
            r#"
[server]
client_keys = ["file:{dir_path}/owner"]
dashboard_key = "file:{dir_path}/admin"

[[credentials]]
id = "opendesign"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir_path}/opendesign"

[[credit_pools]]
name = "coding"
reserve_micros_per_request = 1000
budget_micros = {budget_coding}
reset_at = 2099-01-01T00:00:00Z
valid_until = 2099-01-01T00:00:00Z

[[credit_pools]]
name = "top"
reserve_micros_per_request = 1000
budget_micros = 10000
reset_at = 2099-01-01T00:00:00Z
valid_until = 2099-01-01T00:00:00Z

[[models]]
name = "{MODEL}"
[[models.deployments]]
id = "sonnet-coding"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "{MODEL}"
shared_quota = "coding"
priority = 0

[[models.deployments]]
id = "sonnet-top"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "{MODEL}"
shared_quota = "top"
priority = 1

[[models]]
name = "top-probe"
[[models.deployments]]
id = "top-probe-leg"
credential = "opendesign"
base_url = "{url}/v1"
upstream_model = "opendesign-top-probe"
shared_quota = "top"
priority = 0
"#,
            url = remote.url()
        ),
    )
    .unwrap();
    let router = llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path))
        .await
        .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    (dir, remote, gateway)
}

async fn admin_reload(gateway: &str) -> StatusCode {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Full<axum::body::Bytes>>();
    let response = client
        .request(
            http::Request::post(format!("{gateway}/admin/reload"))
                .header(http::header::AUTHORIZATION, "Bearer admin-key")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(http_body_util::Full::new(axum::body::Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let _ = http_body_util::BodyExt::collect(response.into_body()).await;
    status
}

async fn chat_with_retry_after(gateway: &str, model: &str) -> (StatusCode, Option<String>) {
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
    let retry_after = response
        .headers()
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let _ = http_body_util::BodyExt::collect(response.into_body()).await;
    (status, retry_after)
}

/// A reload with unchanged credit input must not hand back an exhausted
/// budget: reservations outlive the executor that made them.
#[tokio::test]
async fn unchanged_reload_keeps_spent_credit_reservations() {
    let state = Arc::new(Upstream::default());
    let (_dir, _remote, gateway) = start_file(state.clone(), 2_000).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    assert_eq!(
        chat(&gateway, MODEL).await,
        StatusCode::TOO_MANY_REQUESTS,
        "coding is spent; the top pool must not be spent as a fallback"
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 2);
    assert_eq!(admin_reload(&gateway).await, StatusCode::OK);
    assert_eq!(
        chat(&gateway, MODEL).await,
        StatusCode::TOO_MANY_REQUESTS,
        "an unchanged reload must not refill the spent coding budget"
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 2);
}

/// When only credit denial keeps every candidate out, the response must not
/// tell the client to retry immediately.
#[tokio::test]
async fn credit_denied_response_omits_zero_retry_after() {
    let state = Arc::new(Upstream::default());
    let pools = [pool("coding", Some(1_000), None, Some(FUTURE))];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    let (status, retry_after) = chat_with_retry_after(&gateway.url(), MODEL).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        retry_after.is_none(),
        "a credit denial must not send Retry-After: {retry_after:?}"
    );
    assert_eq!(state.hits.load(Ordering::Relaxed), 0);
}

/// A spent pool whose trusted input names a reset answers with that reset:
/// the pool is the only candidate, so its recovery is the soonest one.
#[tokio::test]
async fn spent_pool_with_reset_names_its_reset_in_retry_after() {
    let state = Arc::new(Upstream::default());
    let pools = [valid("coding", 1_000)];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    let (status, retry_after) = chat_with_retry_after(&gateway, MODEL).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
    let retry_after = retry_after.expect("a spent pool with a reset must send Retry-After");
    let seconds: u64 = retry_after.parse().unwrap();
    assert!(
        seconds > 3_600,
        "Retry-After must name the pool's reset, got {retry_after:?}"
    );
}

/// A spent credit pool denies credit, but a sibling leg without a pool that
/// is cooling down recovers on its own. The hint names the soonest recovery
/// among the remaining candidates, not the pool's reset, which may be years
/// away.
#[tokio::test]
async fn credit_denial_keeps_the_soonest_sibling_recovery_in_retry_after() {
    // The second upstream call answers 429 with a two-second wait; the
    // first spends the coding pool on a 200.
    let state = Arc::new(Upstream {
        statuses: Mutex::new(vec![StatusCode::TOO_MANY_REQUESTS, StatusCode::OK]),
        ..Default::default()
    });
    let pools = [valid("coding", 1_000)];
    let (_dir, _remote, gateway) =
        start_with_plain(state.clone(), &pools, &[(0, "coding")], false, true).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    assert_eq!(
        chat(&gateway, MODEL).await,
        StatusCode::TOO_MANY_REQUESTS,
        "coding is spent and the pool-less sibling answers 429"
    );
    let (status, retry_after) = chat_with_retry_after(&gateway, MODEL).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        state.hits.load(Ordering::Relaxed),
        2,
        "a denied request must not reach upstream"
    );
    let seconds: u64 = retry_after
        .expect("a denied request with a recovering sibling must send Retry-After")
        .parse()
        .unwrap();
    assert!(
        seconds < 60,
        "Retry-After must follow the sibling's recovery, got {seconds}"
    );
}

/// A second pool on the same account is kept out by the first pool's denial
/// (`credit_pool_isolated`). Its unused credit is not a recovery instant, so
/// the hint names the spent pool's reset rather than promising `0`.
#[tokio::test]
async fn isolated_pool_credit_is_not_reported_as_immediate_recovery() {
    let state = Arc::new(Upstream::default());
    let pools = [valid("coding", 1_000), valid("top", 1_000)];
    let (_dir, _remote, gateway) =
        start(state.clone(), &pools, &[(0, "coding"), (1, "top")], false).await;
    let gateway = gateway.url();
    assert_eq!(chat(&gateway, MODEL).await, StatusCode::OK);
    let (status, retry_after) = chat_with_retry_after(&gateway, MODEL).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
    let seconds: u64 = retry_after
        .expect("an isolated pool must not suppress the spent pool's reset")
        .parse()
        .unwrap();
    assert!(
        seconds > 3_600,
        "Retry-After must name the spent pool's reset, got {seconds}"
    );
}

/// A credit-backed route with budget left that meets an upstream 429 still
/// names the upstream's wait: the limit came from upstream, not from a
/// credit denial, so the route is not isolated from its own recovery.
#[tokio::test]
async fn upstream_limited_credit_route_keeps_its_retry_after() {
    let state = Arc::new(Upstream {
        statuses: Mutex::new(vec![StatusCode::TOO_MANY_REQUESTS]),
        ..Default::default()
    });
    let pools = [valid("coding", 10_000)];
    let (_dir, _remote, gateway) = start(state.clone(), &pools, &[(0, "coding")], false).await;
    let (status, retry_after) = chat_with_retry_after(&gateway.url(), MODEL).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.hits.load(Ordering::Relaxed), 1);
    let seconds: u64 = retry_after
        .expect("an upstream-limited credit route must send Retry-After")
        .parse()
        .unwrap();
    assert!(
        seconds < 60,
        "Retry-After must follow the upstream's wait, got {seconds}"
    );
}
