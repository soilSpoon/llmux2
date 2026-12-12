//! The three models CheaperInference bought most (2026-12-03..04), with
//! the production route shape from `llmux-b.toml` as Revenue Analyst read
//! it (`Shared/wo-ci-inspection-top3-20261208.md`, section 1b). Each test
//! answers one question for the free-only buyer key: when the first free
//! leg refuses, does the same request reach the next free leg of the model,
//! and is the billed leg never called?
//!
//! Production shape, in brief:
//!
//! | model | free legs | billed legs | upgrade supply |
//! |---|---|---|---|
//! | deepseek-v4-flash-0731 | apinex (priority 2, rpm 15 shared), dahl (priority 2) | omniroute fallback (priority 1) | none |
//! | deepseek-v4-flash | none | omniroute fallback, opendesign (priority 1) | `deepseek-v4-flash-0731` -> dahl only |
//! | hy4-flash | opendesign (priority 0, expires 2026-12-11) | none | none |

use axum::{
    body::Bytes, extract::State, http::StatusCode, response::IntoResponse, routing::post, Json,
    Router,
};
use http::{header, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    fs,
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// One fake provider: it records every call's upstream model and answers
/// the status its `answer` field holds (200 by default).
#[derive(Default)]
struct Provider {
    answer: AtomicU16,
    calls: Mutex<Vec<String>>,
}

impl Provider {
    fn answering(status: u16) -> Arc<Self> {
        Arc::new(Self {
            answer: AtomicU16::new(status),
            ..Default::default()
        })
    }
    async fn handle(State(self_): State<Arc<Self>>, Json(body): Json<Value>) -> impl IntoResponse {
        self_
            .calls
            .lock()
            .unwrap()
            .push(body["model"].as_str().unwrap_or("").to_owned());
        let status = StatusCode::from_u16(self_.answer.load(Ordering::Relaxed)).unwrap();
        if status == StatusCode::OK {
            return (
                status,
                Json(json!({"id":"ok","object":"chat.completion","model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})),
            )
            .into_response();
        }
        let body = match status.as_u16() {
            // Alibaba Model Studio answers a prepaid account in arrears
            // with this shape (classified `QuotaExhausted`, see
            // `classify_error`).
            400 => json!({"error":{"code":"Arrearage","message":"Arrearage"}}),
            429 => json!({"error":{"code":"insufficient_quota","message":"quota"}}),
            402 => json!({"error":{"code":"insufficient_quota","message":"quota"}}),
            503 => json!({"error":{"message":"overloaded"}}),
            // NVIDIA NIM answers a request shape it does not serve with
            // an empty 422; a 404 that is not a model lookup looks the
            // same.
            422 | 404 => json!({"error":{"message":"shape not served"}}),
            _ => json!({"error":{"message":"refused"}}),
        };
        (status, Json(body)).into_response()
    }
    fn router(self_: &Arc<Self>) -> Router {
        Router::new()
            .route("/v1/chat/completions", post(Self::handle))
            .with_state(self_.clone())
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

struct Legs {
    apinex: Arc<Provider>,
    dahl: Arc<Provider>,
    omniroute: Arc<Provider>,
    opendesign: Arc<Provider>,
    /// The fake providers' servers, kept alive as long as the legs are.
    servers: Vec<TestServer>,
}

async fn legs() -> Legs {
    let apinex = Provider::answering(200);
    let dahl = Provider::answering(200);
    let omniroute = Provider::answering(200);
    let opendesign = Provider::answering(200);
    let servers = vec![
        TestServer::start(Provider::router(&apinex)).await.unwrap(),
        TestServer::start(Provider::router(&dahl)).await.unwrap(),
        TestServer::start(Provider::router(&omniroute))
            .await
            .unwrap(),
        TestServer::start(Provider::router(&opendesign))
            .await
            .unwrap(),
    ];
    Legs {
        apinex,
        dahl,
        omniroute,
        opendesign,
        servers,
    }
}

/// The production config's route shape for the three models, with the
/// fake providers behind the same ids, priorities, billing, fallback flag,
/// quota and upgrade rule the production file has.
fn config(dir: &std::path::Path, legs: &Legs, hy4_expires: &str) -> String {
    let apinex = &legs.servers[0];
    let dahl = &legs.servers[1];
    let omniroute = &legs.servers[2];
    let opendesign = &legs.servers[3];
    fs::write(dir.join("client"), "synthetic-client").unwrap();
    format!(
        r#"
[server]
client_keys = ["file:{}"]
request_timeout_ms = 4000

[[server.key_policies]]
key = "file:{}"
free_only = true

# deepseek-v4-flash-0731: two free legs at the same priority, one billed fallback.
[[models]]
name = "deepseek-v4-flash-0731"
aliases = ["cfp/deepseek-v4-flash-0731"]

[[models.deployments]]
id = "apinex-free-deepseek-v4-flash-0731"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "free/deepseek-v4-flash-0731"
priority = 2
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}

[[models.deployments]]
id = "deepseek-v4-flash-0731-0"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "deepseek-ai/DeepSeek-V4-Flash-0731"
priority = 2
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}

[[models.deployments]]
id = "omniroute-fallback-deepseek-v4-flash-0731"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "deepseek-v4-flash-0731"
priority = 1
fallback = true
billing = "billed"

# deepseek-v4-flash: no free leg of its own; the upgrade rule reaches dahl only.
[[models]]
name = "deepseek-v4-flash"

[[models.deployments]]
id = "omniroute-fallback-deepseek-v4-flash"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "deepseek-v4-flash"
priority = 1
fallback = true
billing = "billed"

[[models.deployments]]
id = "opendesign-deepseek-v4-flash"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "deepseek-v4-flash"
priority = 1
billing = "billed"

[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = ["deepseek-v4-flash-0731-0"]

# hy4-flash: one free leg with an expiry.
[[models]]
name = "hy4-flash"

[[models.deployments]]
id = "opendesign-hy4-flash"
auth = "none"
provider = "openai_compat"
base_url = "{}/v1"
upstream_model = "hy4-flash"
priority = 0
billing = "free"
expires_at = {hy4_expires}
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#,
        dir.join("client").display(),
        dir.join("client").display(),
        apinex.url(),
        dahl.url(),
        omniroute.url(),
        omniroute.url(),
        opendesign.url(),
        opendesign.url(),
    )
}

fn expiry_after(duration: time::Duration) -> String {
    (time::OffsetDateTime::now_utc() + duration)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn future_expiry() -> String {
    expiry_after(time::Duration::hours(1))
}

fn past_expiry() -> String {
    expiry_after(time::Duration::hours(-1))
}

async fn gateway(dir: &std::path::Path, legs: &Legs, hy4_expires: impl Into<String>) -> TestServer {
    let hy4_expires = hy4_expires.into();
    let config = config(dir, legs, &hy4_expires);
    TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&config).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn chat(gateway: &TestServer, model: &str) -> (StatusCode, Value) {
    let payload = json!({"model": model, "messages": [{"role":"user","content":"hi"}]});
    let request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer synthetic-client")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(payload.to_string())))
        .unwrap();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        Client::builder(TokioExecutor::new())
            .build_http()
            .request(request),
    )
    .await
    .unwrap()
    .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, value)
}

/// Calls that reached a billed leg: the omniroute fallbacks, and the
/// opendesign leg that serves `deepseek-v4-flash` (billed). The same
/// opendesign host also serves `hy4-flash` free, so its calls are counted
/// by upstream model, not by host.
fn billed_calls(legs: &Legs) -> usize {
    legs.omniroute.calls().len()
        + legs
            .opendesign
            .calls()
            .iter()
            .filter(|model| model.as_str() == "deepseek-v4-flash")
            .count()
}

/// 0731: the two free legs share one priority group, so the request's
/// cache seed decides which goes first and the other is next. Both orders
/// are exercised: the refused leg is whichever answers first.
#[tokio::test]
async fn top3_0731_a_refused_free_leg_moves_to_the_other_free_leg_not_the_billed_fallback() {
    let dir = tempfile::tempdir().unwrap();
    // Case A: apinex answers 402 (quota spent), dahl answers 200.
    {
        let legs = legs().await;
        legs.apinex.answer.store(402, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, body) = chat(&gateway, "deepseek-v4-flash-0731").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(legs.dahl.calls(), ["deepseek-ai/DeepSeek-V4-Flash-0731"]);
        assert_eq!(
            billed_calls(&legs),
            0,
            "the billed fallback is never called"
        );
    }
    // Case A2: apinex answers 422 (a provider-side refusal; on main this
    // ended the request). The request moves on and dahl answers 200.
    {
        let legs = legs().await;
        legs.apinex.answer.store(422, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, body) = chat(&gateway, "deepseek-v4-flash-0731").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(legs.apinex.calls(), ["free/deepseek-v4-flash-0731"]);
        assert_eq!(legs.dahl.calls(), ["deepseek-ai/DeepSeek-V4-Flash-0731"]);
        assert_eq!(
            billed_calls(&legs),
            0,
            "the billed fallback is never called"
        );
    }
    // Case B: dahl answers 429 (rate limited), apinex answers 200. The
    // cache seed is the same, so whichever went first in case A goes first
    // here; both legs are read by their call lists.
    {
        let legs = legs().await;
        legs.dahl.answer.store(429, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, body) = chat(&gateway, "deepseek-v4-flash-0731").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            legs.apinex.calls(),
            ["free/deepseek-v4-flash-0731"],
            "the other free leg answered"
        );
        assert_eq!(
            billed_calls(&legs),
            0,
            "the billed fallback is never called"
        );
    }
    // Case C: both free legs refuse. The free-only buyer gets the last
    // refusal, and the billed fallback stays uncalled.
    {
        let legs = legs().await;
        legs.apinex.answer.store(402, Ordering::Relaxed);
        legs.dahl.answer.store(429, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, _body) = chat(&gateway, "deepseek-v4-flash-0731").await;
        assert!(
            status.is_client_error(),
            "both free legs refused: the buyer sees the refusal, {status}"
        );
        assert_eq!(
            billed_calls(&legs),
            0,
            "the billed fallback is never called"
        );
    }
}

/// deepseek-v4-flash has no free leg of its own. Its only free supply is
/// the upgrade rule's one deployment (dahl), so a refusal there ends the
/// free-only request: there is no second free leg to move to. The billed
/// legs are still never called.
#[tokio::test]
async fn top3_deepseek_v4_flash_has_one_free_leg_so_a_refusal_ends_the_request_without_billed_calls(
) {
    let dir = tempfile::tempdir().unwrap();
    // dahl refuses with 429.
    {
        let legs = legs().await;
        legs.dahl.answer.store(429, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, _body) = chat(&gateway, "deepseek-v4-flash").await;
        assert!(
            status.is_client_error(),
            "one free leg only: its refusal ends the request, {status}"
        );
        assert_eq!(legs.dahl.calls(), ["deepseek-ai/DeepSeek-V4-Flash-0731"]);
        assert_eq!(
            legs.apinex.calls().len(),
            0,
            "the upgrade rule names dahl only"
        );
        assert_eq!(billed_calls(&legs), 0, "the billed legs are never called");
    }
    // dahl answers 200: the request is served by the upgrade supply.
    {
        let legs = legs().await;
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, body) = chat(&gateway, "deepseek-v4-flash").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(legs.dahl.calls(), ["deepseek-ai/DeepSeek-V4-Flash-0731"]);
        assert_eq!(billed_calls(&legs), 0, "the billed legs are never called");
    }
}

/// hy4-flash has one free leg, opendesign, with an expiry. Before the
/// expiry a refusal ends the request (no second free leg); after it the
/// leg is not a candidate at all, so the request ends without any leg
/// tried. The billed legs are never called either way.
#[tokio::test]
async fn top3_hy4_flash_has_one_free_leg_and_loses_it_at_the_expiry() {
    let dir = tempfile::tempdir().unwrap();
    // Before the expiry: opendesign refuses with 503.
    {
        let legs = legs().await;
        legs.opendesign.answer.store(503, Ordering::Relaxed);
        let gateway = gateway(dir.path(), &legs, future_expiry()).await;
        let (status, _body) = chat(&gateway, "hy4-flash").await;
        assert!(
            status.is_server_error() || status.is_client_error(),
            "{status}"
        );
        assert_eq!(legs.opendesign.calls(), ["hy4-flash"]);
        assert_eq!(
            billed_calls(&legs),
            0,
            "no billed leg is configured for hy4-flash"
        );
    }
    // After the expiry: no eligible free leg, so no leg is tried.
    {
        let legs = legs().await;
        let gateway = gateway(dir.path(), &legs, past_expiry()).await;
        let (status, _body) = chat(&gateway, "hy4-flash").await;
        assert!(status.is_client_error(), "{status}");
        assert_eq!(
            legs.opendesign.calls().len(),
            0,
            "the expired leg is not tried"
        );
    }
}
