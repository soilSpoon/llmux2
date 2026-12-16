//! The free-limit ledger (G6) changes routing from the state file alone: a
//! `[[ledger]]` row whose usage is past 90% of its cap parks the legs on
//! that credential until the ledger's reset, and a 402 from a leg parks
//! every leg on its credential (a balance 402 until the re-check, a
//! subscription-only 402 for good). A credential the config disables is
//! never enabled by any of this.

use axum::{response::IntoResponse, routing::post, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};

fn env() {
    std::env::set_var("LLMUX_LEDGER_CLIENT", "client-key");
    std::env::set_var("LLMUX_LEDGER_ADMIN", "admin-key");
    std::env::set_var("LLMUX_LEDGER_PROVIDER", "provider-key");
}

/// An upstream that answers every request with `status` and `body`.
async fn upstream(status: StatusCode, body: &'static str) -> TestServer {
    TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = body;
            async move {
                (
                    status,
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_owned(),
                )
                    .into_response()
            }
        }),
    ))
    .await
    .unwrap()
}

fn ok(content: &'static str, prompt_tokens: u64) -> String {
    format!(
        r#"{{"id":"ok","object":"chat.completion","choices":[{{"index":0,"message":{{"role":"assistant","content":"{content}"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":{prompt_tokens},"completion_tokens":0}}}}"#
    )
}

/// Three legs of one model: `leg-a` and `leg-b` on credential `key`, `leg-c`
/// on credential `other`. A credential-wide park on `key` falls over to
/// `leg-c`; a park of one leg falls over to its sibling.
fn config(a: &str, b: &str, c: &str, state_path: &std::path::Path, other_disabled: bool) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEDGER_CLIENT"]
dashboard_key = "env:LLMUX_LEDGER_ADMIN"
leg_state_path = "{}"
ledger_recheck_secs = 1

[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEDGER_PROVIDER"

[[credentials]]
id = "other"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEDGER_PROVIDER"
disabled = {}

[[models]]
name = "shared"
[[models.deployments]]
id = "leg-a"
credential = "key"
base_url = "{a}/v1"
upstream_model = "test"
priority = 0
[[models.deployments]]
id = "leg-b"
credential = "key"
base_url = "{b}/v1"
upstream_model = "test"
priority = 1
[[models.deployments]]
id = "leg-c"
credential = "other"
base_url = "{c}/v1"
upstream_model = "test"
priority = 2
"#,
        state_path.display(),
        other_disabled
    )
}

type HttpClient =
    Client<hyper_util::client::legacy::connect::HttpConnector, Full<axum::body::Bytes>>;

async fn chat(client: &HttpClient, gateway: &TestServer) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer client-key")
        .body(Full::new(axum::body::Bytes::from(
            serde_json::to_vec(
                &json!({"model":"shared","messages":[{"role":"user","content":"hi"}]}),
            )
            .unwrap(),
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or(json!(null));
    let served_by = body["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}{}", body["error"]["code"], body["error"]["message"]));
    (status, served_by)
}

struct Fixture {
    gateway: TestServer,
    client: HttpClient,
    _dir: tempfile::TempDir,
}

async fn start(
    a: &TestServer,
    b: &TestServer,
    c: &TestServer,
    state: &str,
    other_disabled: bool,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(
        &path,
        config(&a.url(), &b.url(), &c.url(), &state_path, other_disabled),
    )
    .unwrap();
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

/// A token ledger of 1,000 on credential `key`, `used` consumed today.
fn ledger(used: u64) -> String {
    format!(
        "[[ledger]]\nid = \"key\"\ncap = 1000\nunit = \"tokens\"\nreset = \"daily_utc\"\nused = {used}\n"
    )
}

#[tokio::test]
async fn a_ledger_past_ninety_percent_parks_the_credential_legs() {
    env();
    let a = Box::leak(Box::new(ok("from-a", 5)));
    let b = Box::leak(Box::new(ok("from-b", 5)));
    let c = Box::leak(Box::new(ok("from-c", 5)));
    let a = upstream(StatusCode::OK, a).await;
    let b = upstream(StatusCode::OK, b).await;
    let c = upstream(StatusCode::OK, c).await;

    // No ledger row: leg-a, the higher-priority leg, serves.
    let f = start(&a, &b, &c, "", false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-a".into())
    );

    // 50% used: still under the line, leg-a serves.
    let f = start(&a, &b, &c, &ledger(500), false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-a".into())
    );

    // 95% used: both legs on `key` are parked; the request lands on leg-c.
    let f = start(&a, &b, &c, &ledger(950), false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
}

#[tokio::test]
async fn usage_crossing_ninety_percent_parks_the_legs_at_runtime() {
    env();
    // Each response from leg-a reports 250 tokens.
    let big = Box::leak(Box::new(ok("from-a", 250)));
    let a = upstream(StatusCode::OK, big).await;
    let b = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-b", 5)))).await;
    let c = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-c", 5)))).await;
    // 890 of 1,000 used (89%): the first request is still admitted, and its
    // 250 tokens take the ledger to 114%, parking the legs.
    let f = start(&a, &b, &c, &ledger(890), false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-a".into())
    );
    // The park is in force from now on: neither leg on `key` serves.
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
}

#[tokio::test]
async fn a_request_ledger_counts_requests_not_tokens() {
    env();
    let a = Box::leak(Box::new(ok("from-a", 500_000)));
    let b = Box::leak(Box::new(ok("from-b", 5)));
    let c = Box::leak(Box::new(ok("from-c", 5)));
    let a = upstream(StatusCode::OK, a).await;
    let b = upstream(StatusCode::OK, b).await;
    let c = upstream(StatusCode::OK, c).await;
    // 10 requests a day, 8 used: one more request (whatever its tokens)
    // is 90% and parks the legs; the 9th would have been admitted.
    let state = "[[ledger]]\nid = \"key\"\ncap = 10\nunit = \"requests\"\nreset = \"daily_utc\"\nused = 8\n";
    let f = start(&a, &b, &c, state, false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-a".into())
    );
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
}

const BALANCE_402: &str =
    r#"{"error":{"code":"insufficient_balance","message":"Not enough credits"}}"#;
const SUBSCRIPTION_402: &str = r#"{"error":{"code":"model_requires_subscription","message":"This model requires an active subscription"}}"#;

#[tokio::test]
async fn a_balance_402_parks_the_credential_until_the_recheck() {
    env();
    let a = upstream(StatusCode::PAYMENT_REQUIRED, BALANCE_402).await;
    let b = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-b", 5)))).await;
    let c = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-c", 5)))).await;
    let f = start(&a, &b, &c, "", false).await;
    // leg-a answers 402. Its sibling leg-b is on the same credential, so it
    // is parked too and the request falls over to leg-c.
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
    // Within the 1s re-check period the park holds: leg-b does not serve.
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
    // After the re-check the park has lapsed: leg-a is tried again, 402s
    // again, and the fresh park keeps leg-b from serving. Then leg-c serves.
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
}

#[tokio::test]
async fn the_recheck_releases_a_parked_leg_for_one_attempt() {
    env();
    // leg-a now answers fine (the balance was topped up): after the re-check
    // it serves again, which is the "success revives" case.
    let a = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-a", 5)))).await;
    let b = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-b", 5)))).await;
    let c = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-c", 5)))).await;
    let state = "[[leg]]\nid = \"leg-a\"\nstate = \"parked\"\nreason = \"balance_402\"\nparked_until = 2026-12-04T00:00:01Z\nobserved_at = 2026-12-04T00:00:00Z\n";
    let f = start(&a, &b, &c, state, false).await;
    // A balance_402 park whose instant has passed (it is long after) lets
    // leg-a serve again: the re-check released it.
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-a".into())
    );
}

#[tokio::test]
async fn a_subscription_only_402_is_never_revived_by_the_recheck() {
    env();
    let a = upstream(StatusCode::PAYMENT_REQUIRED, SUBSCRIPTION_402).await;
    let b = upstream(StatusCode::PAYMENT_REQUIRED, SUBSCRIPTION_402).await;
    let c = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-c", 5)))).await;
    let f = start(&a, &b, &c, "", false).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
    // Well past the re-check period the legs on `key` stay parked: leg-c
    // keeps serving and neither `key` leg is retried.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        chat(&f.client, &f.gateway).await,
        (StatusCode::OK, "from-c".into())
    );
}

#[tokio::test]
async fn the_ledger_never_enables_a_credential_a_human_switched_off() {
    env();
    let a = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-a", 5)))).await;
    let b = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-b", 5)))).await;
    let c = upstream(StatusCode::OK, Box::leak(Box::new(ok("from-c", 5)))).await;
    // `other` is disabled in config. The ledger parks `key` at 95%; with
    // every leg parked or disabled the request has no leg left and must
    // fail, rather than be served by the disabled credential.
    let f = start(&a, &b, &c, &ledger(950), true).await;
    let (status, served_by) = chat(&f.client, &f.gateway).await;
    assert_ne!(
        served_by, "from-c",
        "a config-disabled credential must never serve"
    );
    assert_ne!(status, StatusCode::OK);
}
