//! Regression coverage for the shipped discovery timer: the scan reads the
//! active config to decide whether a provider is connected, where the runtime
//! leg state lives, and which already-configured catalog credential may read a
//! key-only catalog. All provider endpoints are loopback fixtures with
//! synthetic keys.

use axum::{
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::get,
    Router,
};
use llmux_testkit::TestServer;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Output,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

fn scan_config(
    dir: &tempfile::TempDir,
    base_url: &str,
    upstream_model: &str,
    leg_state_path: Option<&Path>,
) -> PathBuf {
    let client_key = dir.path().join("client.key");
    let provider_key = dir.path().join("provider.key");
    std::fs::write(&client_key, "synthetic-client-key").unwrap();
    std::fs::write(&provider_key, "synthetic-provider-key").unwrap();
    let leg_state_path = leg_state_path
        .map(|path| format!("leg_state_path = \"{}\"\n", path.display()))
        .unwrap_or_default();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["file:{}"]
{}

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "{}"
upstream_model = "{}"
billing = "free"
"#,
            client_key.display(),
            leg_state_path,
            provider_key.display(),
            base_url,
            upstream_model
        ),
    )
    .unwrap();
    config
}

fn catalog_server_body() -> serde_json::Value {
    json!({"object": "list", "data": [
        {"id": "vendor/alpha:free", "pricing": {"prompt": "0"}}
    ]})
}

async fn run_scan(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"));
        command.args(args);
        command.output().unwrap()
    })
    .await
    .unwrap()
}

/// The timer cannot know a deployment-specific `server.leg_state_path`: with
/// `--scan-config`, the scan itself must resolve the same effective path the
/// gateway reads. Explicit `--leg-state` remains an override for a read-only
/// or test scan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_scan_config_supplies_the_effective_leg_state_path() {
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(|| async { Json(catalog_server_body()) }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("custom-leg-state.toml");
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        "vendor/alpha:free",
        Some(&state_path),
    );
    let out = run_scan(vec![
        "--scan-free".into(),
        "openrouter".into(),
        "--scan-page-url".into(),
        format!("{}/api/v1/models", server.url()),
        "--scan-config".into(),
        config.display().to_string(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path)
        .unwrap_or_else(|error| panic!("{}: {error}", state_path.display()));
    let row = state.leg("serving-leg").expect("serving-leg row");
    assert_eq!(row.state, llmux_types::LegState::Active);
}

#[cfg(unix)]
fn leg_state_lock_file(path: &Path) -> std::fs::File {
    use std::os::unix::io::AsRawFd;
    let file_name = path
        .file_name()
        .expect("leg state file name")
        .to_string_lossy();
    let lock_path = path.with_file_name(format!("{file_name}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .unwrap();
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(result, 0, "the test fixture must hold the writer lock");
    file
}

/// A scan writes the same leg-state file the gateway updates when a free leg
/// parks. While a gateway writer holds that file's lock, the scan must not
/// replace the file underneath it; it fails the scan instead and can retry on
/// the next timer tick.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr354_scan_write_is_serialized_with_gateway_park_updates() {
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(|| async { Json(catalog_server_body()) }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("custom-leg-state.toml");
    std::fs::write(&state_path, "").unwrap();
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        "vendor/alpha:free",
        Some(&state_path),
    );
    let args = || {
        vec![
            "--scan-free".into(),
            "openrouter".into(),
            "--scan-page-url".into(),
            format!("{}/api/v1/models", server.url()),
            "--scan-config".into(),
            config.display().to_string(),
        ]
    };
    let before = std::fs::read(&state_path).unwrap();
    let _held_lock = leg_state_lock_file(&state_path);
    let out = run_scan(args()).await;
    assert!(
        !out.status.success(),
        "a scan that cannot serialize its write must fail rather than replace the file"
    );
    assert_eq!(
        std::fs::read(&state_path).unwrap(),
        before,
        "the contended scan leaves the gateway-visible state untouched"
    );
    drop(_held_lock);
    llmux_types::LegStateFile::extend_park(
        &state_path,
        llmux_types::LegRow::parked(
            "gateway-parked-leg",
            llmux_types::ParkReason::Balance402,
            None,
            std::time::SystemTime::now(),
        ),
    )
    .unwrap();

    let retry = run_scan(args()).await;
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    assert_eq!(
        state.leg("serving-leg").expect("serving-leg row").state,
        llmux_types::LegState::Active
    );
    assert_eq!(
        state
            .leg("gateway-parked-leg")
            .expect("gateway park survives the scan")
            .state,
        llmux_types::LegState::Parked
    );
}

/// A provider absent from the active config is not connected. The timer still
/// loops the provider table, but that run is a successful no-op before any
/// network read; a keyless private catalog must not turn every tick red.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_scan_config_skips_an_unconfigured_private_provider() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(move || {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                Json(catalog_server_body())
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        "vendor/alpha:free",
        None,
    );
    let outcome_file = dir.path().join("numes.outcome");
    let out = run_scan(vec![
        "--scan-free".into(),
        "numes".into(),
        "--scan-page-url".into(),
        format!("{}/api/v1/models", server.url()),
        "--scan-config".into(),
        config.display().to_string(),
        "--scan-outcome-file".into(),
        outcome_file.display().to_string(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no configured deployments"), "{stdout}");
    assert_eq!(hits.load(Ordering::Relaxed), 0, "no catalog read");
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "skipped-unconfigured"
    );
}

/// A connected key-only catalog already has its account credential in the
/// gateway config. The scheduled scan uses that key instead of requiring a
/// duplicate `--scan-key-file` drop-in; the key value is never printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_scan_config_uses_the_configured_private_catalog_key() {
    let authorization = Arc::new(Mutex::new(None::<String>));
    let seen = Arc::clone(&authorization);
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock().unwrap() = headers
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_string());
                Json(catalog_server_body())
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = scan_config(
        &dir,
        "https://api.numes.ai/api/v1",
        "vendor/alpha:free",
        None,
    );
    let out = run_scan(vec![
        "--scan-free".into(),
        "numes".into(),
        "--scan-page-url".into(),
        format!("{}/api/v1/models", server.url()),
        "--scan-config".into(),
        config.display().to_string(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        authorization.lock().unwrap().as_deref(),
        Some("Bearer synthetic-provider-key")
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains("synthetic-provider-key"),
        "the key must not be logged: {combined}"
    );
}

const ERNIE_FREE: &str = "baidu/ernie-5.5-flash-preview:free";
const PARTICLE_FREE: &str = "particle-ai/particle-1:free";

fn exact_free_id_base_id(exact: &str) -> &str {
    exact.strip_suffix(":free").expect("exact free id")
}

fn exact_free_id_catalog(rows: serde_json::Value) -> String {
    json!({"object": "list", "data": rows}).to_string()
}

fn exact_free_id_paid_rows() -> serde_json::Value {
    json!([
        {"id": exact_free_id_base_id(ERNIE_FREE), "isFree": false, "pricing": {"prompt": "0.0001", "completion": "0.0001"}},
        {"id": exact_free_id_base_id(PARTICLE_FREE), "isFree": false, "pricing": {"prompt": "0.0001", "completion": "0.0001"}}
    ])
}

fn exact_free_id_free_and_paid_rows() -> serde_json::Value {
    json!([
        {"id": exact_free_id_base_id(ERNIE_FREE), "isFree": false, "pricing": {"prompt": "0.0001", "completion": "0.0001"}},
        {"id": ERNIE_FREE, "isFree": true, "pricing": {"prompt": "0", "completion": "0"}},
        {"id": exact_free_id_base_id(PARTICLE_FREE), "isFree": false, "pricing": {"prompt": "0.0001", "completion": "0.0001"}},
        {"id": PARTICLE_FREE, "isFree": true, "pricing": {"prompt": "0", "completion": "0"}}
    ])
}

fn exact_free_id_two_provider_config(dir: &tempfile::TempDir, state_path: &Path) -> PathBuf {
    let client_key = dir.path().join("client.key");
    let openrouter_key = dir.path().join("openrouter.key");
    let kilo_key = dir.path().join("kilo.key");
    std::fs::write(&client_key, "synthetic-client-key").unwrap();
    std::fs::write(&openrouter_key, "synthetic-openrouter-key").unwrap();
    std::fs::write(&kilo_key, "synthetic-kilo-key").unwrap();
    let deployments = [
        (
            "openrouter-ernie",
            "openrouter-key",
            "https://openrouter.ai/api/v1",
            ERNIE_FREE,
        ),
        (
            "openrouter-particle",
            "openrouter-key",
            "https://openrouter.ai/api/v1",
            PARTICLE_FREE,
        ),
        (
            "kilo-ernie",
            "kilo-key",
            "https://ai-gateway.kilo.ai/api/v1",
            ERNIE_FREE,
        ),
        (
            "kilo-particle",
            "kilo-key",
            "https://ai-gateway.kilo.ai/api/v1",
            PARTICLE_FREE,
        ),
    ]
    .iter()
    .map(|(id, credential, base_url, upstream_model)| {
        format!(
            r#"[[models.deployments]]
id = "{id}"
credential = "{credential}"
base_url = "{base_url}"
upstream_model = "{upstream_model}"
billing = "free"
"#
        )
    })
    .collect::<String>();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["file:{}"]
leg_state_path = "{}"

[[credentials]]
id = "openrouter-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[credentials]]
id = "kilo-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[models]]
name = "m"
{deployments}"#,
            client_key.display(),
            state_path.display(),
            openrouter_key.display(),
            kilo_key.display(),
        ),
    )
    .unwrap();
    config
}

async fn scan_exact_free_id_provider(
    provider: &str,
    url: String,
    config: &Path,
    extra: &[String],
) -> Output {
    let mut args = vec![
        "--scan-free".into(),
        provider.into(),
        "--scan-page-url".into(),
        url,
        "--scan-config".into(),
        config.display().to_string(),
    ];
    args.extend(extra.iter().cloned());
    run_scan(args).await
}

/// The two exact free ids from the 2026-12-11 catalog check. When only
/// the paid base-row remains, the exact `:free` leg is `gone`: the paid
/// row is never free evidence and never edits the leg to the paid id.
/// When one provider relists the exact rows, only that provider's legs
/// recover; the other provider stays parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_exact_free_ids_park_and_resurrect_per_provider() {
    let openrouter_body = Arc::new(Mutex::new(exact_free_id_catalog(exact_free_id_paid_rows())));
    let kilo_body = Arc::new(Mutex::new(exact_free_id_catalog(exact_free_id_paid_rows())));
    let openrouter_route = Arc::clone(&openrouter_body);
    let kilo_route = Arc::clone(&kilo_body);
    let server = TestServer::start(
        Router::new()
            .route(
                "/openrouter",
                get(move || {
                    let body = Arc::clone(&openrouter_route);
                    async move { body.lock().unwrap().clone() }
                }),
            )
            .route(
                "/kilo",
                get(move || {
                    let body = Arc::clone(&kilo_route);
                    async move { body.lock().unwrap().clone() }
                }),
            ),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = exact_free_id_two_provider_config(&dir, &state_path);
    for (provider, path) in [("openrouter", "/openrouter"), ("kilo", "/kilo")] {
        let out = scan_exact_free_id_provider(
            provider,
            format!("{}{}", server.url(), path),
            &config,
            &[],
        )
        .await;
        assert!(
            out.status.success(),
            "{provider}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in [
        "openrouter-ernie",
        "openrouter-particle",
        "kilo-ernie",
        "kilo-particle",
    ] {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(llmux_types::ParkReason::Gone), "{id}");
    }
    for paid in [
        exact_free_id_base_id(ERNIE_FREE),
        exact_free_id_base_id(PARTICLE_FREE),
    ] {
        assert_eq!(state.leg(paid), None, "the paid row is not substituted");
    }

    *kilo_body.lock().unwrap() = exact_free_id_catalog(exact_free_id_free_and_paid_rows());
    let out =
        scan_exact_free_id_provider("kilo", format!("{}/kilo", server.url()), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in ["kilo-ernie", "kilo-particle"] {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Active, "{id}");
        assert_eq!(row.reason, None, "{id}");
    }
    for id in ["openrouter-ernie", "openrouter-particle"] {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(llmux_types::ParkReason::Gone), "{id}");
    }

    *openrouter_body.lock().unwrap() = exact_free_id_catalog(exact_free_id_free_and_paid_rows());
    let out = scan_exact_free_id_provider(
        "openrouter",
        format!("{}/openrouter", server.url()),
        &config,
        &[],
    )
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in [
        "openrouter-ernie",
        "openrouter-particle",
        "kilo-ernie",
        "kilo-particle",
    ] {
        assert_eq!(
            state.leg(id).expect(id).state,
            llmux_types::LegState::Active,
            "{id}"
        );
    }
}

/// A 429 is a refused catalog read, not a catalog that removed the model:
/// the writing scan fails, the leg state bytes stay exactly as they were,
/// and the read time is still recorded so the timer does not retry every
/// tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_exact_free_id_scan_429_changes_no_leg() {
    let answer = Arc::new(Mutex::new((
        StatusCode::OK,
        exact_free_id_catalog(json!([
            {"id": ERNIE_FREE, "pricing": {"prompt": "0", "completion": "0"}}
        ])),
    )));
    let route_answer = Arc::clone(&answer);
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(move || {
            let answer = Arc::clone(&route_answer);
            async move { answer.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        ERNIE_FREE,
        Some(&state_path),
    );
    let url = format!("{}/api/v1/models", server.url());
    let out = scan_exact_free_id_provider("openrouter", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let before = std::fs::read(&state_path).unwrap();
    *answer.lock().unwrap() = (
        StatusCode::TOO_MANY_REQUESTS,
        "{\"error\":\"rate limited\"}".into(),
    );
    let last_read = dir.path().join("scan-read.toml");
    let outcome_file = dir.path().join("openrouter-429.outcome");
    let interval_args = |outcome_file: &Path| -> Vec<String> {
        vec![
            "--scan-min-interval".into(),
            "900".into(),
            "--scan-last-read".into(),
            last_read.display().to_string(),
            "--scan-outcome-file".into(),
            outcome_file.display().to_string(),
        ]
    };
    let out = scan_exact_free_id_provider(
        "openrouter",
        url.clone(),
        &config,
        &interval_args(&outcome_file),
    )
    .await;
    assert!(!out.status.success(), "a 429 read is not a successful scan");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("429"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(&state_path).unwrap(), before);
    assert!(std::fs::read_to_string(&last_read)
        .expect("429 read time")
        .contains("openrouter"));
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "catalog-unreadable"
    );

    let outcome_file = dir.path().join("openrouter-skip.outcome");
    let out =
        scan_exact_free_id_provider("openrouter", url, &config, &interval_args(&outcome_file))
            .await;
    assert!(
        out.status.success(),
        "a fresh read time skips the retry: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("not read"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "skipped-interval"
    );
}

/// A catalog envelope that says there is another page is not a complete
/// catalog. Because the adapter contract makes exactly one metadata GET,
/// that response is unreadable evidence for reconciliation: the scan fails
/// and leaves the exact free leg active rather than inferring removal from
/// the rows of page one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_exact_free_id_paginated_catalog_changes_no_leg() {
    let body = Arc::new(Mutex::new(exact_free_id_catalog(json!([
        {"id": ERNIE_FREE, "pricing": {"prompt": "0", "completion": "0"}}
    ]))));
    let route_body = Arc::clone(&body);
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(move || {
            let body = Arc::clone(&route_body);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        ERNIE_FREE,
        Some(&state_path),
    );
    let url = format!("{}/api/v1/models", server.url());
    let out = scan_exact_free_id_provider("openrouter", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let before = std::fs::read(&state_path).unwrap();
    *body.lock().unwrap() = json!({
        "object": "list",
        "data": [{"id": "unrelated/other:free", "pricing": {"prompt": "0", "completion": "0"}}],
        "has_more": true,
        "next": "page-2"
    })
    .to_string();
    let out = scan_exact_free_id_provider("openrouter", url, &config, &[]).await;
    assert!(
        !out.status.success(),
        "a paginated catalog is not evidence of removal"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("partial catalog"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(&state_path).unwrap(), before);
}

fn kenari_openrouter_config(dir: &tempfile::TempDir, state_path: &Path) -> PathBuf {
    let client_key = dir.path().join("client.key");
    let kenari_key = dir.path().join("kenari.key");
    let openrouter_key = dir.path().join("openrouter.key");
    std::fs::write(&client_key, "synthetic-client-key").unwrap();
    std::fs::write(&kenari_key, "synthetic-kenari-key").unwrap();
    std::fs::write(&openrouter_key, "synthetic-openrouter-key").unwrap();
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["file:{}"]
leg_state_path = "{}"

[[credentials]]
id = "kenari-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[credentials]]
id = "openrouter-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[models]]
name = "m"

[[models.deployments]]
id = "kenari-leg"
credential = "kenari-key"
base_url = "https://api.kenari.dev/v1"
upstream_model = "hy4-flash:free"
billing = "free"

[[models.deployments]]
id = "openrouter-leg"
credential = "openrouter-key"
base_url = "https://openrouter.ai/api/v1"
upstream_model = "vendor/alpha:free"
billing = "free"
"#,
            client_key.display(),
            state_path.display(),
            kenari_key.display(),
            openrouter_key.display(),
        ),
    )
    .unwrap();
    config
}

/// One provider's catalog 404 is a read failure for that provider alone:
/// it must name provider, URL and status, leave that provider's prior state
/// untouched, and not stop another provider's successful scan in the same
/// discovery cycle from reconciling its own legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kenari_404_preserves_prior_state_and_openrouter_scan_still_writes() {
    let server = TestServer::start(
        Router::new()
            .route(
                "/kenari-models",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": {"message": "not found"}})),
                    )
                }),
            )
            .route(
                "/openrouter-models",
                get(|| async {
                    Json(json!({"object": "list", "data": [
                        {"id": "vendor/alpha:free"}
                    ]}))
                }),
            ),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    std::fs::write(
        &state_path,
        r#"[[leg]]
id = "kenari-leg"
state = "active"
observed_at = 2026-01-01T00:00:00Z
"#,
    )
    .unwrap();
    let before = std::fs::read(&state_path).unwrap();
    let config = kenari_openrouter_config(&dir, &state_path);
    let outcome_file = dir.path().join("kenari.outcome");
    let kenari_url = format!("{}/kenari-models", server.url());
    let out = scan_exact_free_id_provider(
        "kenari",
        kenari_url.clone(),
        &config,
        &[
            "--scan-outcome-file".into(),
            outcome_file.display().to_string(),
        ],
    )
    .await;
    assert!(
        !out.status.success(),
        "a catalog 404 is not a successful scan of that provider"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("scan-free kenari: GET"),
        "error names the provider and read: {stderr}"
    );
    assert!(
        stderr.contains(&kenari_url),
        "error names the catalog URL: {stderr}"
    );
    assert!(
        stderr.contains("404"),
        "error names the HTTP status: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "catalog-unreadable"
    );
    assert_eq!(
        std::fs::read(&state_path).unwrap(),
        before,
        "the 404 is not evidence that Kenari legs expired, recovered, or went away"
    );

    let outcome_file = dir.path().join("openrouter.outcome");
    let out = scan_exact_free_id_provider(
        "openrouter",
        format!("{}/openrouter-models", server.url()),
        &config,
        &[
            "--scan-outcome-file".into(),
            outcome_file.display().to_string(),
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "completed"
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    assert_eq!(
        state.leg("kenari-leg").expect("kenari row").state,
        llmux_types::LegState::Active,
        "the failed Kenari read keeps its prior row"
    );
    assert_eq!(
        state.leg("openrouter-leg").expect("openrouter row").state,
        llmux_types::LegState::Active,
        "the healthy provider in the same cycle still reconciles"
    );
}

/// Production's current state file holds zero Kenari rows and the 404 scan
/// stops before the state merge. With no prior file, the same 404 must not
/// create one or merge an empty catalog: absence of a readable catalog is
/// not evidence that there are no legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kenari_404_without_a_prior_state_file_creates_no_leg_row() {
    let server = TestServer::start(Router::new().route(
        "/kenari-models",
        get(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": "not found"}})),
            )
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    assert!(!state_path.exists(), "fixture starts with no state file");
    let config = kenari_openrouter_config(&dir, &state_path);
    let outcome_file = dir.path().join("kenari.outcome");
    let out = scan_exact_free_id_provider(
        "kenari",
        format!("{}/kenari-models", server.url()),
        &config,
        &[
            "--scan-outcome-file".into(),
            outcome_file.display().to_string(),
        ],
    )
    .await;
    assert!(!out.status.success(), "a 404 is not a successful scan");
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "catalog-unreadable"
    );
    assert!(
        !state_path.exists(),
        "a 404 read must not create a leg-state file or merge an empty catalog"
    );
}
