//! A probe scan records its own zero-cost evidence, and only that evidence
//! lets the import adopt a newly published free variant as the first free leg.
//! Everything here runs against a loopback fixture: no live provider is called
//! and every credential is synthetic.

use axum::{http::StatusCode, response::Json, routing::get, routing::post, Router};
use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::path::Path;

const XPLABS: &str = "https://api.experientiallabs.ai/v1";

fn fixture(name: &str, legs: Value) -> Value {
    json!({
        "providerConnections":[
            {"id":"paid","provider":"paid-node","authType":"apikey","apiKey":"synthetic-paid"},
            {"id":"xplabs","provider":"experlabs-node","authType":"apikey","apiKey":"synthetic-xplabs"}
        ],
        "providerNodes":[
            {"id":"paid-node","prefix":"paid","type":"openai-compatible","baseUrl":"https://paid.example/v1"},
            {"id":"experlabs-node","prefix":"experlabs","type":"openai-compatible","baseUrl":"https://api.experientiallabs.ai/v1/"}
        ],
        "combos":[{"name":name,"models":legs}],
        "apiKeys":[{"key":"synthetic-client"}]
    })
}

/// `promos` is the page text the scan reads; `cost` is the `usage.cost` every
/// probe answer carries. The fixture catalog is empty so only the promos are
/// candidates.
async fn scan_server(promos: &'static str, cost: f64) -> TestServer {
    let router = Router::new()
        .route("/models", get(move || async move { promos }))
        .route(
            "/v1/chat/completions",
            post(move || async move { (StatusCode::OK, Json(json!({"usage": {"cost": cost}}))) }),
        );
    TestServer::start(router).await.unwrap()
}

/// The observable scan contract: one CLI run, `--scan-evidence-file` beside the
/// import output. It fails when the flag does not exist yet, which is the red.
fn run_scan(dir: &Path, server: &TestServer, evidence: &Path) -> std::process::Output {
    let key = dir.join("scan-key");
    std::fs::write(&key, "synthetic-key").unwrap();
    std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "experlabs"])
        .arg("--scan-page-url")
        .arg(format!("{}/models", server.url()))
        .arg("--scan-probe-base")
        .arg(format!("{}/v1", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .arg("--scan-evidence-file")
        .arg(evidence)
        .output()
        .unwrap()
}

fn evidence(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str::<Value>(&text)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn legs(output: &Path, name: &str) -> Vec<(String, String)> {
    let config = RuntimeConfig::load(output).unwrap();
    let model = &config.models[*config.model_names.get(name).unwrap()];
    model
        .deployments
        .iter()
        .map(|i| {
            let dep = &config.deployments[i.0 as usize];
            (dep.base_url.to_string(), dep.upstream_model.to_string())
        })
        .collect()
}

/// The goal: a free variant published after the reviewed table was written gets
/// its zero-cost evidence from the system's own probe, and the import then
/// places it as the first free leg. A promo the reviewed table already carries
/// stays out of the evidence, so the reviewed row keeps winning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_scan_writes_zero_cost_evidence_and_the_import_adopts_the_variant_first() {
    let server = scan_server("Free as gpt-7-omega:free Free as deepseek-v4.1-flash", 0.0).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("xplabs-free-variants.json");
    let out = run_scan(dir.path(), &server, &file);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = evidence(&file);
    assert_eq!(
        rows.len(),
        1,
        "only the unpublished variant is evidence, got {rows:?}"
    );
    assert_eq!(rows[0]["combo"], "gpt-7-omega");
    assert_eq!(rows[0]["upstream_id"], "gpt-7-omega:free");
    assert_eq!(rows[0]["cost_basis"], "measured_zero");
    let measured_at = rows[0]["measured_at"].as_str().unwrap();
    assert!(
        !measured_at.is_empty() && measured_at.starts_with("2026-"),
        "measurement time must be this run's, got {measured_at:?}"
    );
    let keys: Vec<&str> = rows[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        ["combo", "cost_basis", "measured_at", "upstream_id"],
        "evidence carries only the admitted keys, never the probe or a key value"
    );

    // The import reads the sidecar the scan wrote beside the output, with no
    // hand-written file, and puts the variant ahead of the paid legs.
    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture("gpt-7-omega", json!(["paid/a"])).to_string(),
        &output,
        None,
        &ImportOptions::default(),
    )
    .unwrap();
    assert_eq!(
        legs(&output, "gpt-7-omega"),
        [
            (XPLABS.to_string(), "gpt-7-omega:free".to_string()),
            ("https://paid.example/v1".to_string(), "a".to_string()),
        ]
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w == "combo gpt-7-omega: prioritized reviewed free XPLabs route"));
}

/// The negative control: a positive cost is not evidence. The scan writes an
/// empty list, and the import never registers the variant: a declared leg for
/// it is dropped as billed like every unverified XPLabs model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_positive_cost_leaves_no_evidence_and_the_import_never_registers() {
    let server = scan_server("Free as billed-alpha:free", 0.5).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("xplabs-free-variants.json");
    let out = run_scan(dir.path(), &server, &file);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        evidence(&file).is_empty(),
        "a billed probe must not leave a free-variant entry"
    );

    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture(
            "billed-alpha",
            json!(["paid/a", "experlabs/billed-alpha:free"]),
        )
        .to_string(),
        &output,
        None,
        &ImportOptions::default(),
    )
    .unwrap();
    let actual = legs(&output, "billed-alpha");
    assert_eq!(
        actual,
        [("https://paid.example/v1".to_string(), "a".to_string())]
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("dropped billed XPLabs route billed-alpha:free")));
}
