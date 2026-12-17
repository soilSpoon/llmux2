//! Runtime free-catalog discovery: the server polls a provider's machine
//! readable catalog, registers every explicit zero-price chat model as a
//! free leg, drops lanes the catalog drops, and keeps the last known good
//! set when the catalog cannot be fetched.

use axum::{
    body::Bytes,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn env() {
    std::env::set_var("LLMUX_FREE_CATALOG_CLIENT", "client-key");
}

type HttpClient = hyper_util::client::legacy::Client<
    hyper_util::client::legacy::connect::HttpConnector,
    Full<axum::body::Bytes>,
>;

fn client() -> HttpClient {
    Client::builder(TokioExecutor::new()).build_http()
}

async fn model_names(http: &HttpClient, url: &str) -> Vec<String> {
    let response = http
        .request(
            Request::builder()
                .uri(format!("{url}/v1/models"))
                .header(header::AUTHORIZATION, "Bearer client-key")
                .body(Full::new(axum::body::Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Until `wanted` holds for the model list or the timeout passes. Returns
/// the last observed list.
async fn until_models(
    http: &HttpClient,
    url: &str,
    wanted: impl Fn(&[String]) -> bool,
) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..100 {
        last = model_names(http, url).await;
        if wanted(&last) {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    last
}

struct CatalogServer {
    url: String,
    body: Arc<Mutex<Value>>,
    _server: TestServer,
}

async fn catalog_server(body: Value) -> CatalogServer {
    let shared = Arc::new(Mutex::new(body));
    let feed = Arc::clone(&shared);
    let server = TestServer::start(Router::new().route(
        "/models",
        get(move || async move {
            let body = feed.lock().unwrap().clone();
            Json(body).into_response()
        }),
    ))
    .await
    .unwrap();
    CatalogServer {
        url: format!("{}/models", server.url()),
        body: shared,
        _server: server,
    }
}

impl CatalogServer {
    fn set(&self, body: Value) {
        *self.body.lock().unwrap() = body;
    }
}

fn zen_catalog(entries: Vec<Value>) -> Value {
    json!({"object": "list", "data": entries})
}

fn zen_entry(id: &str, kind: &str, input_price: Option<f64>, output_price: Option<f64>) -> Value {
    let cost = match (input_price, output_price) {
        (Some(input), Some(output)) => json!({
            "text": {
                "input": {"price": input, "cache": {"read": 0, "write": 0}},
                "output": {"price": output}
            }
        }),
        _ => json!(null),
    };
    json!({
        "id": id,
        "type": kind,
        "limit": {"context": 200000},
        "cost": cost,
    })
}

fn kilo_entry(id: &str, free: Value, expiration: Value) -> Value {
    json!({
        "id": id,
        "isFree": free,
        "expiration_date": expiration,
        "context_length": 262144,
    })
}

fn config(kind: &str, catalog_url: &str) -> String {
    format!(
        r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_CLIENT"]
[[shared_quotas]]
name = "opencode-free"
rpm = 5
[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "opencode"
upstream_model = "anchor"
billing = "free"
shared_quota = "opencode-free"
[[free_catalogs]]
id = "zen"
kind = "{kind}"
catalog_url = "{catalog_url}"
shared_quota = "opencode-free"
poll_interval_secs = 1
"#
    )
}

/// A keyed `orcarouter_free` catalog: the public package is still fetched
/// anonymously, while the legs it generates carry the declared credential
/// and dial `gateway` when the operator overrides the default one.
fn orca_config(catalog_url: &str, gateway: Option<&str>) -> String {
    // The credential must be an env: reference, and each test process resolves
    // it on its own, so the helper declares the value it stands for.
    std::env::set_var("LLMUX_FREE_CATALOG_UPSTREAM_KEY", "orca-upstream-key");
    let base_url = gateway
        .map(|url| format!("base_url = \"{url}\"\n"))
        .unwrap_or_default();
    format!(
        r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_CLIENT"]
[[shared_quotas]]
name = "opencode-free"
rpm = 5
[[credentials]]
id = "orca-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FREE_CATALOG_UPSTREAM_KEY"
[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "opencode"
upstream_model = "anchor"
billing = "free"
shared_quota = "opencode-free"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
catalog_url = "{catalog_url}"
{base_url}credential = "orca-key"
shared_quota = "opencode-free"
poll_interval_secs = 1
"#
    )
}

async fn start_app(config_text: &str, dir: &std::path::Path) -> TestServer {
    let config_path = dir.join("llmux.toml");
    std::fs::write(&config_path, config_text).unwrap();
    let config = llmux_config::RuntimeConfig::load(&config_path).unwrap();
    let app = llmux_server::app_with_path(config, Some(config_path))
        .await
        .unwrap();
    TestServer::start(app).await.unwrap()
}

#[tokio::test]
async fn zero_priced_chat_models_are_discovered_and_everything_else_is_not() {
    env();
    let catalog = catalog_server(zen_catalog(vec![
        zen_entry("big-pickle", "chat", Some(0.0), Some(0.0)),
        zen_entry("priced-one", "chat", Some(0.5), Some(0.5)),
        zen_entry("costless", "chat", None, None),
        zen_entry("jev-1.13-free", "decision", Some(0.0), Some(0.0)),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "opencode-big-pickle"),
        "discovered free chat model missing: {names:?}"
    );
    for rejected in [
        "opencode-priced-one",
        "opencode-costless",
        "opencode-jev-1-13-free",
    ] {
        assert!(
            !names.iter().any(|name| name == rejected),
            "{rejected} must never be registered: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_model_the_catalog_drops_disappears_without_a_config_change() {
    env();
    let catalog = catalog_server(zen_catalog(vec![zen_entry(
        "big-pickle",
        "chat",
        Some(0.0),
        Some(0.0),
    )]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(names.iter().any(|name| name == "opencode-big-pickle"));
    catalog.set(zen_catalog(vec![]));
    let names = until_models(&http, &server.url(), |names| {
        !names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(
        !names.iter().any(|name| name == "opencode-big-pickle"),
        "dropped model still registered: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == "anchor"),
        "static config must survive discovery rebuilds: {names:?}"
    );
}

#[tokio::test]
async fn a_dead_catalog_keeps_the_last_known_good_set() {
    env();
    let catalog = catalog_server(zen_catalog(vec![zen_entry(
        "big-pickle",
        "chat",
        Some(0.0),
        Some(0.0),
    )]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(names.iter().any(|name| name == "opencode-big-pickle"));
    // The catalog now serves garbage: nothing may change.
    catalog.set(json!(null));
    let before = model_names(&http, &server.url()).await;
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let after = model_names(&http, &server.url()).await;
    assert_eq!(before, after, "a failed fetch must never change routing");
    assert!(after.iter().any(|name| name == "opencode-big-pickle"));
}

#[tokio::test]
async fn kilo_free_flags_are_discovered_and_expiry_is_honored() {
    env();
    let catalog = catalog_server(json!({"data": [
        kilo_entry("z-ai/glm-5.3:free", json!(true), json!(null)),
        kilo_entry("old-one:free", json!(true), json!("2000-01-01")),
        kilo_entry("metered", json!(false), json!(null)),
        kilo_entry("unmarked", json!(null), json!(null)),
    ]}))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("kilo", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "kilo-z-ai-glm-5.3-free")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "kilo-z-ai-glm-5.3-free"),
        "isFree lane missing: {names:?}"
    );
    for rejected in ["kilo-old-one-free", "kilo-metered", "kilo-unmarked"] {
        assert!(
            !names.iter().any(|name| name == rejected),
            "{rejected} must never be registered: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_restart_serves_the_cache_before_the_first_fetch() {
    env();
    let dir = tempfile::tempdir().unwrap();
    // A cache a previous run wrote, with the catalog endpoint now dead.
    std::fs::write(
        dir.path().join("llmux-free-catalogs.json"),
        serde_json::to_vec(&json!({
            "catalogs": {
                "zen": {
                    "fetched_at": "2026-12-16T00:00:00Z",
                    "models": [
                        {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null}
                    ]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let server = start_app(
        &config("opencode_zen", "http://127.0.0.1:9/models"),
        dir.path(),
    )
    .await;
    let http = client();
    let names = model_names(&http, &server.url()).await;
    assert!(
        names.iter().any(|name| name == "opencode-big-pickle"),
        "cached lane must serve from the first build: {names:?}"
    );
}

#[tokio::test]
async fn a_repointed_catalog_serving_the_same_models_keeps_them() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let body = zen_catalog(vec![zen_entry("big-pickle", "chat", Some(0.0), Some(0.0))]);
    let catalog_a = catalog_server(body.clone()).await;
    let app_a = start_app(&config("opencode_zen", &catalog_a.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &app_a.url(), |names| {
        names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "opencode-big-pickle"),
        "first source must discover: {names:?}"
    );
    drop(app_a);

    // The operator repoints the id at a mirror serving the identical set.
    let catalog_b = catalog_server(body).await;
    let app_b = start_app(&config("opencode_zen", &catalog_b.url), dir.path()).await;
    let names = until_models(&http, &app_b.url(), |names| {
        names.iter().any(|name| name == "opencode-big-pickle")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "opencode-big-pickle"),
        "a repoint serving the same models must follow its new source: {names:?}"
    );
}

#[tokio::test]
async fn malformed_or_nonfree_cache_prices_never_register() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let mut malformed = zen_entry("malformed-cache", "chat", Some(0.0), Some(0.0));
    malformed["cost"]["text"]["input"]["cache"]["read"] = json!("1");
    let mut nonzero = zen_entry("nonzero-cache", "chat", Some(0.0), Some(0.0));
    nonzero["cost"]["text"]["input"]["cache"]["read"] = json!(0.5);
    let mut valid = zen_entry("valid-free", "chat", Some(0.0), Some(0.0));
    valid["cost"]["text"]["input"]["cache"]["read"] = json!(0.0);
    let catalog = catalog_server(zen_catalog(vec![malformed, nonzero, valid])).await;
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "opencode-valid-free")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "opencode-valid-free"),
        "explicit zero cache price must register: {names:?}"
    );
    for rejected in ["opencode-malformed-cache", "opencode-nonzero-cache"] {
        assert!(
            !names.iter().any(|name| name == rejected),
            "{rejected} must never enter free routing: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_nonobject_cache_price_block_never_registers() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let mut scalar = zen_entry("scalar-cache", "chat", Some(0.0), Some(0.0));
    scalar["cost"]["text"]["input"]["cache"] = json!("1");
    let mut array = zen_entry("array-cache", "chat", Some(0.0), Some(0.0));
    array["cost"]["text"]["input"]["cache"] = json!([]);
    let mut nulled = zen_entry("null-cache", "chat", Some(0.0), Some(0.0));
    nulled["cost"]["text"]["input"]["cache"] = json!(null);
    let catalog = catalog_server(zen_catalog(vec![scalar, array, nulled])).await;
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "opencode-null-cache")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "opencode-null-cache"),
        "an explicit null cache is the provider stating no cache pricing: {names:?}"
    );
    for rejected in ["opencode-scalar-cache", "opencode-array-cache"] {
        assert!(
            !names.iter().any(|name| name == rejected),
            "{rejected} must fail closed: {names:?}"
        );
    }
}

/// The live `GET https://api.orcarouter.ai/api/free-package/public` answer
/// recorded on 2026-12-17, byte for byte. Its `data` is an object (not the
/// OpenCode/Kilo list shape) and its models carry `free_alias`/`is_free_tier`.
const ORCA_PUBLIC_PACKAGE: &str = include_str!("fixtures/orcarouter-free-package-public.json");

fn orca_payload() -> Value {
    serde_json::from_str(ORCA_PUBLIC_PACKAGE).unwrap()
}

fn orca_names(prefix: &str) -> [String; 2] {
    [
        format!("{prefix}-deepseek-deepseek-v4.1-flash-1214-free"),
        format!("{prefix}-z-ai-glm-5.3-flash-free"),
    ]
}

#[tokio::test]
async fn orcarouter_public_package_registers_only_flagged_free_aliases() {
    env();
    let mut payload = orca_payload();
    let models = payload["data"]["models"].as_array_mut().unwrap();
    // Entries the payload does not carry today but the parser must still
    // reject: the aggregator's own rotating alias, a non-free tier and an
    // empty alias are never free legs.
    models.push(json!({"free_alias": "orcarouter/free", "is_free_tier": true}));
    models.push(json!({
        "free_alias": "venice/metered-free-looking",
        "is_free_tier": false
    }));
    models.push(json!({"free_alias": "", "is_free_tier": true}));
    let catalog = catalog_server(payload).await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&orca_config(&catalog.url, None), dir.path()).await;
    let http = client();
    let expected = orca_names("orcarouter");
    let names = until_models(&http, &server.url(), |names| {
        expected.iter().all(|name| names.iter().any(|n| n == name))
    })
    .await;
    for name in &expected {
        assert!(
            names.iter().any(|n| n == name),
            "is_free_tier alias {name} must register: {names:?}"
        );
    }
    for rejected in [
        "orcarouter-orcarouter-free",
        "orcarouter-venice-metered-free-looking",
    ] {
        assert!(
            !names.iter().any(|name| name == rejected),
            "{rejected} must never enter free routing: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_closed_orcarouter_package_drops_the_discovered_lanes() {
    env();
    let catalog = catalog_server(orca_payload()).await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&orca_config(&catalog.url, None), dir.path()).await;
    let http = client();
    let expected = orca_names("orcarouter");
    let names = until_models(&http, &server.url(), |names| {
        expected.iter().all(|name| names.iter().any(|n| n == name))
    })
    .await;
    assert!(
        expected.iter().all(|name| names.iter().any(|n| n == name)),
        "the open package must discover: {names:?}"
    );
    // The package closes: a well-formed answer that no longer offers the
    // lanes drops them, while the static config keeps serving.
    let mut closed = orca_payload();
    closed["data"]["active"] = json!(false);
    catalog.set(closed);
    let names = until_models(&http, &server.url(), |names| {
        expected.iter().all(|name| !names.iter().any(|n| n == name))
    })
    .await;
    for name in &expected {
        assert!(
            !names.iter().any(|n| n == name),
            "a closed package must drop {name}: {names:?}"
        );
    }
    assert!(
        names.iter().any(|name| name == "anchor"),
        "static config must survive discovery rebuilds: {names:?}"
    );
}

#[tokio::test]
async fn an_unreadable_orcarouter_answer_keeps_the_last_known_good_set() {
    env();
    let catalog = catalog_server(orca_payload()).await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&orca_config(&catalog.url, None), dir.path()).await;
    let http = client();
    let expected = orca_names("orcarouter");
    let names = until_models(&http, &server.url(), |names| {
        expected.iter().all(|name| names.iter().any(|n| n == name))
    })
    .await;
    assert!(expected.iter().all(|name| names.iter().any(|n| n == name)));
    // `success: false` is a failed fetch, not an empty package: routing stays.
    // The failed body carries a *different* model set on purpose: an answer
    // that keeps the same set would leave routing unchanged even if the
    // parser stopped reading `success`, so it could not tell the two apart.
    let mut failed = orca_payload();
    failed["success"] = json!(false);
    failed["data"]["models"] =
        json!([{"free_alias": "venice/unreadable-answer", "is_free_tier": true}]);
    catalog.set(failed);
    let before = model_names(&http, &server.url()).await;
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let after = model_names(&http, &server.url()).await;
    assert_eq!(before, after, "a failed answer must never change routing");
    assert!(expected.iter().all(|name| after.iter().any(|n| n == name)));
}

/// The upstream a keyed OrcaRouter leg dials: records what actually left the
/// gateway, then answers a minimal OpenAI completion.
struct OrcaUpstream {
    authorization: Mutex<Vec<String>>,
    bodies: Mutex<Vec<Value>>,
}

async fn orca_chat(
    State(up): State<Arc<OrcaUpstream>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    up.authorization.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
    );
    let request: Value = serde_json::from_slice(&body).unwrap();
    up.bodies.lock().unwrap().push(request);
    Json(json!({
        "id": "chatcmpl-orca",
        "object": "chat.completion",
        "created": 0,
        "model": "deepseek/deepseek-v4.1-flash-1214-free",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
}

#[tokio::test]
async fn a_keyed_orcarouter_leg_sends_the_bearer_and_the_catalog_alias() {
    env();
    let catalog = catalog_server(orca_payload()).await;
    let upstream = Arc::new(OrcaUpstream {
        authorization: Mutex::new(Vec::new()),
        bodies: Mutex::new(Vec::new()),
    });
    let upstream_server = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(orca_chat))
            .with_state(Arc::clone(&upstream)),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(
        &orca_config(&catalog.url, Some(&format!("{}/v1", upstream_server.url()))),
        dir.path(),
    )
    .await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;
    assert!(
        names.iter().any(|seen| seen == &name),
        "a keyed lane must register: {names:?}"
    );
    let response = http
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/v1/chat/completions", server.url()))
                .header(header::AUTHORIZATION, "Bearer client-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({
                        "model": name,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    // A discovered lane is callable exactly because the declared credential
    // reaches the gateway as a bearer, and the catalog's own alias survives
    // the model rewrite.
    let sent = upstream.authorization.lock().unwrap().clone();
    assert_eq!(sent, vec!["Bearer orca-upstream-key".to_owned()]);
    let bodies = upstream.bodies.lock().unwrap().clone();
    assert_eq!(bodies[0]["model"], "deepseek/deepseek-v4.1-flash-1214-free");
}
