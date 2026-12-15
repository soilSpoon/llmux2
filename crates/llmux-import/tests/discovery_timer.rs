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

/// A fresh read-time entry is not connection evidence. When the active slot
/// no longer configures the provider, the scan must say unconfigured before
/// the interval file can turn that removed provider into timer coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr357_stale_interval_for_removed_provider_is_skipped_unconfigured() {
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
    let last_read = dir.path().join("scan-read.toml");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(&last_read, format!("numes = {now}\n")).unwrap();
    let outcome_file = dir.path().join("numes.outcome");
    let out = run_scan(vec![
        "--scan-free".into(),
        "numes".into(),
        "--scan-page-url".into(),
        format!("{}/api/v1/models", server.url()),
        "--scan-config".into(),
        config.display().to_string(),
        "--scan-min-interval".into(),
        "900".into(),
        "--scan-last-read".into(),
        last_read.display().to_string(),
        "--scan-outcome-file".into(),
        outcome_file.display().to_string(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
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
        "skipped-interval-unverified",
        "a timestamp backed only by a 429 is a throttled failure, not fresh coverage"
    );
}

/// The opposite half of the interval contract: a skip backed by a scan that
/// completed inside the interval is still genuine fresh coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr357_fresh_completed_scan_skip_is_interval_coverage() {
    let server = TestServer::start(Router::new().route(
        "/api/v1/models",
        get(|| async { Json(catalog_server_body()) }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = scan_config(
        &dir,
        "https://openrouter.ai/api/v1",
        "vendor/alpha:free",
        Some(&state_path),
    );
    let last_read = dir.path().join("scan-read.toml");
    let first_outcome = dir.path().join("openrouter-first.outcome");
    let second_outcome = dir.path().join("openrouter-second.outcome");
    let url = format!("{}/api/v1/models", server.url());
    let args = |outcome_file: &Path| -> Vec<String> {
        vec![
            "--scan-free".into(),
            "openrouter".into(),
            "--scan-page-url".into(),
            url.clone(),
            "--scan-config".into(),
            config.display().to_string(),
            "--scan-min-interval".into(),
            "900".into(),
            "--scan-last-read".into(),
            last_read.display().to_string(),
            "--scan-outcome-file".into(),
            outcome_file.display().to_string(),
        ]
    };
    let first = run_scan(args(&first_outcome)).await;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&first_outcome).expect("first scan outcome"),
        "completed"
    );

    let second = run_scan(args(&second_outcome)).await;
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&second_outcome).expect("second scan outcome"),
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

const RUNCRATE_1017: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1017";
const RUNCRATE_1017_LEGS: [&str; 3] = [
    "runcrate-deepseek-v4-1-flash-1017-free",
    "base1017-fast-runcrate-deepseek-v4-1-flash-1017-free",
    "base1017-ultrafast-runcrate-deepseek-v4-1-flash-1017-free",
];
const RUNCRATE_OTHER_PROVIDER_ROW: &str = r#"[[leg]]
id = "other-provider-free-leg"
state = "active"
observed_at = 2026-12-01T00:00:00Z
"#;

/// The 1017 row with only its price object replaced, so a test can keep the
/// rest of the provider shape while changing the price evidence.
fn runcrate_row_with_pricing(pricing: serde_json::Value) -> serde_json::Value {
    let mut row = runcrate_1017_row();
    row["pricing"] = pricing;
    row
}

/// Keep tiny decimal exponents as raw response bytes. Building the fixture
/// through `serde_json::json!` would convert them to `f64` before the scan.
fn runcrate_catalog_with_raw_pricing(pricing: &str) -> String {
    format!(r#"{{"object":"list","data":[{{"id":"{RUNCRATE_1017}","pricing":{pricing}}}]}}"#)
}

fn runcrate_1017_row() -> serde_json::Value {
    let path = format!(
        "{}/tests/fixtures/discovery/runcrate-1017-20261212.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")),
    )
    .unwrap_or_else(|e| panic!("{path}: not JSON: {e}"));
    catalog["data"][0].clone()
}

/// The active config the 2026-12-12 inventory describes: three Runcrate
/// free legs on the same 1017 upstream, one Experiential Labs leg on another
/// host, and one unrelated provider row already in the leg state file.
fn runcrate_marker_config(dir: &tempfile::TempDir, state_path: &Path) -> PathBuf {
    let client_key = dir.path().join("client.key");
    let provider_key = dir.path().join("provider.key");
    std::fs::write(&client_key, "synthetic-client-key").unwrap();
    std::fs::write(&provider_key, "synthetic-provider-key").unwrap();
    let deployments = [
        (
            RUNCRATE_1017_LEGS[0],
            "https://api.runcrate.ai/v1",
            RUNCRATE_1017,
        ),
        (
            RUNCRATE_1017_LEGS[1],
            "https://api.runcrate.ai/v1",
            RUNCRATE_1017,
        ),
        (
            RUNCRATE_1017_LEGS[2],
            "https://api.runcrate.ai/v1",
            RUNCRATE_1017,
        ),
        (
            "runcrate-deepseek-v4.1-flash-0",
            "https://api.experientiallabs.ai/v1",
            "deepseek-v4.1-flash",
        ),
    ]
    .iter()
    .map(|(id, base_url, upstream_model)| {
        format!(
            r#"[[models]]
name = "{id}"
[[models.deployments]]
id = "{id}"
credential = "scan-key"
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
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

{deployments}"#,
            client_key.display(),
            state_path.display(),
            provider_key.display(),
        ),
    )
    .unwrap();
    config
}

/// The real 2026-12-12 shape drops the free marker and keeps only a positive
/// price on the 1017 id. The three free legs must park as `paid_now`; the
/// Experiential Labs leg on another host and the unrelated provider row must
/// stay untouched. A zero price or `free_tier: true` revives the legs, and an
/// incomplete row with no pricing leaves their state alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr289_runcrate_absent_free_tier_marker_parks_and_revives_the_1017_legs() {
    let body = Arc::new(Mutex::new(
        json!({"object": "list", "data": [runcrate_1017_row()]}).to_string(),
    ));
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
    std::fs::write(&state_path, RUNCRATE_OTHER_PROVIDER_ROW).unwrap();
    let config = runcrate_marker_config(&dir, &state_path);
    let before = llmux_types::LegStateFile::parse(RUNCRATE_OTHER_PROVIDER_ROW)
        .unwrap()
        .0;
    let url = format!("{}/api/v1/models", server.url());

    // Today's catalog: no marker, positive price. The price evidence parks
    // the three free legs and says nothing about the other service.
    let out = scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(llmux_types::ParkReason::PaidNow), "{id}");
    }
    assert_eq!(
        state.leg("runcrate-deepseek-v4.1-flash-0"),
        None,
        "a leg on another service host is outside this scan"
    );
    assert_eq!(
        state.leg("other-provider-free-leg"),
        before.leg("other-provider-free-leg"),
        "an unrelated provider row is not this scan's evidence"
    );

    // The free marker returns on the same id: the legs revive.
    let mut free_row = runcrate_1017_row();
    let free_object = free_row.as_object_mut().unwrap();
    free_object.insert("free_tier".into(), json!(true));
    free_object.insert("free_allowance".into(), json!({"paused": false}));
    *body.lock().unwrap() = json!({"object": "list", "data": [free_row]}).to_string();
    let out = scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Active, "{id}");
        assert_eq!(row.reason, None, "{id}");
    }

    // An incomplete catalog carries no price fact: `unknown` keeps the
    // current state instead of parking a free leg on absent evidence.
    *body.lock().unwrap() = json!({"object": "list", "data": [{"id": RUNCRATE_1017}]}).to_string();
    let out = scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Active, "{id}");
        assert_eq!(row.reason, None, "{id}");
    }
    assert_eq!(
        state.leg("other-provider-free-leg"),
        before.leg("other-provider-free-leg")
    );

    // The review example: a numeric per-token `prompt` where the provider
    // publishes a string. A wrong JSON type is no evidence, so the active
    // legs stay active instead of parking on a shape the provider never
    // sends, and a wrong-typed positive price is no billing fact either.
    for wrong in [
        json!({"input": 0, "output": 0, "prompt": 0, "completion": "0"}),
        json!({"input": 0, "output": 0, "prompt": 0.0000001029, "completion": "0.0000003087"}),
    ] {
        *body.lock().unwrap() =
            json!({"object": "list", "data": [runcrate_row_with_pricing(wrong)]}).to_string();
        let out = scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let state = llmux_types::LegStateFile::load(&state_path).unwrap();
        for id in RUNCRATE_1017_LEGS {
            let row = state.leg(id).expect(id);
            assert_eq!(row.state, llmux_types::LegState::Active, "{id}");
            assert_eq!(row.reason, None, "{id}");
        }
    }

    // A wrong-typed zero is not a free recovery: with the legs parked at the
    // real positive price, the review example leaves them parked as
    // `paid_now` instead of reviving them on a shape the provider never sends.
    *body.lock().unwrap() = json!({"object": "list", "data": [runcrate_1017_row()]}).to_string();
    let out = scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(llmux_types::ParkReason::PaidNow), "{id}");
    }

    *body.lock().unwrap() = json!({"object": "list", "data": [runcrate_row_with_pricing(
        json!({"input": 0, "output": 0, "prompt": 0, "completion": "0"})
    )]})
    .to_string();
    let out = scan_exact_free_id_provider("runcrate", url, &config, &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(row.state, llmux_types::LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(llmux_types::ParkReason::PaidNow), "{id}");
    }
}

/// Tiny nonzero prices must not look like a free recovery. Positive tiny
/// evidence keeps a `paid_now` park because the row is billed; negative tiny
/// evidence keeps it because the row is unknown. A valid all-zero row is the
/// control that does revive the legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr355_tiny_decimal_exponent_prices_do_not_revive_paid_now_legs() {
    let positive_normal = runcrate_catalog_with_raw_pricing(
        r#"{"input":0.1029,"output":0.3087,"prompt":"0.0000001029","completion":"0.0000003087"}"#,
    );
    let body = Arc::new(Mutex::new(positive_normal.clone()));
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
    std::fs::write(&state_path, "").unwrap();
    let config = runcrate_marker_config(&dir, &state_path);
    let url = format!("{}/api/v1/models", server.url());

    let scan = || scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]);
    let parked_count = || {
        let state = llmux_types::LegStateFile::load(&state_path).unwrap();
        RUNCRATE_1017_LEGS
            .iter()
            .filter(|id| {
                state.leg(id).is_some_and(|row| {
                    row.state == llmux_types::LegState::Parked
                        && row.reason == Some(llmux_types::ParkReason::PaidNow)
                })
            })
            .count()
    };

    let out = scan().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(parked_count(), RUNCRATE_1017_LEGS.len());

    let cases = [
        (
            "positive tiny numeric input",
            r#"{"input":1e-999,"output":0,"prompt":"0","completion":"0"}"#,
        ),
        (
            "positive tiny numeric output",
            r#"{"input":0,"output":1e-324,"prompt":"0","completion":"0"}"#,
        ),
        (
            "positive tiny string prompt",
            r#"{"input":0,"output":0,"prompt":"1e-999","completion":"0"}"#,
        ),
        (
            "positive tiny string completion",
            r#"{"input":0,"output":0,"prompt":"0","completion":"1e-324"}"#,
        ),
        (
            "negative tiny numeric input",
            r#"{"input":-1e-999,"output":0,"prompt":"0","completion":"0"}"#,
        ),
        (
            "negative tiny numeric output",
            r#"{"input":0,"output":-1e-324,"prompt":"0","completion":"0"}"#,
        ),
        (
            "negative tiny string prompt",
            r#"{"input":0,"output":0,"prompt":"-1e-999","completion":"0"}"#,
        ),
        (
            "negative tiny string completion",
            r#"{"input":0,"output":0,"prompt":"0","completion":"-1e-324"}"#,
        ),
    ];
    let mut failures = Vec::new();
    for (name, pricing) in cases {
        *body.lock().unwrap() = positive_normal.clone();
        let out = scan().await;
        assert!(
            out.status.success(),
            "{name} repark: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        *body.lock().unwrap() = runcrate_catalog_with_raw_pricing(pricing);
        let out = scan().await;
        assert!(
            out.status.success(),
            "{name} scan: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parked = parked_count();
        if parked != RUNCRATE_1017_LEGS.len() {
            failures.push(format!(
                "{name}: parked={parked} expected={}",
                RUNCRATE_1017_LEGS.len()
            ));
        }
    }

    *body.lock().unwrap() = runcrate_catalog_with_raw_pricing(
        r#"{"input":0e999,"output":-0,"prompt":"0e999","completion":"-0.0"}"#,
    );
    let out = scan().await;
    assert!(
        out.status.success(),
        "zero control: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        assert_eq!(
            state.leg(id).expect(id).state,
            llmux_types::LegState::Active,
            "zero control must revive {id}"
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// The 1017 row with caller-supplied raw fields, so a test keeps an unparseable
/// or exponent spelling the way the provider would have sent it.
fn runcrate_catalog_with_raw_fields(fields: &str) -> String {
    format!(r#"{{"object":"list","data":[{{"id":"{RUNCRATE_1017}",{fields}}}]}}"#)
}

/// A malformed number spelling is not price evidence. `0e1.0` is invalid JSON;
/// the parked `paid_now` legs must stay parked because the scan fails before
/// it writes any leg state, not revive on a truncated `0e1` prefix read as 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr355_malformed_number_price_does_not_revive_paid_now_legs() {
    let positive_normal = runcrate_catalog_with_raw_pricing(
        r#"{"input":0.1029,"output":0.3087,"prompt":"0.0000001029","completion":"0.0000003087"}"#,
    );
    let body = Arc::new(Mutex::new(positive_normal));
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
    std::fs::write(&state_path, "").unwrap();
    let config = runcrate_marker_config(&dir, &state_path);
    let url = format!("{}/api/v1/models", server.url());

    let scan = || scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]);
    let parked_count = || {
        let state = llmux_types::LegStateFile::load(&state_path).unwrap();
        RUNCRATE_1017_LEGS
            .iter()
            .filter(|id| {
                state.leg(id).is_some_and(|row| {
                    row.state == llmux_types::LegState::Parked
                        && row.reason == Some(llmux_types::ParkReason::PaidNow)
                })
            })
            .count()
    };

    let out = scan().await;
    assert!(
        out.status.success(),
        "initial park: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(parked_count(), RUNCRATE_1017_LEGS.len());

    *body.lock().unwrap() = runcrate_catalog_with_raw_fields(
        r#""pricing":{"input":0e1.0,"output":0,"prompt":"0","completion":"0"}"#,
    );
    let out = scan().await;
    assert!(
        !out.status.success(),
        "a malformed catalog number must be no evidence: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        parked_count(),
        RUNCRATE_1017_LEGS.len(),
        "a failed scan must leave the parked legs unchanged"
    );
}

/// A zero-mantissa exponent in non-price metadata states no date. `0e0` is
/// binary zero at every exponent, so it must not become integer `0` (1970);
/// a free leg stays active, not parked expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr355_zero_exponent_expiration_does_not_park_a_free_leg() {
    let free_pricing = r#""pricing":{"input":0,"output":0,"prompt":"0","completion":"0"}"#;
    let body = Arc::new(Mutex::new(runcrate_catalog_with_raw_fields(free_pricing)));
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
    std::fs::write(&state_path, "").unwrap();
    let config = runcrate_marker_config(&dir, &state_path);
    let url = format!("{}/api/v1/models", server.url());

    let scan = || scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]);

    let out = scan().await;
    assert!(
        out.status.success(),
        "free seed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        assert_eq!(
            state.leg(id).expect(id).state,
            llmux_types::LegState::Active,
            "free seed must keep {id} active"
        );
    }

    *body.lock().unwrap() =
        runcrate_catalog_with_raw_fields(&format!(r#"{free_pricing},"expiration_date":0e0"#));
    let out = scan().await;
    assert!(
        out.status.success(),
        "expiration scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&state_path).unwrap();
    for id in RUNCRATE_1017_LEGS {
        let row = state.leg(id).expect(id);
        assert_eq!(
            row.state,
            llmux_types::LegState::Active,
            "0e0 is not a date and must not park {id}"
        );
        assert_ne!(row.reason, Some(llmux_types::ParkReason::Expired), "{id}");
        assert_eq!(row.free_until, None, "0e0 states no free end for {id}");
    }
}

/// A JSON key escape is decoded by serde before the adapter reads a price, so
/// an escaped `input` key must be the same price evidence as its plain
/// spelling. The tiny positive price is billed evidence: the parked `paid_now`
/// legs must stay parked, not revive through the zero the rewrite skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr355_escaped_price_key_underflow_does_not_revive_paid_legs() {
    let positive_normal = runcrate_catalog_with_raw_pricing(
        r#"{"input":0.1029,"output":0.3087,"prompt":"0.0000001029","completion":"0.0000003087"}"#,
    );
    let body = Arc::new(Mutex::new(positive_normal));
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
    std::fs::write(&state_path, "").unwrap();
    let config = runcrate_marker_config(&dir, &state_path);
    let url = format!("{}/api/v1/models", server.url());

    let scan = || scan_exact_free_id_provider("runcrate", url.clone(), &config, &[]);
    let parked_count = || {
        let state = llmux_types::LegStateFile::load(&state_path).unwrap();
        RUNCRATE_1017_LEGS
            .iter()
            .filter(|id| {
                state.leg(id).is_some_and(|row| {
                    row.state == llmux_types::LegState::Parked
                        && row.reason == Some(llmux_types::ParkReason::PaidNow)
                })
            })
            .count()
    };

    let out = scan().await;
    assert!(
        out.status.success(),
        "initial park: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(parked_count(), RUNCRATE_1017_LEGS.len());

    *body.lock().unwrap() = runcrate_catalog_with_raw_pricing(
        r#"{"in\u0070ut":1e-999,"output":0,"prompt":"0","completion":"0"}"#,
    );
    let out = scan().await;
    assert!(
        out.status.success(),
        "escaped price scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        parked_count(),
        RUNCRATE_1017_LEGS.len(),
        "an escaped price key must not revive the paid_now legs"
    );
}

/// A provider metadata failure is only a catalog outage after the required
/// operational cleanup succeeds. If the fail-closed park cannot be written,
/// no `catalog-unreadable` token may remain for the timer to tolerate.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr357_failed_fail_closed_park_leaves_no_catalog_outcome() {
    let server = TestServer::start(Router::new().route(
        "/api/v1/credits",
        get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    std::fs::write(&state_path, "").unwrap();
    let config = scan_config(
        &dir,
        "https://api.experientiallabs.ai/v1",
        "deepseek-v4.1-flash",
        Some(&state_path),
    );
    let outcome_file = dir.path().join("experlabs.outcome");
    let _held_lock = leg_state_lock_file(&state_path);
    let out = run_scan(vec![
        "--scan-free".into(),
        "experlabs".into(),
        "--scan-probe-base".into(),
        format!("{}/v1", server.url()),
        "--scan-metadata-only".into(),
        "--scan-config".into(),
        config.display().to_string(),
        "--scan-outcome-file".into(),
        outcome_file.display().to_string(),
    ])
    .await;
    assert!(
        !out.status.success(),
        "the metadata failure and failed park write are not a successful scan"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("fail-closed leg-state write failed"),
        "the operational failure stays visible: {stderr}"
    );
    assert!(
        !outcome_file.exists(),
        "no catalog outcome may be published when the required park write failed: {}",
        outcome_file.display()
    );
}

/// A wrapped key is a local input error before any provider request. It must
/// not be labelled a catalog outage, and the entitlement guard still parks
/// the exact bare-flash target fail-closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr357_multiline_experlabs_key_is_usage_and_still_parks_fail_closed() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let server = TestServer::start(Router::new().route(
        "/api/v1/credits",
        get(move || {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                Json(json!({}))
            }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = scan_config(
        &dir,
        "https://api.experientiallabs.ai/v1",
        "deepseek-v4.1-flash",
        Some(&state_path),
    );
    let key_file = dir.path().join("wrapped.key");
    std::fs::write(&key_file, "synthetic\nwrapped-key\n").unwrap();
    let outcome_file = dir.path().join("experlabs.outcome");
    let out = run_scan(vec![
        "--scan-free".into(),
        "experlabs".into(),
        "--scan-probe-base".into(),
        format!("{}/v1", server.url()),
        "--scan-metadata-only".into(),
        "--scan-key-file".into(),
        key_file.display().to_string(),
        "--scan-config".into(),
        config.display().to_string(),
        "--scan-outcome-file".into(),
        outcome_file.display().to_string(),
    ])
    .await;
    assert!(
        !out.status.success(),
        "a malformed key override is not a successful scan"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid key bytes") || stderr.contains("could not build"),
        "the local construction error stays visible: {stderr}"
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "the malformed key must be rejected before any provider request"
    );
    assert!(
        !outcome_file.exists(),
        "a local malformed key must not publish catalog-unreadable or coverage"
    );
    let state = llmux_types::LegStateFile::load(&state_path)
        .unwrap_or_else(|error| panic!("{}: {error}", state_path.display()));
    let row = state.leg("serving-leg").expect("bare-flash target row");
    assert_eq!(row.state, llmux_types::LegState::Parked);
    assert_eq!(row.reason, Some(llmux_types::ParkReason::PaidNow));
}

/// When the active config has Experiential deployments but none sends the
/// exact bare-flash upstream id, the metadata-only scan has no account verdict
/// to reconcile. It is still a successful no-op, and the timer must be able to
/// tell that no-op apart from an operational failure without reading metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn experlabs_metadata_only_without_a_target_writes_skipped_unconfigured() {
    let hits = Arc::new(AtomicUsize::new(0));
    let credits_hits = Arc::clone(&hits);
    let discount_hits = Arc::clone(&hits);
    let server = TestServer::start(
        Router::new()
            .route(
                "/api/v1/credits",
                get(move || {
                    let hits = Arc::clone(&credits_hits);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        Json(json!({}))
                    }
                }),
            )
            .route(
                "/api/plan-discounts",
                get(move || {
                    let hits = Arc::clone(&discount_hits);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        Json(json!({"models": []}))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("leg-state.toml");
    let config = scan_config(
        &dir,
        "https://api.experientiallabs.ai/v1",
        "deepseek-v4.1-flash-1017",
        Some(&state_path),
    );
    let outcome_file = dir.path().join("experlabs.outcome");
    let out = run_scan(vec![
        "--scan-free".into(),
        "experlabs".into(),
        "--scan-page-url".into(),
        format!("{}/models", server.url()),
        "--scan-probe-base".into(),
        format!("{}/v1", server.url()),
        "--scan-metadata-only".into(),
        "--scan-config".into(),
        config.display().to_string(),
        "--scan-outcome-file".into(),
        outcome_file.display().to_string(),
    ])
    .await;
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "no exact bare-flash target means no account metadata read"
    );
    assert!(
        !state_path.exists(),
        "a targetless scan has no leg-state write to make"
    );
    assert_eq!(
        std::fs::read_to_string(&outcome_file).expect("scan outcome"),
        "skipped-unconfigured"
    );
}
