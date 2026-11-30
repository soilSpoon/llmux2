//! User-owned subscription capacity (`billing = "owned_subscription"`):
//! a free-only key reaches it only by explicit opt-in, probes never do, and
//! every leg on the subscription's account shares one conservative guard.

use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::{header, Request, StatusCode};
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

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<String>>,
    /// Statuses to answer before falling back to 200, in order.
    script: Mutex<Vec<StatusCode>>,
    hold: Option<(Notify, Notify)>,
    /// `Retry-After` sent with a streamed answer that rate-limits after its
    /// first content chunk; the outer `None` means streams never fail.
    stream_429: Option<Option<&'static str>>,
}

async fn upstream(State(state): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response {
    state
        .seen
        .lock()
        .unwrap()
        .push(body["model"].as_str().unwrap().to_owned());
    if let Some((entered, release)) = &state.hold {
        entered.notify_one();
        release.notified().await;
    }
    let scripted = {
        let mut script = state.script.lock().unwrap();
        (!script.is_empty()).then(|| script.remove(0))
    };
    if body["stream"] == true {
        let retry_after = state
            .stream_429
            .expect("this upstream does not stream")
            .map(|wait| (header::RETRY_AFTER, wait));
        // The first content chunk commits the response to the client; the
        // rate limit only arrives after that, inside the event stream.
        let events = concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"rate limit\",\"type\":\"rate_limit_error\",\"code\":429}}\n\n",
        );
        let mut response = (
            [(header::CONTENT_TYPE, "text/event-stream")],
            events.to_owned(),
        )
            .into_response();
        if let Some((name, value)) = retry_after {
            response
                .headers_mut()
                .insert(name, http::HeaderValue::from_static(value));
        }
        return response;
    }
    match scripted {
        Some(status) => (status, [(header::RETRY_AFTER, "120")]).into_response(),
        None => Json(json!({
            "id":"ok","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        }))
        .into_response(),
    }
}

const GUARD: &str = "concurrent = 1, rpm = 2, rph = 3, rpd = 4";

fn config(url: &str, dir: &std::path::Path, guard: &str) -> String {
    for (file, value) in [
        ("owner", "owner-key"),
        ("ci", "ci-key"),
        ("probe", "probe-key"),
        ("ag", "synthetic-subscription"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
    let dir = dir.display();
    let guard = if guard.is_empty() {
        String::new()
    } else {
        // Guards are written `a = 1, b = 2` for brevity; TOML wants lines.
        format!(
            "[[subscription_guards]]\ncredential = \"ag\"\n{}\n",
            guard.replace(", ", "\n")
        )
    };
    format!(
        r#"
[server]
client_keys = ["file:{dir}/owner", "file:{dir}/ci", "file:{dir}/probe"]

[[server.key_policies]]
key = "file:{dir}/ci"
free_only = true
owned_subscription = true

[[server.key_policies]]
key = "file:{dir}/probe"
free_only = true

[[credentials]]
id = "ag"
kind = "api_key"
provider = "openai_compat"
key = "file:{dir}/ag"

{guard}

[[models]]
name = "claude-opus-5.5"
[[models.deployments]]
id = "ag-opus-5-5"
credential = "ag"
base_url = "{url}/v1"
upstream_model = "claude-opus-5-5-low"
billing = "owned_subscription"

[[models]]
name = "claude-sonnet-4.6"
[[models.deployments]]
id = "ag-sonnet-4-6"
credential = "ag"
base_url = "{url}/v1"
upstream_model = "claude-sonnet-4-6"
billing = "owned_subscription"

[[models]]
name = "claude-sonnet-5"
[[models.deployments]]
id = "paid-sonnet-5"
auth = "none"
provider = "openai_compat"
base_url = "{url}/v1"
upstream_model = "claude-sonnet-5"
"#
    )
}

async fn start(state: Arc<Upstream>, guard: &str) -> (tempfile::TempDir, TestServer, TestServer) {
    let remote = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(upstream))
            .with_state(state),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = RuntimeConfig::parse(&config(&remote.url(), dir.path(), guard)).unwrap();
    let gateway = TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap();
    (dir, remote, gateway)
}

async fn chat(gateway: &str, key: &str, model: &str, free_only_header: bool) -> StatusCode {
    send(
        gateway,
        key,
        model,
        free_only_header.then_some("true"),
        false,
    )
    .await
}

async fn send(
    gateway: &str,
    key: &str,
    model: &str,
    free_only_header: Option<&str>,
    stream: bool,
) -> StatusCode {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut request = Request::post(format!("{gateway}/v1/chat/completions"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = free_only_header {
        request = request.header("x-llmux-free-only", value);
    }
    let response = client
        .request(
            request
                .body(Full::new(Bytes::from(
                    json!({"model":model,"stream":stream,"messages":[{"role":"user","content":"hi"}]})
                        .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let _ = response.into_body().collect().await;
    status
}

async fn listed(gateway: &str, key: &str) -> Vec<(String, String)> {
    listed_with(gateway, key, None).await
}

async fn listed_with(
    gateway: &str,
    key: &str,
    free_only_header: Option<&str>,
) -> Vec<(String, String)> {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut request = Request::get(format!("{gateway}/v1/models"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    if let Some(value) = free_only_header {
        request = request.header("x-llmux-free-only", value);
    }
    let response = client
        .request(request.body(Full::new(Bytes::new())).unwrap())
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

fn names(listing: Vec<(String, String)>) -> Vec<String> {
    listing.into_iter().map(|(id, _)| id).collect()
}

fn seen(state: &Upstream) -> Vec<String> {
    state.seen.lock().unwrap().clone()
}

#[tokio::test]
async fn owned_subscription_legs_serve_only_opted_in_free_only_keys() {
    let state = Arc::new(Upstream::default());
    let (_dir, _remote, gateway) = start(state.clone(), GUARD).await;
    let gateway = gateway.url();

    // The opted-in ci key is advertised the owned-subscription models; the
    // billed-only model stays hidden from it.
    assert_eq!(
        names(listed(&gateway, "ci-key").await),
        ["claude-opus-5.5", "claude-sonnet-4.6"]
    );
    // A plain free-only key (the hourly probe and the sweep) never sees them.
    assert!(listed(&gateway, "probe-key").await.is_empty());
    // Owned capacity is not free: the catalog keeps labelling it billed so the
    // sweep never spends the subscription's scarce quota.
    assert_eq!(
        listed(&gateway, "owner-key").await,
        [
            ("claude-opus-5.5".to_owned(), "billed".to_owned()),
            ("claude-sonnet-4.6".to_owned(), "billed".to_owned()),
            ("claude-sonnet-5".to_owned(), "billed".to_owned()),
        ]
    );

    // Neither a free-only probe key nor the per-request free-only header can
    // reach an owned leg: both fail without any upstream call. The probe key
    // has no leg this request may use, so the model is unknown to it (404),
    // the same answer `/v1/models` gives by omitting it.
    assert_eq!(
        chat(&gateway, "probe-key", "claude-opus-5.5", false).await,
        StatusCode::NOT_FOUND
    );
    // The plain owner key is not a free-only policy, so the header only closes
    // owned legs at routing time: the refusal stays the executor's 429.
    assert_eq!(
        chat(&gateway, "owner-key", "claude-opus-5.5", true).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(seen(&state).is_empty(), "no upstream call");

    // The exception never crosses model identity: an owned 5.5 leg does not
    // serve a request for sonnet 5, whose only leg is billed. That model is
    // not offered to this key at all, so it is unknown rather than exhausted.
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-5", false).await,
        StatusCode::NOT_FOUND
    );
    assert!(seen(&state).is_empty(), "no upstream call");

    assert_eq!(
        chat(&gateway, "ci-key", "claude-opus-5.5", false).await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);

    // A plain key may spend the owner's own subscription without an opt-in: an
    // owned leg is not free capacity, and a plain key may already use billed
    // legs. The opt-in exists to widen a *free-only* key, not to gate the
    // owner's own key.
    assert_eq!(
        chat(&gateway, "owner-key", "claude-opus-5.5", false).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn subscription_guard_caps_concurrency_across_the_accounts_models() {
    let state = Arc::new(Upstream {
        hold: Some((Notify::new(), Notify::new())),
        ..Default::default()
    });
    let (_dir, _remote, gateway) = start(state.clone(), GUARD).await;
    let gateway = gateway.url();

    let first_gateway = gateway.clone();
    let first =
        tokio::spawn(async move { chat(&first_gateway, "ci-key", "claude-opus-5.5", false).await });
    let (entered, release) = state.hold.as_ref().unwrap();
    entered.notified().await;

    // concurrent = 1 belongs to the account, not to one model's leg: a
    // request for a different model on the same subscription waits its turn
    // instead of opening a second stream.
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false),
    )
    .await
    .expect("a second stream on the account was opened instead of refused");
    assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);
    release.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn subscription_guard_caps_requests_per_minute_hour_and_day() {
    let state = Arc::new(Upstream::default());
    let (_dir, _remote, gateway) = start(state.clone(), GUARD).await;
    let gateway = gateway.url();
    let ok = StatusCode::OK;
    let limited = StatusCode::TOO_MANY_REQUESTS;
    let step = |secs| async move {
        pause();
        advance(Duration::from_secs(secs)).await;
        resume();
    };

    // rpm = 2 across both models of the account.
    assert_eq!(chat(&gateway, "ci-key", "claude-opus-5.5", false).await, ok);
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        ok
    );
    assert_eq!(
        chat(&gateway, "ci-key", "claude-opus-5.5", false).await,
        limited
    );
    // rph = 3: a new minute admits one more, then the hour is spent.
    step(61).await;
    assert_eq!(chat(&gateway, "ci-key", "claude-opus-5.5", false).await, ok);
    step(61).await;
    assert_eq!(
        chat(&gateway, "ci-key", "claude-opus-5.5", false).await,
        limited
    );
    // rpd = 4: a new hour admits one more, then the day is spent.
    step(3_600).await;
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        ok
    );
    step(3_600).await;
    assert_eq!(
        chat(&gateway, "ci-key", "claude-opus-5.5", false).await,
        limited
    );
    // The owner's own traffic draws on the same account guard.
    assert_eq!(
        chat(&gateway, "owner-key", "claude-opus-5.5", false).await,
        limited
    );
    assert_eq!(
        seen(&state).len(),
        4,
        "refused requests never reached upstream"
    );
    step(86_400).await;
    assert_eq!(chat(&gateway, "ci-key", "claude-opus-5.5", false).await, ok);
}

#[tokio::test]
async fn a_rate_limit_on_an_owned_leg_parks_the_whole_account_until_retry_after() {
    let state = Arc::new(Upstream {
        script: Mutex::new(vec![StatusCode::TOO_MANY_REQUESTS]),
        ..Default::default()
    });
    let (_dir, _remote, gateway) = start(
        state.clone(),
        "concurrent = 2, rpm = 60, rph = 600, rpd = 6000",
    )
    .await;
    let gateway = gateway.url();

    assert_eq!(
        chat(&gateway, "ci-key", "claude-opus-5.5", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The 429 is an account signal: the sibling model on the same
    // subscription is parked too, with no retry burst against upstream.
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);
    assert!(names(listed(&gateway, "ci-key").await).is_empty());

    pause();
    advance(Duration::from_secs(121)).await;
    resume();
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low", "claude-sonnet-4-6"]);
}

#[tokio::test]
async fn an_explicit_free_only_header_overrides_the_keys_owned_subscription_opt_in() {
    let state = Arc::new(Upstream::default());
    let (_dir, _remote, gateway) = start(state.clone(), GUARD).await;
    let gateway = gateway.url();

    // The header is the probe/sweep's own promise not to spend: even on the
    // opted-in key, it hides owned-only models from discovery...
    assert!(listed_with(&gateway, "ci-key", Some("true"))
        .await
        .is_empty());
    // ...and from the plain owner key's discovery too.
    assert_eq!(
        names(listed_with(&gateway, "owner-key", Some("true")).await),
        Vec::<String>::new()
    );
    // ...and never reaches the subscription upstream. With owned legs closed,
    // the opted-in key has no leg these models may use, so they are unknown to
    // it (404) rather than a retryable 429.
    assert_eq!(
        send(&gateway, "ci-key", "claude-opus-5.5", Some("true"), false).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&gateway, "ci-key", "claude-sonnet-4.6", Some("true"), true).await,
        StatusCode::NOT_FOUND
    );
    assert!(seen(&state).is_empty(), "no upstream call");

    // Without the header, or with an explicit `false`, the key's opt-in holds.
    assert_eq!(
        names(listed_with(&gateway, "ci-key", Some("false")).await),
        ["claude-opus-5.5", "claude-sonnet-4.6"]
    );
    assert_eq!(
        send(&gateway, "ci-key", "claude-opus-5.5", Some("false"), false).await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);
}

/// Streams a request on the opus leg whose upstream rate-limits after the
/// first content chunk, so the 429 arrives after the response is committed.
async fn rate_limited_mid_stream(
    retry_after: Option<&'static str>,
) -> (Arc<Upstream>, String, impl Sized) {
    let state = Arc::new(Upstream {
        stream_429: Some(retry_after),
        ..Default::default()
    });
    let (dir, remote, gateway) = start(
        state.clone(),
        "concurrent = 2, rpm = 60, rph = 600, rpd = 6000",
    )
    .await;
    let url = gateway.url();
    // The client already got a 200 and the first chunk: nothing replays.
    assert_eq!(
        send(&url, "ci-key", "claude-opus-5.5", None, true).await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"], "no stream replay");
    (state, url, (dir, remote, gateway))
}

#[tokio::test]
async fn a_rate_limit_after_the_stream_commits_parks_the_whole_account_until_retry_after() {
    let (state, gateway, _servers) = rate_limited_mid_stream(Some("120")).await;

    // The sibling model on the same subscription is parked too.
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(names(listed(&gateway, "ci-key").await).is_empty());
    // Still parked just before the provider's hint runs out.
    pause();
    advance(Duration::from_secs(119)).await;
    resume();
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);

    pause();
    advance(Duration::from_secs(2)).await;
    resume();
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::OK
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low", "claude-sonnet-4-6"]);
}

#[tokio::test]
async fn a_mid_stream_rate_limit_without_retry_after_parks_the_account_for_the_default_cooldown() {
    let (state, gateway, _servers) = rate_limited_mid_stream(None).await;

    // No hint: the whole account waits out the strike backoff, which starts
    // at `cooldown.default_ms` (30 s unless configured).
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    pause();
    advance(Duration::from_secs(29)).await;
    resume();
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(seen(&state), ["claude-opus-5-5-low"]);

    pause();
    advance(Duration::from_secs(2)).await;
    resume();
    assert_eq!(
        chat(&gateway, "ci-key", "claude-sonnet-4.6", false).await,
        StatusCode::OK
    );
}

fn rejected(text: &str) -> String {
    RuntimeConfig::parse(text)
        .err()
        .expect("config must be rejected")
        .to_string()
}

#[test]
fn owned_subscription_legs_require_an_account_guard() {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:1";
    assert!(RuntimeConfig::parse(&config(url, dir.path(), GUARD)).is_ok());

    let err = rejected(&config(url, dir.path(), ""));
    assert!(err.contains("subscription_guards"), "{err}");

    for guard in [
        "concurrent = 0, rpm = 2, rph = 3, rpd = 4",
        "concurrent = 1, rpm = 0, rph = 3, rpd = 4",
        "concurrent = 1, rpm = 2, rph = 0, rpd = 4",
        "concurrent = 1, rpm = 2, rph = 3, rpd = 0",
        "concurrent = 1, rpm = 2, rph = 3",
    ] {
        let err = rejected(&config(url, dir.path(), guard));
        assert!(err.contains("subscription_guards"), "{guard}: {err}");
    }

    let unknown = config(url, dir.path(), GUARD).replace(
        "credential = \"ag\"\nconcurrent",
        "credential = \"nope\"\nconcurrent",
    );
    let err = rejected(&unknown);
    assert!(err.contains("subscription_guards"), "{err}");

    let duplicate = config(url, dir.path(), GUARD).replace(
        "[[models]]\nname = \"claude-opus-5.5\"",
        &format!(
            "[[subscription_guards]]\ncredential = \"ag\"\n{}\n\n[[models]]\nname = \"claude-opus-5.5\"",
            GUARD.replace(", ", "\n")
        ),
    );
    let err = rejected(&duplicate);
    assert!(err.contains("subscription_guards"), "{err}");

    // An anonymous leg has no account to guard.
    let anonymous = config(url, dir.path(), GUARD).replace(
        "upstream_model = \"claude-sonnet-5\"",
        "upstream_model = \"claude-sonnet-5\"\nbilling = \"owned_subscription\"",
    );
    let err = rejected(&anonymous);
    assert!(err.contains("owned_subscription"), "{err}");
}

#[test]
fn owned_subscription_opt_in_only_widens_a_free_only_key() {
    let dir = tempfile::tempdir().unwrap();
    let text = config("http://127.0.0.1:1", dir.path(), GUARD).replace(
        "free_only = true\nowned_subscription = true",
        "owned_subscription = true",
    );
    let err = rejected(&text);
    assert!(err.contains("owned_subscription"), "{err}");
}
