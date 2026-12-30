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
name = "catalog-free"
rpm = 5
[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "anchor"
billing = "free"
shared_quota = "catalog-free"
[[free_catalogs]]
id = "zen"
kind = "{kind}"
catalog_url = "{catalog_url}"
shared_quota = "catalog-free"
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
name = "catalog-free"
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
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "anchor"
billing = "free"
shared_quota = "catalog-free"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
catalog_url = "{catalog_url}"
{base_url}credential = "orca-key"
shared_quota = "catalog-free"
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
async fn restricted_opencode_catalog_models_are_not_discovered() {
    env();
    let catalog = catalog_server(zen_catalog(vec![
        zen_entry("synthetic-chat", "chat", Some(0.0), Some(0.0)),
        zen_entry("synthetic-priced", "chat", Some(0.5), Some(0.5)),
        zen_entry("synthetic-costless", "chat", None, None),
        zen_entry("synthetic-decision", "decision", Some(0.0), Some(0.0)),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("opencode_zen", &catalog.url), dir.path()).await;
    let http = client();
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let names = model_names(&http, &server.url()).await;
    for rejected in [
        "opencode-synthetic-chat",
        "opencode-synthetic-priced",
        "opencode-synthetic-costless",
        "opencode-synthetic-decision",
    ] {
        assert!(!names.iter().any(|name| name == rejected), "{names:?}");
    }
    assert!(names.iter().any(|name| name == "anchor"));
}

#[tokio::test]
async fn a_model_the_catalog_drops_disappears_without_a_config_change() {
    env();
    let catalog = catalog_server(json!({"data": [
        kilo_entry("synthetic-chat", json!(true), Value::Null)
    ]}))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("kilo", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "kilo-synthetic-chat")
    })
    .await;
    assert!(names.iter().any(|name| name == "kilo-synthetic-chat"));
    catalog.set(json!({"data": []}));
    let names = until_models(&http, &server.url(), |names| {
        !names.iter().any(|name| name == "kilo-synthetic-chat")
    })
    .await;
    assert!(
        !names.iter().any(|name| name == "kilo-synthetic-chat"),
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
    let catalog = catalog_server(json!({"data": [
        kilo_entry("synthetic-chat", json!(true), Value::Null)
    ]}))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("kilo", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "kilo-synthetic-chat")
    })
    .await;
    assert!(names.iter().any(|name| name == "kilo-synthetic-chat"));
    // The catalog now serves garbage: nothing may change.
    catalog.set(json!(null));
    let before = model_names(&http, &server.url()).await;
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let after = model_names(&http, &server.url()).await;
    assert_eq!(before, after, "a failed fetch must never change routing");
    assert!(after.iter().any(|name| name == "kilo-synthetic-chat"));
}

#[tokio::test]
async fn kilo_free_flags_are_discovered_and_expiry_is_honored() {
    env();
    let catalog = catalog_server(json!({"data": [
        kilo_entry("eligible-synthetic", json!(true), Value::Null),
        kilo_entry("expired-synthetic", json!(true), json!("2000-01-01")),
        kilo_entry("metered-synthetic", json!(false), Value::Null),
        kilo_entry("unmarked-synthetic", Value::Null, Value::Null),
    ]}))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&config("kilo", &catalog.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|name| name == "kilo-eligible-synthetic")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "kilo-eligible-synthetic"),
        "isFree lane missing: {names:?}"
    );
    for rejected in [
        "kilo-expired-synthetic",
        "kilo-metered-synthetic",
        "kilo-unmarked-synthetic",
    ] {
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
                    "fetched_at": "2000-01-01T00:00:00Z",
                    "models": [
                        {"upstream_id": "synthetic-cache", "max_context": 200000, "expires_at": null}
                    ]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let server = start_app(&config("kilo", "http://127.0.0.1:9/models"), dir.path()).await;
    let http = client();
    let names = model_names(&http, &server.url()).await;
    assert!(
        names.iter().any(|name| name == "kilo-synthetic-cache"),
        "cached lane must serve from the first build: {names:?}"
    );
}

#[tokio::test]
async fn a_repointed_catalog_serving_the_same_models_keeps_them() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"data": [kilo_entry("synthetic-chat", json!(true), Value::Null)]});
    let catalog_a = catalog_server(body.clone()).await;
    let app_a = start_app(&config("kilo", &catalog_a.url), dir.path()).await;
    let http = client();
    let names = until_models(&http, &app_a.url(), |names| {
        names.iter().any(|name| name == "kilo-synthetic-chat")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "kilo-synthetic-chat"),
        "first source must discover: {names:?}"
    );
    drop(app_a);

    // The operator repoints the id at a mirror serving the identical set.
    let catalog_b = catalog_server(body).await;
    let app_b = start_app(&config("kilo", &catalog_b.url), dir.path()).await;
    let names = until_models(&http, &app_b.url(), |names| {
        names.iter().any(|name| name == "kilo-synthetic-chat")
    })
    .await;
    assert!(
        names.iter().any(|name| name == "kilo-synthetic-chat"),
        "a repoint serving the same models must follow its new source: {names:?}"
    );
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
async fn a_discovered_orcarouter_leg_caches_the_catalogs_end_and_caps() {
    env();
    // A package that states all three: an end, a minute cap and a daily cap.
    let mut payload = orca_payload();
    payload["data"]["claim_end"] = json!(1_900_000_000i64);
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let models = payload["data"]["models"].as_array_mut().unwrap();
    let entry = models
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["minute_limit"] = json!(10);
    entry["daily_limit"] = json!(500);
    let catalog = catalog_server(payload).await;
    let dir = tempfile::tempdir().unwrap();
    let server = start_app(&orca_config(&catalog.url, None), dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;
    assert!(
        names.iter().any(|seen| seen == &name),
        "the stated-end lane must register while its end is ahead: {names:?}"
    );
    // The cache is the handoff the loader reads on the next rebuild and on
    // restart: an end or cap dropped here would register an uncapped lane.
    let cached: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("llmux-free-catalogs.json")).unwrap(),
    )
    .unwrap();
    let cached_entry = cached["catalogs"]["orca"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["upstream_id"] == json!(alias))
        .unwrap_or_else(|| panic!("the discovered lane is cached: {cached}"));
    assert_eq!(
        cached_entry["expires_at"],
        json!("2030-03-17T17:46:40Z"),
        "the catalog's claim_end must be cached as the lane's end"
    );
    assert_eq!(
        cached_entry["minute_limit"],
        json!(10),
        "the catalog's minute cap must survive the fetch"
    );
    assert_eq!(
        cached_entry["daily_limit"],
        json!(500),
        "the catalog's daily cap must survive the fetch"
    );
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

/// One non-streaming completion through the gateway for a registered model.
async fn chat_status(http: &HttpClient, server: &TestServer, model: &str) -> StatusCode {
    let response = http
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/v1/chat/completions", server.url()))
                .header(header::AUTHORIZATION, "Bearer client-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(
                    json!({
                        "model": model,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    response.status()
}

#[tokio::test]
async fn a_discovered_leg_keeps_its_spent_daily_budget_across_a_catalog_rebuild() {
    env();
    // One alias states a two-request daily allowance; the others state none.
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let mut payload = orca_payload();
    let models = payload["data"]["models"].as_array_mut().unwrap();
    let entry = models
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["daily_limit"] = json!(2);
    entry["minute_limit"] = json!(0);
    let catalog = catalog_server(payload.clone()).await;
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
        "the capped lane must register: {names:?}"
    );

    // The stated daily cap binds before any reload: two calls spend it, the
    // third is refused.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );

    // The catalog re-polls with one lane added. The set changed, so the
    // server rebuilds routing from the cache: the same cap on the same lane,
    // a brand new executor.
    payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"free_alias": "venice/newly-listed", "is_free_tier": true}));
    catalog.set(payload);
    let added = "orcarouter-venice-newly-listed";
    let names = until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == added)
    })
    .await;
    assert!(
        names.iter().any(|seen| seen == added),
        "the added lane must rebuild routing: {names:?}"
    );

    // The rebuild must not hand the lane a fresh allowance while the provider
    // still counts the same UTC day: the spent window carries.
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a catalog rebuild must not refill a spent daily window"
    );
    // ...and the executor really is the rebuilt one, not a stale generation
    // that never swapped: the lane the rebuild added serves.
    assert_eq!(
        chat_status(&http, &server, added).await,
        StatusCode::OK,
        "the lane the rebuild added must serve"
    );
}

/// A minute cap stated on the same alias adds a sliding rate limit ahead of the
/// daily fixed window, so the daily window moves one place along inside the
/// rebuilt routing. The provider still counts the same UTC day: the spent daily
/// budget must stay spent, or every cap edit would hand out a fresh allowance.
#[tokio::test]
async fn a_minute_cap_added_to_the_same_alias_keeps_its_spent_daily_window() {
    env();
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let mut payload = orca_payload();
    let entry = payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["daily_limit"] = json!(2);
    entry["minute_limit"] = json!(0);
    let catalog = catalog_server(payload.clone()).await;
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
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    // The stated daily allowance binds before any rebuild: two calls spend it,
    // the third is refused.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );

    // The same alias now states a minute cap: a sliding window is built before
    // the fixed ones. A new lane proves the changed cache rebuilt routing.
    let entry = payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["minute_limit"] = json!(10);
    payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"free_alias": "venice/newly-listed", "is_free_tier": true}));
    catalog.set(payload);
    let added = "orcarouter-venice-newly-listed";
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == added)
    })
    .await;

    // Control: the rebuild really published, because the lane it added serves.
    assert_eq!(
        chat_status(&http, &server, added).await,
        StatusCode::OK,
        "the lane the rebuild added must serve"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a minute cap on the same lane must not refill its spent daily window"
    );
}

/// A catalog that keeps the same caps across a reload of the same credential is
/// the same account on the same day: its spent daily window still carries.
#[tokio::test]
async fn a_same_credential_reload_keeps_the_spent_daily_window() {
    env();
    std::env::set_var("LLMUX_FIX3_KEY_A", "key-a");
    std::env::set_var("LLMUX_FIX3_ADMIN", "fix3-admin");
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let mut payload = orca_payload();
    let entry = payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["daily_limit"] = json!(2);
    entry["minute_limit"] = json!(0);
    let catalog = catalog_server(payload).await;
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
    let config = || {
        format!(
            r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_CLIENT"]
dashboard_key = "env:LLMUX_FIX3_ADMIN"
[[credentials]]
id = "orca-key-a"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FIX3_KEY_A"
[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "opencode"
upstream_model = "anchor"
billing = "free"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
catalog_url = "{catalog}"
base_url = "{upstream}/v1"
credential = "orca-key-a"
poll_interval_secs = 30
"#,
            catalog = catalog.url,
            upstream = upstream_server.url(),
        )
    };
    let server = start_app(&config(), dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );

    // The same config is reloaded: the same catalog, credential and caps.
    let response = http
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/admin/reload", server.url()))
                .header(header::AUTHORIZATION, "Bearer fix3-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("{}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "the reload must apply");

    // Control: the reload produced a serving executor, so the refusal below
    // is the carried spend and not a broken generation.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the same account's reload must not refill a spent daily window"
    );
}

/// Both accounts advertise the same daily cap on the same alias, and the
/// discovered leg's id is built from the catalog prefix and alias, so it never
/// changes with the account. Spend account A's allowance, then point the catalog
/// at account B and reload: B has spent nothing and must be admitted.
#[tokio::test]
async fn a_credential_change_does_not_carry_the_old_accounts_usage() {
    env();
    std::env::set_var("LLMUX_FIX3_KEY_A", "key-a");
    std::env::set_var("LLMUX_FIX3_KEY_B", "key-b");
    std::env::set_var("LLMUX_FIX3_ADMIN", "fix3-admin");
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let mut payload = orca_payload();
    let entry = payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["daily_limit"] = json!(2);
    entry["minute_limit"] = json!(0);
    let catalog = catalog_server(payload).await;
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
    let config = |credential: &str| {
        format!(
            r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_CLIENT"]
dashboard_key = "env:LLMUX_FIX3_ADMIN"
[[credentials]]
id = "orca-key-a"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FIX3_KEY_A"
[[credentials]]
id = "orca-key-b"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FIX3_KEY_B"
[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "opencode"
upstream_model = "anchor"
billing = "free"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
catalog_url = "{catalog}"
base_url = "{upstream}/v1"
credential = "{credential}"
poll_interval_secs = 30
"#,
            catalog = catalog.url,
            upstream = upstream_server.url(),
            credential = credential,
        )
    };
    let server = start_app(&config("orca-key-a"), dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "account A's stated daily allowance of two must be spent"
    );

    // The operator switches the catalog to account B's credential.
    std::fs::write(dir.path().join("llmux.toml"), config("orca-key-b")).unwrap();
    let response = http
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/admin/reload", server.url()))
                .header(header::AUTHORIZATION, "Bearer fix3-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("{}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "the reload must apply");

    // Control: the reload really moved the lane to account B. The uncapped alias
    // of the same catalog has spent nothing, so it serves, and the bearer it
    // sends is the one the new config names.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped alias must serve after the reload"
    );
    let sent = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        sent.last().map(String::as_str),
        Some("Bearer key-b"),
        "a reload that names account B must send account B: {sent:?}"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::OK,
        "the replacement account has spent nothing and must be admitted"
    );
}

/// The config the two reload tests share: the same anchor, shared quota and
/// catalog shape as `orca_config`, plus a dashboard key so the test can drive
/// `/admin/reload` itself instead of waiting for a catalog re-poll.
fn fix4_config(
    catalog_url: &str,
    gateway: &str,
    credentials: &str,
    catalog_credential: &str,
) -> String {
    std::env::set_var("LLMUX_FIX4_ADMIN", "fix4-admin");
    format!(
        r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_CLIENT"]
dashboard_key = "env:LLMUX_FIX4_ADMIN"
[[shared_quotas]]
name = "catalog-free"
rpm = 5
{credentials}[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor"
auth = "none"
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "anchor"
billing = "free"
shared_quota = "catalog-free"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
catalog_url = "{catalog_url}"
base_url = "{gateway}"
credential = "{catalog_credential}"
shared_quota = "catalog-free"
poll_interval_secs = 30
"#
    )
}

/// Daily-only caps on the first alias of the fixture payload.
fn fix4_payload() -> Value {
    let alias = "deepseek/deepseek-v4.1-flash-1214-free";
    let mut payload = orca_payload();
    let entry = payload["data"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["free_alias"] == json!(alias))
        .unwrap();
    entry["daily_limit"] = json!(2);
    entry["minute_limit"] = json!(0);
    payload
}

async fn fix4_upstream() -> (Arc<OrcaUpstream>, TestServer) {
    let upstream = Arc::new(OrcaUpstream {
        authorization: Mutex::new(Vec::new()),
        bodies: Mutex::new(Vec::new()),
    });
    let server = TestServer::start(
        Router::new()
            .route("/v1/chat/completions", post(orca_chat))
            .with_state(Arc::clone(&upstream)),
    )
    .await
    .unwrap();
    (upstream, server)
}

async fn fix4_reload(http: &HttpClient, server: &TestServer) {
    let response = http
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/admin/reload", server.url()))
                .header(header::AUTHORIZATION, "Bearer fix4-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("{}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "the reload must apply");
}

/// FIX4 A: the adapters join their path suffix onto `base.path().trim_end_matches('/')`,
/// so `/v1` and `/v1/` reach the same endpoint. A reload that only respells
/// the base URL of the same account must not refill its spent daily window.
#[tokio::test]
async fn a_trailing_slash_on_the_same_endpoint_keeps_its_spent_daily_window() {
    env();
    std::env::set_var("LLMUX_FIX4_KEY_A", "key-a");
    let catalog = catalog_server(fix4_payload()).await;
    let (upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let credentials = r#"[[credentials]]
id = "orca-key-a"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FIX4_KEY_A"
"#;
    let plain = format!("{}/v1", upstream_server.url());
    let slashed = format!("{plain}/");
    let server = start_app(
        &fix4_config(&catalog.url, &plain, credentials, "orca-key-a"),
        dir.path(),
    )
    .await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );
    assert_eq!(
        upstream.bodies.lock().unwrap().len(),
        2,
        "a refused request must not reach the upstream"
    );

    // The operator respells the same endpoint with a trailing slash: the URL
    // the adapters join onto is unchanged, so the account is unchanged.
    std::fs::write(
        dir.path().join("llmux.toml"),
        fix4_config(&catalog.url, &slashed, credentials, "orca-key-a"),
    )
    .unwrap();
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves, so the refusal below is the
    // carried spend and not a dead generation.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a trailing slash on the same endpoint must not refill a spent daily window"
    );
}

/// FIX4 B: a rebuild starts a fresh OAuth source, which exchanges the refresh
/// token for a new access token. The account behind the credential did not
/// change, so the spent daily window must stay spent even though the bearer
/// the gateway sends really did change.
#[tokio::test]
async fn an_oauth_refresh_on_reload_keeps_its_spent_daily_window() {
    env();
    std::env::set_var("LLMUX_FIX4_REFRESH", "refresh-secret");
    let catalog = catalog_server(fix4_payload()).await;
    let (upstream, upstream_server) = fix4_upstream().await;
    // A token endpoint that hands out a new access token on every exchange,
    // as a provider does each time a refresh token is presented again.
    let issued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint_issued = Arc::clone(&issued);
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move || {
            let issued = Arc::clone(&endpoint_issued);
            async move {
                let index = issued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Json(json!({
                    "access_token": format!("access-{index}"),
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "env:LLMUX_FIX4_REFRESH"
"#,
        token_server.url()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let server = start_app(
        &fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth"),
        dir.path(),
    )
    .await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );
    let before = upstream.authorization.lock().unwrap().clone();
    assert_eq!(before.len(), 2, "two spent requests left the gateway");
    let before_token = before.last().cloned().unwrap();
    assert!(
        before.iter().all(|sent| sent == &before_token),
        "one access token serves the day: {before:?}"
    );

    // Reloading the same config starts a fresh source, which exchanges the
    // refresh token again: the bearer changes, the account does not.
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves, and the bearer it sends is the
    // freshly issued one, so the reload really did exchange the token.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    let after = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        after.len(),
        3,
        "the control lane made exactly one call: {after:?}"
    );
    let after_token = after.last().cloned().unwrap();
    assert!(
        after_token != before_token,
        "the reload must exchange the refresh token for a new access token: {after:?}"
    );

    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a new access token for the same account must not refill a spent daily window"
    );
}

/// FIX6 A: a file-backed OAuth login (`refresh_token = "file:<path>"`) names
/// the account behind the credential. An operator who signs in as ANOTHER
/// account and replaces the token in that same file reloads onto the same leg
/// id, but the replacement has spent nothing: its stated daily allowance is
/// still available, so the lane answers 200 instead of inheriting A's 429.
#[tokio::test]
async fn a_replacement_login_at_the_same_file_starts_fresh() {
    env();
    let catalog = catalog_server(fix4_payload()).await;
    let (upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("refresh");
    std::fs::write(&token_path, "account-a").unwrap();
    // The exchange names the bearer after the account that presented the
    // refresh token, so the control proves the reload really serves B.
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move |body: String| async move {
            let presented = body
                .split('&')
                .find_map(|field| field.strip_prefix("refresh_token="))
                .unwrap_or("");
            let access = match presented {
                "account-a" => "access-a",
                "account-b" => "access-b",
                other => other,
            };
            Json(json!({
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": 3600
            }))
        }),
    ))
    .await
    .unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "file:{}"
"#,
        token_server.url(),
        token_path.display()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let config = fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth");
    let server = start_app(&config, dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    // Account A spends the stated allowance of two.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "account A's stated daily allowance of two must be spent"
    );
    let before = upstream.authorization.lock().unwrap().clone();
    assert!(
        before.iter().all(|sent| sent == "Bearer access-a"),
        "account A's bearer served the day: {before:?}"
    );

    // The operator signs in as account B and replaces the login in place: the
    // same refresh-token file, now holding B's token.
    std::fs::write(&token_path, "account-b").unwrap();
    std::fs::write(dir.path().join("llmux.toml"), &config).unwrap();
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves, and it really exchanged account
    // B's token, so any refusal below is carried spend and not a dead lane.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    let after = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        after.last().map(String::as_str),
        Some("Bearer access-b"),
        "the reload must send account B's bearer: {after:?}"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::OK,
        "account B has spent nothing: a replacement login at the same file must not inherit A's daily spend"
    );
}

/// FIX6 B: the same file holding the SAME account's rotated refresh token is
/// the same login. The gateway writes those rotations itself, so a reload must
/// keep the spent daily window instead of refilling it.
#[tokio::test]
async fn a_rotated_refresh_token_at_the_same_file_keeps_its_spent_daily_window() {
    env();
    let catalog = catalog_server(fix4_payload()).await;
    let (upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("refresh");
    std::fs::write(&token_path, "account-a").unwrap();
    // A provider rotating the refresh token on every exchange: the gateway
    // writes each new token into the sidecar file, as it does for a real login.
    // The endpoint also records the token it was presented, so the test can
    // prove a reload exchanged the token the old build wrote and not the
    // operator's first one.
    let issued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let presented = Arc::new(Mutex::new(Vec::new()));
    let endpoint_issued = Arc::clone(&issued);
    let endpoint_presented = Arc::clone(&presented);
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move |body: String| {
            let issued = Arc::clone(&endpoint_issued);
            let presented = Arc::clone(&endpoint_presented);
            async move {
                let index = issued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let seen = body
                    .split('&')
                    .find_map(|field| field.strip_prefix("refresh_token="))
                    .unwrap_or("")
                    .to_owned();
                presented.lock().unwrap().push(seen);
                Json(json!({
                    "access_token": format!("access-{index}"),
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": format!("rotated-{}", index + 1),
                }))
            }
        }),
    ))
    .await
    .unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "file:{}"
"#,
        token_server.url(),
        token_path.display()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let config = fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth");
    let server = start_app(&config, dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    // Control: the startup exchange rotated the login's own refresh token, and
    // the gateway wrote the new one into the shared sidecar file, so the file
    // no longer holds the operator's token.
    let first_file = std::fs::read_to_string(&token_path).unwrap();
    assert!(
        first_file != "account-a" && first_file.starts_with("rotated-"),
        "the exchange must write the gateway's rotated token into the sidecar: \
         file={first_file:?} presented={:?}",
        presented.lock().unwrap()
    );

    // The account spends the stated allowance of two.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );
    let before = upstream.authorization.lock().unwrap().clone();
    let spent = before.last().cloned().unwrap();
    assert!(
        before[before.len().saturating_sub(3)..]
            .iter()
            .all(|sent| sent == &spent),
        "one access token serves the spent day: {before:?}"
    );
    let file_before_reload = std::fs::read_to_string(&token_path).unwrap();

    // Reloading the same config reads the rotated token from the file and
    // exchanges it again: the bearer changes, the account does not.
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves, and the bearer it sends is a
    // freshly issued one, so the reload really exchanged the rotated token.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    let after = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        after.len(),
        before.len() + 1,
        "the control lane made exactly one call: after={after:?} before={before:?}"
    );
    let reloaded = after.last().cloned().unwrap();
    assert!(
        reloaded != spent,
        "the reload must exchange the rotated refresh token for a new access token: {after:?}"
    );
    let seen = presented.lock().unwrap().clone();
    assert_eq!(
        seen.last().map(String::as_str),
        Some(file_before_reload.as_str()),
        "the reload must present the refresh token the gateway wrote into the file: \
         presented={seen:?} file_before_reload={file_before_reload:?}"
    );
    let reload_file = std::fs::read_to_string(&token_path).unwrap();
    assert!(
        reload_file != file_before_reload,
        "the reload's own exchange must rotate the file again: \
         {file_before_reload:?} -> {reload_file:?}"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the same account's rotated refresh token must not refill a spent daily window"
    );
}

/// FIX6 C: a reload whose exchange is refused publishes a degraded source
/// instead of aborting the reload. The config still names the same login, so
/// the rebuilt executor carries its spent daily window; when the exchange
/// recovers inside that window, the login must not be handed a fresh
/// allowance.
#[tokio::test]
async fn a_refused_reload_exchange_keeps_the_spent_daily_window_after_recovery() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    env();
    let catalog = catalog_server(fix4_payload()).await;
    let (_upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("refresh");
    std::fs::write(&token_path, "account-a").unwrap();
    // The endpoint refuses the exchange while the switch is set, as a
    // provider does during an outage, and rotates otherwise.
    let refuse = Arc::new(AtomicBool::new(false));
    let issued = Arc::new(AtomicUsize::new(0));
    let token_refuse = Arc::clone(&refuse);
    let token_issued = Arc::clone(&issued);
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move |_body: String| {
            let refuse = Arc::clone(&token_refuse);
            let issued = Arc::clone(&token_issued);
            async move {
                if refuse.load(Ordering::Relaxed) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "invalid_grant"})),
                    )
                        .into_response();
                }
                let index = issued.fetch_add(1, Ordering::Relaxed);
                Json(json!({
                    "access_token": format!("access-{index}"),
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": format!("rotated-{}", index + 1),
                }))
                .into_response()
            }
        }),
    ))
    .await
    .unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "file:{}"
"#,
        token_server.url(),
        token_path.display()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let config = fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth");
    let server = start_app(&config, dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );
    let spent_file = std::fs::read_to_string(&token_path).unwrap();

    // The reload's exchange is refused: the gateway must apply it with the
    // credential degraded, not fail the reload.
    refuse.store(true, Ordering::Relaxed);
    fix4_reload(&http, &server).await;
    assert_eq!(
        std::fs::read_to_string(&token_path).unwrap(),
        spent_file,
        "a refused exchange rotates nothing"
    );

    // The endpoint recovers. The background retry exchanges the same login
    // and writes its rotation into the sidecar, so the file proves it.
    refuse.store(false, Ordering::Relaxed);
    let mut recovered = false;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if std::fs::read_to_string(&token_path).unwrap() != spent_file {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "the background retry must exchange the login again within its backoff"
    );

    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the recovered login serves its uncapped lane"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a degraded reload that recovers must not refill a spent daily window"
    );

    // A peer sharing the login rotates it once more and leaves the sidecar
    // readable but not writable to this gateway, as a file rewritten by
    // another process is. This build's token is long lived, so it never
    // exchanges the peer's token: the chain is the only proof that the
    // rotation descends from the login it already knows, and the reload must
    // carry the spent window instead of refilling it.
    let fingerprint = |token: &str| -> String {
        use sha2::{Digest, Sha256};
        format!(
            "sha256:{}",
            Sha256::digest(token.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    };
    let mut side = token_path.as_os_str().to_owned();
    side.push(".lineage");
    let sidecar = std::path::PathBuf::from(side);
    let recorded = std::fs::read_to_string(&sidecar).unwrap();
    let ours = std::fs::read_to_string(&token_path).unwrap();
    let newest = recorded
        .lines()
        .last()
        .unwrap()
        .split_once(' ')
        .unwrap()
        .1
        .to_string();
    assert_eq!(
        newest,
        fingerprint(&ours),
        "the sidecar must name the token the recovered login holds"
    );
    let peer = "rotated-peer";
    std::fs::write(&token_path, peer).unwrap();
    std::fs::write(
        &sidecar,
        format!("{recorded}{newest} {}\n", fingerprint(peer)),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&sidecar).unwrap().permissions();
        permissions.set_mode(0o400);
        std::fs::set_permissions(&sidecar, permissions).unwrap();
    }
    fix4_reload(&http, &server).await;
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a sidecar this gateway can read but not write still proves the peer rotation"
    );
}

/// FIX7: the operator signs in as ANOTHER account and replaces the sidecar
/// while the running build is still alive, so that build's own refresh loop
/// reads and exchanges the new token BEFORE the reload. Only a token the
/// gateway obtained from the endpoint counts as its own, so the replacement is
/// still a new login: the reload must start fresh, not hand B account A's
/// spent daily window. The short token lifetime makes the exchange happen the
/// way it does in the field (login, then reload a moment later).
#[tokio::test]
async fn a_live_refresh_before_reload_does_not_claim_a_replacement_login() {
    env();
    let catalog = catalog_server(fix4_payload()).await;
    let (upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("refresh");
    std::fs::write(&token_path, "account-a").unwrap();
    // The exchange names the bearer after the account that presented the
    // refresh token, so the control proves which login the live build serves.
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move |body: String| async move {
            let presented = body
                .split('&')
                .find_map(|field| field.strip_prefix("refresh_token="))
                .unwrap_or("");
            let access = match presented {
                "account-a" => "access-a",
                "account-b" => "access-b",
                other => other,
            };
            Json(json!({
                "access_token": access,
                "token_type": "Bearer",
                // Short-lived, so the live build refreshes on its own while
                // the replacement sits in the file.
                "expires_in": 2
            }))
        }),
    ))
    .await
    .unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "file:{}"
"#,
        token_server.url(),
        token_path.display()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let config = fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth");
    let server = start_app(&config, dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    // Account A spends the stated allowance of two.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "account A's stated daily allowance of two must be spent"
    );
    let before = upstream.authorization.lock().unwrap().clone();
    assert!(
        before.iter().all(|sent| sent == "Bearer access-a"),
        "account A's bearer served the day: {before:?}"
    );

    // The operator signs in as account B and replaces the login in place while
    // the old build keeps running: its refresh loop exchanges B's token from
    // the file before the reload ever happens.
    std::fs::write(&token_path, "account-b").unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    // Control: the live build serves B's bearer, so the exchange really
    // happened on the replacement and the reload below is not the first read.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the live build must still serve"
    );
    let live = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        live.last().map(String::as_str),
        Some("Bearer access-b"),
        "the live build must have exchanged the replacement's token before the reload: {live:?}"
    );

    std::fs::write(dir.path().join("llmux.toml"), &config).unwrap();
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves and really sends B's bearer.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    let after = upstream.authorization.lock().unwrap().clone();
    assert_eq!(
        after.last().map(String::as_str),
        Some("Bearer access-b"),
        "the reload must send account B's bearer: {after:?}"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::OK,
        "account B has spent nothing: a live exchange of a token the gateway never obtained must not claim the login"
    );
}

/// FIX7 follow-up: gateways can share one refresh-token file and rotate the
/// login in turn. The running build takes up the peer's token before the
/// reload; the provenance sidecar lets it prove that rotation descends from a
/// token it already owned, so the reload keeps the spent daily window instead
/// of handing the same route a fresh allowance.
#[tokio::test]
async fn a_peer_rotation_at_the_shared_file_keeps_its_spent_daily_window() {
    env();
    let catalog = catalog_server(fix4_payload()).await;
    let (_upstream, upstream_server) = fix4_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("refresh");
    std::fs::write(&token_path, "account-a").unwrap();
    let issued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint_issued = Arc::clone(&issued);
    let token_server = TestServer::start(Router::new().route(
        "/token",
        post(move |body: String| {
            let issued = Arc::clone(&endpoint_issued);
            async move {
                let presented = body
                    .split('&')
                    .find_map(|field| field.strip_prefix("refresh_token="))
                    .unwrap_or("");
                let index = issued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Json(json!({
                    // The bearer names the token that was presented, so a
                    // control can tell which login the build served.
                    "access_token": format!("access-{presented}"),
                    "token_type": "Bearer",
                    // Short-lived, so the running build refreshes from the file
                    // while the peer's rotation is what it finds there.
                    "expires_in": 2,
                    "refresh_token": format!("rotated-{}", index + 1)
                }))
            }
        }),
    ))
    .await
    .unwrap();
    let credentials = format!(
        r#"[[credentials]]
id = "orca-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "fix4-client"
refresh_token = "file:{}"
"#,
        token_server.url(),
        token_path.display()
    );
    let gateway = format!("{}/v1", upstream_server.url());
    let config = fix4_config(&catalog.url, &gateway, &credentials, "orca-oauth");
    let server = start_app(&config, dir.path()).await;
    let http = client();
    let name = orca_names("orcarouter")[0].clone();
    let uncapped = orca_names("orcarouter")[1].clone();
    until_models(&http, &server.url(), |names| {
        names.iter().any(|seen| seen == &name)
    })
    .await;

    // The login spends its stated daily allowance of two.
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(chat_status(&http, &server, &name).await, StatusCode::OK);
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the stated daily allowance of two must be spent"
    );

    // A second gateway on the same file rotates the login, the way a peer
    // taking over the shared sidecar does.
    let peer_token = std::fs::read_to_string(&token_path).unwrap();
    let mut peer = llmux_providers::oauth::OAuthConfig::new(
        format!("{}/token", token_server.url()),
        "fix4-client".into(),
        peer_token.clone(),
    );
    peer.refresh_token_path = Some(token_path.clone());
    drop(
        llmux_providers::oauth::OAuthCredentialSource::start(peer)
            .await
            .unwrap(),
    );
    let rotated = std::fs::read_to_string(&token_path).unwrap();
    assert_ne!(
        rotated, peer_token,
        "control: the peer must have rotated the shared token file"
    );
    // The running build refreshes roughly once a second, so it takes the peer's
    // rotation up well inside this window.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;

    std::fs::write(dir.path().join("llmux.toml"), &config).unwrap();
    fix4_reload(&http, &server).await;

    // Control: the rebuilt generation serves from the same login.
    assert_eq!(
        chat_status(&http, &server, &uncapped).await,
        StatusCode::OK,
        "the uncapped lane must serve after the reload"
    );
    assert_eq!(
        chat_status(&http, &server, &name).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a rotation taken up from a peer of the same login must keep its spent daily window"
    );
}
