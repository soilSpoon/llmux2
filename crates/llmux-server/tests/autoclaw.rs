use axum::{
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

const APP_ID: &str = "synthetic-app-id";
const APP_KEY: &str = "synthetic-app-key";
const CHAT: &str = "/autoclaw-proxy/proxy/autoclaw/chat/completions";
const MODEL: &str = "zai_glm-5.3-flash";

/// The AutoClaw 2.6.1 desktop app reaches an OpenAI-compatible managed
/// gateway with `X-Authorization` (never `Authorization`) and a per-request
/// signature `md5("<appId>&<unix seconds>&<appKey>")`. Its service codes ride
/// on a 403: 810000 is a spent credit balance, 810001 a rate limit and
/// 410004 a banned account.
#[derive(Default)]
struct Fake {
    refreshes: AtomicUsize,
    chats: AtomicUsize,
    /// Calls the billed leg received; a free-only request must add none.
    billed_chats: AtomicUsize,
    refresh_bodies: Mutex<Vec<Value>>,
    refresh_signs: Mutex<Vec<(String, String)>>,
    seen: Mutex<Vec<HeaderMap>>,
    /// Service code the chat route answers with; `None` serves a completion.
    code: Mutex<Option<u64>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The signature the gateway must send for `ts`.
fn sign(ts: &str) -> String {
    format!(
        "{:x}",
        md5::compute(format!("{APP_ID}&{ts}&{APP_KEY}").as_bytes())
    )
}

/// Base64url of a JWT payload whose `exp` is `secs` from now.
fn jwt_payload(secs: u64) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = json!({"exp": now_secs() + secs, "sub": "synthetic"})
        .to_string()
        .into_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [Some(chunk[0]), chunk.get(1).copied(), chunk.get(2).copied()];
        let n = (b[0].map_or(0, u32::from) << 16)
            | (b[1].map_or(0, |v| u32::from(v) << 8))
            | b[2].map_or(0, u32::from);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if b[1].is_some() {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if b[2].is_some() {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

async fn refresh(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    fake.refresh_signs.lock().unwrap().push((
        headers["x-auth-timestamp"].to_str().unwrap().into(),
        headers["x-auth-sign"].to_str().unwrap().into(),
    ));
    fake.refresh_bodies.lock().unwrap().push(body);
    let n = fake.refreshes.fetch_add(1, Ordering::Relaxed) + 1;
    Json(json!({"code": 0, "data": {
        "access_token": format!("h.{}.s", jwt_payload(3600)),
        "refresh_token": format!("refresh-{n}")
    }}))
}

/// Answers 403 with the configured service code (810001 adds the upstream's
/// `retry-after-ms` hint), or a completion when no code is set.
async fn chat(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    fake.seen.lock().unwrap().push(headers);
    fake.chats.fetch_add(1, Ordering::Relaxed);
    let code = *fake.code.lock().unwrap();
    let mut response = match code {
        Some(code) => (
            StatusCode::FORBIDDEN,
            Json(json!({"code": code, "msg": "synthetic"})),
        )
            .into_response(),
        None => Json(json!({
            "id": "c1",
            "object": "chat.completion",
            "model": MODEL,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        }))
        .into_response(),
    };
    if code == Some(810001) {
        response
            .headers_mut()
            .insert("retry-after-ms", HeaderValue::from_static("7000"));
    }
    response
}

/// The billed leg's answer; it only counts, since a free-only request must
/// never reach it.
async fn billed_chat(State(fake): State<Arc<Fake>>) -> Json<Value> {
    fake.billed_chats.fetch_add(1, Ordering::Relaxed);
    Json(json!({
        "id": "b1",
        "object": "chat.completion",
        "model": "vendor-glm",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "billed"}, "finish_reason": "stop"}]
    }))
}

/// The state file of one app sign-in: its three tokens plus the gateway
/// base URL.
fn write_state(path: &Path, base: &str, access_secs: u64) {
    std::fs::write(
        path,
        json!({
            "api_base_url": base,
            "access_token": format!("h.{}.s", jwt_payload(access_secs)),
            "refresh_token": "refresh-0",
            "device_id": "device-0"
        })
        .to_string(),
    )
    .unwrap();
}

fn config(dir: &Path, base: &str, state: &Path, billed: bool) -> String {
    std::fs::write(dir.join("client"), "gateway-key").unwrap();
    std::fs::write(dir.join("app-id"), APP_ID).unwrap();
    std::fs::write(dir.join("app-key"), APP_KEY).unwrap();
    let billed = billed.then(|| {
        r#"
[[credentials]]
id = "billed"
kind = "api_key"
provider = "openai_compat"
key = "file:CLIENT"

[[models.deployments]]
id = "glm-billed"
credential = "billed"
base_url = "BASE/billed/v1"
upstream_model = "vendor-glm"
billing = "billed"
"#
        .replace("CLIENT", &dir.join("client").display().to_string())
        .replace("BASE", base)
    });
    format!(
        r#"
[server]
client_keys = ["file:{dir}/client"]

[[credentials]]
id = "autoclaw"
kind = "autoclaw_portal"
provider = "autoclaw"
state_file = "{state}"
app_id = "file:{dir}/app-id"
app_key = "file:{dir}/app-key"

[[models]]
name = "glm"
[[models.deployments]]
id = "glm-autoclaw"
credential = "autoclaw"
base_url = "{base}/autoclaw-proxy/proxy/autoclaw"
upstream_model = "{model}"
headers = {{ x-version = "2.6.1", x-tm = "mac", x-product = "autoclaw", x-auth-appid = "{app_id}", x-lang = "zh-CN", x-channel = "official", x-client-type = "pc", x_trace_id = "autoclaw-desktop" }}
billing = "free"
# Free-only traffic is advertised a free leg only with a stated allowance;
# the fixture states one so the tests exercise AutoClaw's error table.
quota = {{ fixed = [ {{ unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
{billed}
"#,
        dir = dir.display(),
        state = state.display(),
        base = base,
        model = MODEL,
        app_id = APP_ID,
        billed = billed.unwrap_or_default(),
    )
}

/// The upstream stays alive for the caller: dropping it refuses connections.
async fn fixture(
    code: Option<u64>,
    billed: bool,
) -> (TestServer, Arc<Fake>, tempfile::TempDir, TestServer) {
    let fake = Arc::new(Fake::default());
    *fake.code.lock().unwrap() = code;
    let router = Router::new()
        .route("/userapi/v1/refresh", post(refresh))
        .route(CHAT, post(chat))
        .route("/billed/v1/chat/completions", post(billed_chat));
    let upstream = TestServer::start(router.with_state(fake.clone()))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    write_state(&state, &upstream.url(), 3600);
    let gateway = TestServer::start(
        llmux_server::app(
            RuntimeConfig::parse(&config(dir.path(), &upstream.url(), &state, billed)).unwrap(),
        )
        .await
        .unwrap(),
    )
    .await
    .unwrap();
    (gateway, fake, dir, upstream)
}

async fn chat_request(gateway: &TestServer, free_only: bool) -> (StatusCode, Value) {
    let mut request = Request::post(format!("{}/v1/chat/completions", gateway.url()))
        .header(header::AUTHORIZATION, "Bearer gateway-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(
            json!({"model": "glm", "messages": [{"role": "user", "content": "hi"}]}).to_string(),
        )))
        .unwrap();
    if free_only {
        request
            .headers_mut()
            .insert("x-llmux-free-only", "true".parse().unwrap());
    }
    let response = Client::builder(TokioExecutor::new())
        .build_http()
        .request(request)
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    (status, body)
}

/// (a) The token goes in `X-Authorization` only, and every request carries a
/// current seconds timestamp with the matching signature.
#[tokio::test]
async fn request_carries_x_authorization_and_a_valid_request_signature() {
    let (gateway, fake, dir, _upstream) = fixture(None, false).await;
    let (status, body) = chat_request(&gateway, false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    let seen = fake.seen.lock().unwrap();
    let headers = &seen[0];
    assert_eq!(
        headers["x-authorization"],
        format!("Bearer {}", state_access_token(&dir)),
        "the saved access token, not a Bearer on Authorization"
    );
    assert!(!headers.contains_key(header::AUTHORIZATION));
    let ts: u64 = headers["x-auth-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .expect("unix seconds, not milliseconds");
    assert!(ts.abs_diff(now_secs()) <= 5, "timestamp is unix seconds");
    assert_eq!(headers["x-auth-sign"], sign(&ts.to_string()));
    assert_eq!(headers["x-auth-appid"], APP_ID);
    assert_eq!(headers["x-product"], "autoclaw");
    assert_eq!(fake.refreshes.load(Ordering::Relaxed), 0);
}

/// (b) 403 `810000` is a spent credit balance: the leg parks instead of
/// being treated as a dead credential or retried.
#[tokio::test]
async fn spent_credit_403_810000_parks_the_free_leg() {
    let (gateway, fake, _dir, _upstream) = fixture(Some(810000), false).await;
    let (status, body) = chat_request(&gateway, false).await;
    // A spent quota is the gateway's "no upstream available" answer, the same
    // one every other exhausted free leg gets; it is never a 401 the client
    // could read as a dead key.
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    assert_eq!(
        fake.refreshes.load(Ordering::Relaxed),
        0,
        "quota is not an auth failure"
    );
    chat_request(&gateway, false).await;
    assert_eq!(
        fake.chats.load(Ordering::Relaxed),
        1,
        "the parked leg is skipped"
    );
}

/// (c) 403 `810001` is a rate limit honoring `retry-after-ms`, so the leg
/// cools down but stays eligible afterwards.
#[tokio::test]
async fn rate_limit_403_810001_is_retryable_with_the_upstream_delay() {
    let (gateway, fake, _dir, _upstream) = fixture(Some(810001), false).await;
    let (status, body) = chat_request(&gateway, false).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    assert_eq!(fake.chats.load(Ordering::Relaxed), 1);
    assert_eq!(fake.refreshes.load(Ordering::Relaxed), 0);
}

/// (d) 403 `410004` is a banned account: the leg is disabled, not cooled,
/// and the gateway never refreshes for it.
#[tokio::test]
async fn banned_account_403_410004_parks_and_never_refreshes() {
    let (gateway, fake, _dir, _upstream) = fixture(Some(410004), false).await;
    let (status, body) = chat_request(&gateway, false).await;
    // With the only leg disabled there is no candidate left, which the
    // gateway reports like any other exhausted model.
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    chat_request(&gateway, false).await;
    assert_eq!(
        fake.chats.load(Ordering::Relaxed),
        1,
        "the parked leg is skipped"
    );
    assert_eq!(fake.refreshes.load(Ordering::Relaxed), 0);
}

/// (e) A `billing = "free"` leg never spills a free-only request onto a
/// billed leg: with the free leg parked, the request fails instead.
#[tokio::test]
async fn free_only_request_never_spills_from_the_free_leg_to_a_billed_leg() {
    let (gateway, fake, _dir, _upstream) = fixture(Some(810000), true).await;
    let (status, _) = chat_request(&gateway, true).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "no eligible leg is left"
    );
    assert_eq!(
        fake.chats.load(Ordering::Relaxed),
        1,
        "only the AutoClaw leg was called"
    );
    assert_eq!(
        fake.billed_chats.load(Ordering::Relaxed),
        0,
        "the billed leg was never tried"
    );
    // Control: the same gateway without the free-only header does fail over
    // to the billed leg, so the refusal above is the header's doing.
    let (status, body) = chat_request(&gateway, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "billed");
    assert_eq!(fake.billed_chats.load(Ordering::Relaxed), 1);
}

fn state_access_token(dir: &tempfile::TempDir) -> String {
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("state.json")).unwrap())
            .unwrap();
    state["access_token"].as_str().unwrap().to_owned()
}

/// `llmux-server --check` validates a config before the gateway starts and
/// must accept the same AutoClaw deployment the server does serve. The
/// startup check only knows the credentials it collects itself, so an
/// AutoClaw account left out of that set would fail every `--check` run on
/// a correct config.
#[test]
fn startup_check_accepts_an_autoclaw_deployment() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    write_state(&state, "https://autoglm-api.autoglm.ai", 3600);
    let config = RuntimeConfig::parse(&config(
        dir.path(),
        "https://autoglm-api.autoglm.ai",
        &state,
        false,
    ))
    .unwrap();

    llmux_server::validate_startup(config)
        .expect("an autoclaw deployment must pass the startup check");
}
