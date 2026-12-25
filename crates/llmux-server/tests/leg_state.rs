//! The leg state file changes routing without a redeploy: a park or a
//! recovery written to the file applies on `/admin/reload`.

use axum::{response::IntoResponse, routing::post, Json, Router};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

fn env() {
    std::env::set_var("LLMUX_LEG_STATE_CLIENT", "client-key");
    std::env::set_var("LLMUX_LEG_STATE_ADMIN", "admin-key");
    std::env::set_var("LLMUX_LEG_STATE_PROVIDER", "synthetic-key");
}

async fn upstream(content: &'static str) -> TestServer {
    TestServer::start(
        Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                Json(json!({"id":"ok","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]}))
                    .into_response()
            }),
        ),
    )
    .await
    .unwrap()
}

fn config(a: &str, b: &str, leg_state_path: &std::path::Path) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"
leg_state_poll_interval_secs = 1
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"
quota = {{ rpm = 100 }}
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
"#,
        leg_state_path.display()
    )
}

type HttpClient = hyper_util::client::legacy::Client<
    hyper_util::client::legacy::connect::HttpConnector,
    Full<axum::body::Bytes>,
>;

async fn call(
    client: &HttpClient,
    method: &str,
    url: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(url)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let response = client
        .request(
            request
                .body(Full::new(axum::body::Bytes::from(
                    serde_json::to_vec(&body.unwrap_or_else(|| json!({}))).unwrap(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(json!(null)))
}

async fn chat(client: &HttpClient, gateway: &TestServer) -> String {
    let (status, body) = call(
        client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"shared","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn reload(client: &HttpClient, gateway: &TestServer) -> (StatusCode, Value) {
    call(
        client,
        "POST",
        &format!("{}/admin/reload", gateway.url()),
        Some("admin-key"),
        None,
    )
    .await
}

const OBSERVED: &str = "observed_at = 2026-12-04T00:00:00Z";

fn parked(id: &str) -> String {
    format!("[[leg]]\nid = \"{id}\"\nstate = \"parked\"\nreason = \"gone\"\n{OBSERVED}\n")
}

const ERNIE_FREE: &str = "baidu/ernie-5.5-flash-preview:free";
const PARTICLE_FREE: &str = "particle-ai/particle-1:free";
const OPENAI_COMPAT_PREFIX: &str = "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c";

/// The customer-facing shape measured on 2026-12-11: five Ernie spellings
/// and four Particle spellings. Every free deployment behind them serves
/// the exact upstream id through Kilo, including the spellings that start
/// with `openrouter/`; `openai-compatible` and `kilo` also carry a billed
/// fallback that must not count as free supply.
fn baseline_customer_models(kilo_url: &str) -> (String, Vec<String>, Vec<String>) {
    let ernie_openai = format!("{OPENAI_COMPAT_PREFIX}/{ERNIE_FREE}");
    let particle_openai = format!("{OPENAI_COMPAT_PREFIX}/{PARTICLE_FREE}");
    let groups = [
        (
            ernie_openai.as_str(),
            Some("kilo-ernie-5.5-flash-preview:free"),
            ERNIE_FREE,
            "ernie-openai",
            true,
        ),
        (
            "openrouter/baidu/ernie-5.5-flash-preview:free",
            Some("ernie-5.5-flash-preview:free"),
            ERNIE_FREE,
            "ernie-openrouter",
            false,
        ),
        (
            "kilo/baidu/ernie-5.5-flash-preview:free",
            None,
            ERNIE_FREE,
            "ernie-kilo",
            true,
        ),
        (
            particle_openai.as_str(),
            Some("particle-1:free"),
            PARTICLE_FREE,
            "particle-openai",
            true,
        ),
        (
            "openrouter/particle-ai/particle-1:free",
            None,
            PARTICLE_FREE,
            "particle-openrouter",
            false,
        ),
        (
            "kilo/particle-ai/particle-1:free",
            None,
            PARTICLE_FREE,
            "particle-kilo",
            true,
        ),
    ];
    let mut text = String::new();
    let mut customer_ids = Vec::new();
    let mut free_deployment_ids = Vec::new();
    for (name, alias, upstream, slug, billed_fallback) in groups {
        customer_ids.push(name.to_owned());
        text.push_str(&format!("[[models]]\nname = \"{name}\"\n"));
        if let Some(alias) = alias {
            customer_ids.push(alias.to_owned());
            text.push_str(&format!("aliases = [\"{alias}\"]\n"));
        }
        for priority in 0..2 {
            let deployment = format!("{slug}-kilo-{priority}");
            free_deployment_ids.push(deployment.clone());
            let auth = if priority == 0 {
                "auth = \"none\"\nprovider = \"openai_compat\"\n".to_owned()
            } else {
                "credential = \"kilo-external\"\n".to_owned()
            };
            text.push_str(&format!(
                "[[models.deployments]]\nid = \"{deployment}\"\n{auth}base_url = \"{kilo_url}/v1\"\nupstream_model = \"{upstream}\"\nbilling = \"free\"\npriority = {priority}\n"
            ));
        }
        if billed_fallback {
            let fallback_upstream = upstream.strip_suffix(":free").unwrap_or(upstream);
            text.push_str(&format!(
                "[[models.deployments]]\nid = \"{slug}-billed-fallback\"\ncredential = \"kilo-external\"\nbase_url = \"{kilo_url}/v1\"\nupstream_model = \"{fallback_upstream}\"\nbilling = \"billed\"\npriority = 2\nfallback = true\n"
            ));
        }
    }
    customer_ids.sort();
    (text, customer_ids, free_deployment_ids)
}

fn baseline_config(
    dir: &std::path::Path,
    kilo_url: &str,
    leg_state_path: &std::path::Path,
) -> (String, Vec<String>, Vec<String>) {
    let ci_key = dir.join("ci");
    std::fs::write(&ci_key, "ci-key").unwrap();
    let (models, customer_ids, free_deployment_ids) = baseline_customer_models(kilo_url);
    let config = format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT", "file:{}"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"

[[server.key_policies]]
key = "file:{}"
free_only = true

[[credentials]]
id = "kilo-external"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"

{models}"#,
        ci_key.display(),
        leg_state_path.display(),
        ci_key.display(),
    );
    (config, customer_ids, free_deployment_ids)
}

async fn listed_model_ids(client: &HttpClient, gateway: &TestServer, key: &str) -> Vec<String> {
    let (status, body) = call(
        client,
        "GET",
        &format!("{}/v1/models", gateway.url()),
        Some(key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]
        .as_array()
        .expect("model list")
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The leg state file at `path` once its park-row writer is done, with
/// the row for `id` parked as a spent balance. The gateway records that
/// park off the request's thread, so the row can land just after the
/// response; every answer queues its row before the response is sent, so
/// waiting for the writer to be idle is waiting for the row.
async fn park_row(path: &std::path::Path, id: &str) -> llmux_types::LegStateFile {
    llmux_core::park_writes_idle(path).await;
    let state = llmux_types::LegStateFile::load(path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let row = state
        .leg(id)
        .unwrap_or_else(|| panic!("no row for {id} in {}", path.display()));
    assert_eq!(row.state, llmux_types::LegState::Parked, "{row:?}");
    assert_eq!(
        row.reason,
        Some(llmux_types::ParkReason::Balance402),
        "{row:?}"
    );
    state
}

/// Waits for the gateway's park-row writer to finish with this file
/// before a test asserts that it wrote nothing. Every 402 answer queues
/// its row before the response is sent, so once no row is waiting or
/// being written, the writer is done: a regression that schedules a write
/// is caught, not raced.
async fn writer_has_had_its_chance(state_path: &std::path::Path) {
    llmux_core::park_writes_idle(state_path).await;
}

/// A reload that turns polling on must reach the leg state poll. The
/// poll has no timer while polling is off, so it depends on the reload
/// wake-up; one the budget guard or the ledger clock took first would
/// leave it asleep, and a park written after that reload would never
/// apply.
#[tokio::test]
async fn one_reload_that_enables_polling_wakes_the_leg_state_poll() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    let text = config(&a.url(), &b.url(), &state_path).replace(
        "leg_state_poll_interval_secs = 1\n",
        "leg_state_poll_interval_secs = 0\n",
    );
    assert!(text.contains("leg_state_poll_interval_secs = 0"));
    std::fs::write(&path, text).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Polling off at start; one reload turns it on (one second).
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Written after the reload, so only the poll applies it.
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let mut seen = String::new();
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-b" {
            break;
        }
    }
    assert_eq!(seen, "from-b", "the reload did not wake the leg state poll");
}

/// With polling off, the poll is woken only by a reload. A reload that
/// moves `server.leg_state_path` must move that poll's read too: the
/// woken poll takes the path from the config it takes the executor from,
/// so a park left in the file named before the reload applies to nothing.
/// With a one-second period the next pass re-reads the path and hides this;
/// here nothing but the woken pass reads the file.
#[tokio::test]
async fn a_woken_poll_reads_the_path_of_the_reload_that_woke_it() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let startup_path = dir.path().join("startup-leg-state.toml");
    let moved_path = dir.path().join("moved-leg-state.toml");
    let text = config(&a.url(), &b.url(), &startup_path).replace(
        "leg_state_poll_interval_secs = 1\n",
        "leg_state_poll_interval_secs = 0\n",
    );
    std::fs::write(&path, text).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // The old file parks leg-a; the config then names a new, empty file.
    // The reload reads the new file, so leg-a still serves.
    std::fs::write(&startup_path, parked("leg-a")).unwrap();
    std::fs::write(&moved_path, "").unwrap();
    std::fs::write(
        &path,
        config(&a.url(), &b.url(), &moved_path).replace(
            "leg_state_poll_interval_secs = 1\n",
            "leg_state_poll_interval_secs = 0\n",
        ),
    )
    .unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // The reload woke the poll. Give it time to run, then ask: the park in
    // the old file must not have reached the routes.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        chat(&client, &gateway).await,
        "from-a",
        "the poll woken by the reload read the file named before it"
    );
}

#[tokio::test]
async fn park_and_recover_in_the_leg_state_file_apply_on_reload() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    // No file: leg-a, the higher-priority leg, serves.
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Park leg-a in the file; reload; the request goes to the other leg.
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // Recover (drop the row); reload; the request returns to leg-a.
    std::fs::write(&state_path, "").unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-a");
}

/// The 2026-12-11 operating baseline's nine customer-facing ids follow
/// their twelve Kilo free supply legs, not their spelling. Parking every
/// free leg hides the canonical ids and aliases even where a billed
/// fallback exists; recovering those legs brings the same nine back.
#[tokio::test]
async fn pr289_baseline_customer_ids_follow_their_kilo_supply_state() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    let (config, customer_ids, free_deployment_ids) =
        baseline_config(dir.path(), "http://127.0.0.1:9", &state_path);
    assert_eq!(customer_ids.len(), 9, "{customer_ids:?}");
    assert_eq!(free_deployment_ids.len(), 12, "{free_deployment_ids:?}");
    std::fs::write(&path, config).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    assert_eq!(
        listed_model_ids(&client, &gateway, "ci-key").await,
        customer_ids,
        "all nine baseline spellings start as free catalog entries"
    );

    let parked_all = free_deployment_ids
        .iter()
        .map(|id| parked(id))
        .collect::<String>();
    std::fs::write(&state_path, parked_all).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        listed_model_ids(&client, &gateway, "ci-key").await,
        Vec::<String>::new(),
        "every spelling must hide when all of its Kilo free supply is parked"
    );

    std::fs::write(&state_path, "").unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        listed_model_ids(&client, &gateway, "ci-key").await,
        customer_ids,
        "the same nine spellings return when the Kilo supply recovers"
    );
}

/// The operating proof for discovery: with polling enabled, the customer-facing
/// `/v1/models` list follows the runtime state file on its own. No reload,
/// redeploy, or restart is involved in either direction.
#[tokio::test]
async fn pr289_customer_model_list_follows_supply_state_without_reload() {
    env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    let (config, customer_ids, free_deployment_ids) =
        baseline_config(dir.path(), "http://127.0.0.1:9", &state_path);
    std::fs::write(&path, config).unwrap();
    let mut runtime = RuntimeConfig::load(&path).unwrap();
    assert_eq!(
        runtime.server.leg_state_poll_interval,
        Some(std::time::Duration::from_secs(60)),
        "the shipped default must poll without a hand-edited config key"
    );
    // The contract under test is that polling is on, not that a test waits a
    // minute twice. Keep the parsed config and shorten only the timer in memory.
    runtime.server.leg_state_poll_interval = Some(std::time::Duration::from_secs(1));
    let router = llmux_server::app_with_path(runtime, Some(path.clone()))
        .await
        .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(
        listed_model_ids(&client, &gateway, "ci-key").await,
        customer_ids,
        "all nine baseline spellings start listed"
    );

    let parked_all = free_deployment_ids
        .iter()
        .map(|id| parked(id))
        .collect::<String>();
    std::fs::write(&state_path, parked_all).unwrap();
    let mut seen = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = listed_model_ids(&client, &gateway, "ci-key").await;
        if seen.is_empty() {
            break;
        }
    }
    assert_eq!(
        seen,
        Vec::<String>::new(),
        "gone supply did not hide the customer-facing model list without a reload"
    );

    std::fs::write(&state_path, "").unwrap();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = listed_model_ids(&client, &gateway, "ci-key").await;
        if seen == customer_ids {
            break;
        }
    }
    assert_eq!(
        seen, customer_ids,
        "restored supply did not return the customer-facing model list without a reload"
    );
}

#[tokio::test]
async fn a_malformed_leg_state_file_rejects_the_reload_and_keeps_routing() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let (status, _) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // Malformed TOML must not load as "no park": the reload is refused and
    // the previous routing (leg-a parked) stays in place.
    let malformed = "[[leg]\nid = \"leg-a\"\nstate = \"parked\"\nreason = \"gone\"\n{OBSERVED}\n";
    std::fs::write(&state_path, malformed).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_leg_state");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("llmux-leg-state.toml"),
        "{}",
        body["error"]["message"]
    );
    assert_eq!(chat(&client, &gateway).await, "from-b", "routing unchanged");
    // The refused file is the operator's to fix: the gateway neither
    // rewrites nor removes it.
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), malformed);
}

#[tokio::test]
async fn an_unknown_key_in_the_leg_state_file_is_tolerated_and_the_park_applies() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    // A file an older version wrote plus one new key (as a newer writer
    // adds `upstream_model` after a spent-balance 402): the server starts
    // and the park in that row still applies.
    std::fs::write(
        &state_path,
        format!(
            "[[leg]]\nid = \"leg-a\"\nstate = \"parked\"\nreason = \"gone\"\nupstream_model = \"test\"\n{OBSERVED}\n"
        ),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");

    // The same file reloads without a refusal and the park stays.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");
}

#[tokio::test]
async fn a_leg_the_config_disables_stays_disabled_after_recovery() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    // The config parks leg-a by expiry and the state file says "active":
    // the file can never enable what the config closes.
    let text = config(&a.url(), &b.url(), &state_path).replace(
        "upstream_model = \"test\"\npriority = 0",
        "upstream_model = \"test\"\npriority = 0\nexpires_at = 2000-01-01T00:00:00Z",
    );
    std::fs::write(&path, text).unwrap();
    std::fs::write(
        &state_path,
        format!("[[leg]]\nid = \"leg-a\"\nstate = \"active\"\n{OBSERVED}\n"),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-b");
}

/// An upstream that answers 402 with a spent balance (the CanTrust shape:
/// `code: insufficient_balance`). `calls` counts the requests it served.
async fn spent_balance_upstream() -> (TestServer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = calls.clone();
    let server = TestServer::start(
        Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let served = served.clone();
                async move {
                    served.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"error":{"code":"insufficient_balance","message":"need 921.87, have 0"}})),
                    )
                }
            }),
        ),
    )
    .await
    .unwrap();
    (server, calls)
}

/// One leg, `cantrust-tencent-hy3`, whose upstream model is `tencent/hy3`:
/// a deployment id that differs from the model id, as in production.
fn cantrust_config(a: &str, leg_state_path: &std::path::Path) -> String {
    format!(
        r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"
[[models]]
name = "tencent/hy3"
[[models.deployments]]
id = "cantrust-tencent-hy3"
credential = "key"
base_url = "{a}/v1"
upstream_model = "tencent/hy3"
priority = 0
billing = "free"
"#,
        leg_state_path.display()
    )
}

#[tokio::test]
async fn a_spent_balance_402_writes_a_balance_402_park_row_with_the_upstream_model() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    // No leg state file exists yet, and the config names the path: the
    // writer creates it.
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one upstream call");

    let state = park_row(&state_path, "cantrust-tencent-hy3").await;
    let row = state
        .leg("cantrust-tencent-hy3")
        .expect("a park row keyed by the deployment id");
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
    // The row carries a real end: the park it records is the cooldown the
    // gateway applied, so a reload reproduces the same park, not a longer one.
    let until = row.parked_until.expect("the cooldown end is recorded");
    assert!(
        until > SystemTime::now(),
        "parked_until {until:?} has passed"
    );
    assert!(row.observed_at > SystemTime::UNIX_EPOCH);

    // The parked leg is skipped until the reload says otherwise: the next
    // request sends nothing upstream.
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the parked leg sends nothing"
    );

    // A reload reads the row back: the park survives the rebuild.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the park survives the reload"
    );

    // One row per deployment: a second 402 after recovery does not duplicate.
    assert_eq!(state.leg.len(), 1);
}

#[tokio::test]
async fn a_balance_402_row_with_upstream_model_raises_no_unknown_key_warning() {
    env();
    let (a, _calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    // A spent-balance 402 writes the park row, with `upstream_model` on it.
    let (status, _) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    park_row(&state_path, "cantrust-tencent-hy3").await;
    let text = std::fs::read_to_string(&state_path).expect("the gateway writes the leg state file");
    assert!(text.contains("upstream_model"), "{text}");

    // A restart reads the file the way startup does: the row the gateway
    // itself wrote is not reported as an unknown key.
    let (_, startup_warnings) =
        llmux_types::LegStateFile::read_strict(&state_path).expect("the file it wrote loads");
    assert!(
        startup_warnings.is_empty(),
        "startup would warn: {startup_warnings:?}"
    );

    // A reload reads the same file and reports no unknown key either.
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let warnings = body["warnings"].as_array().expect("reload lists warnings");
    assert!(
        warnings.is_empty(),
        "reload warned: {}",
        serde_json::to_string(warnings).unwrap()
    );
}

#[tokio::test]
async fn a_402_that_mentions_a_subscription_writes_no_balance_402_row() {
    env();
    let a = TestServer::start(Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            (
                StatusCode::PAYMENT_REQUIRED,
                Json(json!({"error":{"message":"This model requires an active subscription."}})),
            )
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    // Still a quota cooldown (the request is refused), but never recorded
    // as a spent balance: the model needs a plan, not a top-up. Wait for
    // the writer to be done before asserting that it wrote nothing.
    writer_has_had_its_chance(&state_path).await;
    assert!(
        !state_path.exists(),
        "a subscription-only 402 writes no balance_402 row"
    );
}

#[tokio::test]
async fn startup_with_no_leg_state_file_at_the_default_path_starts_with_no_park() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    // No `server.leg_state_path`: the resolved path is the default, next to
    // the config. Nothing is written there before startup.
    let text = config(&a.url(), &b.url(), &dir.path().join("unused.toml"))
        .lines()
        .filter(|line| !line.contains("leg_state_path"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("leg_state_path"));
    std::fs::write(&path, text).unwrap();
    let default = dir.path().join("llmux-leg-state.toml");
    assert!(!default.exists());

    // A missing file is no park and startup succeeds: a gateway with no
    // file yet serves every leg. This test fixes that behaviour.
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");
    assert!(!default.exists(), "startup alone writes no file");
}

#[tokio::test]
async fn a_spent_balance_402_keeps_the_rows_already_in_the_leg_state_file() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    // An operator's row for another leg, and an active row for the leg
    // about to answer 402: both are the file's before the request.
    std::fs::write(
        &state_path,
        format!(
            "[[leg]]\nid = \"other\"\nstate = \"parked\"\nreason = \"gone\"\nobserved_at = 2026-12-04T00:00:00Z\n\n[[leg]]\nid = \"cantrust-tencent-hy3\"\nstate = \"active\"\n{OBSERVED}\n"
        ),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let state = park_row(&state_path, "cantrust-tencent-hy3").await;
    // The other row is untouched; the leg's own row is replaced, not
    // duplicated: same id means update.
    assert_eq!(state.leg.len(), 2, "one row per id");
    assert_eq!(
        state.leg("other").unwrap().reason,
        Some(llmux_types::ParkReason::Gone)
    );
    let row = state.leg("cantrust-tencent-hy3").unwrap();
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
}

#[tokio::test]
async fn a_spent_balance_402_leaves_a_broken_leg_state_file_as_it_was() {
    env();
    let (a, _) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, cantrust_config(&a.url(), &state_path)).unwrap();
    std::fs::write(&state_path, "").unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    // The file breaks after startup (an operator's half-finished edit): a
    // broken file refuses reload, and the writer must not repair it by
    // writing over it either.
    let broken = "[[leg]]\nid = 1\n";
    std::fs::write(&state_path, broken).unwrap();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    // The request keeps its answer: the writer is never fatal to it.
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    // Wait for the writer to be done before asserting it wrote nothing.
    writer_has_had_its_chance(&state_path).await;
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), broken);
}

#[tokio::test]
async fn a_spent_balance_402_with_no_leg_state_file_creates_it_at_the_default_path() {
    env();
    let (a, calls) = spent_balance_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    // No `server.leg_state_path`: the resolved path is the default, next to
    // the config, and nothing is there before the request.
    let text = cantrust_config(&a.url(), &dir.path().join("unused.toml"))
        .lines()
        .filter(|line| !line.contains("leg_state_path"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("leg_state_path"));
    std::fs::write(&path, text).unwrap();
    let default = dir.path().join("llmux-leg-state.toml");
    assert!(!default.exists());
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(json!({"model":"tencent/hy3","messages":[{"role":"user","content":"hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Production has no file today: the first spent-balance 402 creates it,
    // so rows start appearing without an operator step.
    let state = park_row(&default, "cantrust-tencent-hy3").await;
    let row = state
        .leg("cantrust-tencent-hy3")
        .expect("a park row keyed by the deployment id");
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
}

/// (3a) The runtime leg state file is re-read on its own, on a timer, with
/// no reload and no redeploy: a park or a recovery written by discovery
/// applies within one poll. A poll never rebuilds the executor, so ledger
/// usage counted in memory is kept.
#[tokio::test]
async fn the_leg_state_file_applies_on_its_own_within_one_poll() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Park leg-a: the next poll applies it, without /admin/reload.
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let mut seen = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-b" {
            break;
        }
    }
    assert_eq!(seen, "from-b", "the park did not apply without a reload");

    // Recover (drop the row): the next poll returns the request to leg-a.
    std::fs::write(&state_path, "").unwrap();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-a" {
            break;
        }
    }
    assert_eq!(
        seen, "from-a",
        "the recovery did not apply without a reload"
    );
}

/// A poll that reads a malformed state file changes nothing: the previous
/// parks stay, and the error is reported, not applied as "no park".
#[tokio::test]
async fn a_malformed_leg_state_file_changes_nothing_on_poll() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &state_path)).unwrap();
    std::fs::write(&state_path, parked("leg-a")).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-b");

    let malformed = "[[leg]]\nid = \"leg-a\"\nstate = ";
    std::fs::write(&state_path, malformed).unwrap();
    // Longer than one poll: the bad file must not un-park leg-a.
    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
    assert_eq!(chat(&client, &gateway).await, "from-b", "routing unchanged");
    // The refused file is the operator's to fix: a poll that rejects it
    // neither rewrites nor removes it.
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), malformed);
}

/// A reload that changes `server.leg_state_path` moves the poll to the
/// new file. The poll re-reads its period from the active config on every
/// pass; the path is a runtime setting the same way, so a park written to
/// the reloaded file applies without another reload, and a park written to
/// the file named before the reload no longer moves routing.
#[tokio::test]
async fn a_reload_that_moves_the_leg_state_path_moves_the_poll() {
    env();
    let a = upstream("from-a").await;
    let b = upstream("from-b").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let startup_path = dir.path().join("startup-leg-state.toml");
    let moved_path = dir.path().join("moved-leg-state.toml");
    std::fs::write(&path, config(&a.url(), &b.url(), &startup_path)).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // Repoint the file and reload: the reload itself reads the new file.
    std::fs::write(&path, config(&a.url(), &b.url(), &moved_path)).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chat(&client, &gateway).await, "from-a");

    // A park in the new file applies on the next poll, with no reload.
    std::fs::write(&moved_path, parked("leg-a")).unwrap();
    let mut seen = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-b" {
            break;
        }
    }
    assert_eq!(seen, "from-b", "the poll did not follow the reloaded path");

    // A park in the file named before the reload is no longer read.
    std::fs::write(&moved_path, "").unwrap();
    std::fs::write(&startup_path, parked("leg-a")).unwrap();
    let mut seen = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        seen = chat(&client, &gateway).await;
        if seen == "from-a" {
            break;
        }
    }
    assert_eq!(
        seen, "from-a",
        "the poll still reads the file named before the reload"
    );
}

/// An XPLabs upstream that answers 200 as it would after balance recovery or
/// key regeneration, and records the exact upstream model id every dispatched
/// request carried. The guard proof is the dispatch count, not another error.
async fn recovered_xplabs_upstream() -> (TestServer, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_for_route = Arc::clone(&seen);
    let server = TestServer::start(
        Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let seen = Arc::clone(&seen_for_route);
                async move {
                    let model = body["model"].as_str().unwrap().to_owned();
                    seen.lock().unwrap().push(model.clone());
                    Json(json!({
                        "id":"ok",
                        "object":"chat.completion",
                        "model":model,
                        "choices":[{"index":0,"message":{"role":"assistant","content":"served"},"finish_reason":"stop"}]
                    }))
                }
            }),
        ),
    )
    .await
    .unwrap();
    (server, seen)
}

/// A regenerated or re-funded key does not reopen bare XPLabs flash by itself:
/// the `paid_now` rows park both deployments that send that exact upstream id,
/// so the request fails before dispatch even though the loopback upstream would
/// answer 200. The adjacent exact `deepseek-v4.1-flash-1017` leg keeps serving
/// and is the only one the upstream sees.
#[tokio::test]
async fn xplabs_paid_now_park_blocks_a_recovered_key_and_preserves_1017() {
    env();
    let (xplabs, seen) = recovered_xplabs_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    let request_log = dir.path().join("requests.jsonl");
    std::fs::write(
        &path,
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_LEG_STATE_CLIENT"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{}"
request_log = "{}"

[[server.key_policies]]
key = "env:LLMUX_LEG_STATE_CLIENT"
free_only = true

[[credentials]]
id = "xp-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_LEG_STATE_PROVIDER"

[[models]]
name = "deepseek-v4.1-flash"
[[models.deployments]]
id = "deepseek-v4.1-flash-0"
credential = "xp-key"
base_url = "{}/v1"
upstream_model = "deepseek-v4.1-flash"
priority = 0
billing = "free"

[[models]]
name = "deepseek-v4.1-flash-fast"
[[models.deployments]]
id = "deepseek-v4.1-flash-fast-1"
credential = "xp-key"
base_url = "{}/v1"
upstream_model = "deepseek-v4.1-flash"
priority = 1
billing = "free"

[[models]]
name = "deepseek-v4.1-flash-1017"
[[models.deployments]]
id = "deepseek-v4.1-flash-1017-0"
credential = "xp-key"
base_url = "{}/v1"
upstream_model = "deepseek-v4.1-flash-1017"
priority = 0
billing = "free"
"#,
            state_path.display(),
            request_log.display(),
            xplabs.url(),
            xplabs.url(),
            xplabs.url()
        ),
    )
    .unwrap();
    std::fs::write(
        &state_path,
        format!(
            "[[leg]]\nid = \"deepseek-v4.1-flash-0\"\nstate = \"parked\"\nreason = \"paid_now\"\nupstream_model = \"deepseek-v4.1-flash\"\n{OBSERVED}\n\
             [[leg]]\nid = \"deepseek-v4.1-flash-fast-1\"\nstate = \"parked\"\nreason = \"paid_now\"\nupstream_model = \"deepseek-v4.1-flash\"\n{OBSERVED}\n"
        ),
    )
    .unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    for model in ["deepseek-v4.1-flash", "deepseek-v4.1-flash-fast"] {
        let (status, body) = call(
            &client,
            "POST",
            &format!("{}/v1/chat/completions", gateway.url()),
            Some("client-key"),
            Some(json!({"model":model,"messages":[{"role":"user","content":"hi"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{model}: {body}");
        assert_eq!(body["error"]["code"], "rate_limit_exceeded", "{body}");
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "a recovered upstream key must not reopen the parked bare flash legs: {:?}",
        seen.lock().unwrap()
    );
    assert_eq!(
        listed_model_ids(&client, &gateway, "client-key").await,
        vec!["deepseek-v4.1-flash-1017".to_owned()],
        "the customer list keeps 1017 and hides the parked bare-flash spellings"
    );

    let mut flash_records = Vec::new();
    for _ in 0..20 {
        flash_records = std::fs::read_to_string(&request_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| {
                row["model"] == "deepseek-v4.1-flash" || row["model"] == "deepseek-v4.1-flash-fast"
            })
            .collect();
        if flash_records.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(flash_records.len(), 2, "{flash_records:?}");
    for row in &flash_records {
        assert_eq!(
            row["error_kind"], "all_candidates_exhausted",
            "{flash_records:?}"
        );
        assert_eq!(row["attempts"], 0, "{flash_records:?}");
        assert_eq!(
            row["candidate_selection"]["considered"], 1,
            "each customer model considers only its own exact leg; no silent substitution: {flash_records:?}"
        );
        assert_eq!(
            row["candidate_selection"]["skip_reasons"],
            json!({"budget_parked": 1}),
            "the explicit skip reason is the structural park, not an upstream error: {flash_records:?}"
        );
    }

    let (status, body) = call(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", gateway.url()),
        Some("client-key"),
        Some(
            json!({"model":"deepseek-v4.1-flash-1017","messages":[{"role":"user","content":"hi"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["deepseek-v4.1-flash-1017"],
        "only the exact 1017 upstream id may be dispatched: {:?}",
        seen.lock().unwrap()
    );
}

/// A quarantined leg is out of the buyer catalog but still in the sweep's
/// view: the sweep is the traffic that produces the success releasing it,
/// so hiding the model from that key would leave the leg quarantined with
/// nothing left to end it.
#[tokio::test]
async fn the_customer_list_drops_a_quarantined_leg_and_the_probe_list_keeps_it() {
    env();
    let a = upstream("from-a").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux.toml");
    let state_path = dir.path().join("llmux-leg-state.toml");
    let customer = dir.path().join("customer-key");
    let probe = dir.path().join("probe-key");
    std::fs::write(&customer, "customer-key").unwrap();
    std::fs::write(&probe, "probe-key").unwrap();
    let config = format!(
        r#"
[server]
client_keys = ["file:{customer}", "file:{probe}"]
dashboard_key = "env:LLMUX_LEG_STATE_ADMIN"
leg_state_path = "{state}"
leg_state_poll_interval_secs = 1

[[server.key_policies]]
key = "file:{customer}"
free_only = true

[[server.key_policies]]
key = "file:{probe}"
free_only = true
traffic_class = "synthetic_probe"

[[models]]
name = "quarantined-model"
[[models.deployments]]
id = "leg-quarantine"
auth = "none"
provider = "openai_compat"
base_url = "{a}/v1"
upstream_model = "quarantined-upstream"
billing = "free"
priority = 0
"#,
        customer = customer.display(),
        probe = probe.display(),
        state = state_path.display(),
        a = a.url(),
    );
    std::fs::write(&path, config).unwrap();
    let router =
        llmux_server::app_with_path(RuntimeConfig::load(&path).unwrap(), Some(path.clone()))
            .await
            .unwrap();
    let gateway = TestServer::start(router).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http();

    // No quarantine yet: both keys see the model.
    for key in ["customer-key", "probe-key"] {
        assert_eq!(
            listed_model_ids(&client, &gateway, key).await,
            vec!["quarantined-model".to_owned()],
            "{key}"
        );
    }

    let quarantined = format!(
        r#"[[leg]]
id = "leg-quarantine"
state = "parked"
upstream_model = "quarantined-upstream"
quarantine = true
{OBSERVED}
"#
    );
    std::fs::write(&state_path, quarantined).unwrap();
    let (status, body) = reload(&client, &gateway).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        listed_model_ids(&client, &gateway, "customer-key")
            .await
            .is_empty(),
        "a buyer key is not offered the quarantined leg again"
    );
    assert_eq!(
        listed_model_ids(&client, &gateway, "probe-key").await,
        vec!["quarantined-model".to_owned()],
        "the sweep keeps the model it can prove alive"
    );
}
