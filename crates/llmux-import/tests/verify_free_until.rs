//! `--verify-free` reports each free leg's provider-announced end date and
//! fails when such a date has passed while the leg is still enabled.

use axum::{routing::post, Json, Router};
use llmux_testkit::TestServer;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn write_config(dir: &Path, deployments: &str) -> std::path::PathBuf {
    let client_key = dir.join("client.key");
    let upstream_key = dir.join("upstream.key");
    fs::write(&client_key, "synthetic-client-key").unwrap();
    fs::write(&upstream_key, "synthetic-upstream-key").unwrap();
    let config = dir.join("llmux.toml");
    fs::write(
        &config,
        format!(
            r#"[server]
client_keys = ["file:{}"]

[[credentials]]
id = "upstream"
kind = "api_key"
provider = "openai_compat"
key = "file:{}"

[[models]]
name = "canonical"

{}
"#,
            client_key.display(),
            upstream_key.display(),
            deployments
        ),
    )
    .unwrap();
    config
}

fn free_upstream() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|| async { Json(json!({"usage": {"cost": 0.0}})) }),
    )
}

fn run_verify(config: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .arg("--verify-free")
        .arg(config)
        .arg("--verify-free-probe-budget")
        .arg("16")
        .output()
        .expect("llmux-import runs")
}

fn leg(id: &str, base: &str, extra: &str) -> String {
    format!(
        "[[models.deployments]]\nid = \"{id}\"\ncredential = \"upstream\"\nbase_url = \"{base}\"\nupstream_model = \"{id}\"\nbilling = \"free\"\n{extra}\n"
    )
}

fn report_of(stdout: &[u8]) -> Value {
    serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "verify-free must print a JSON report: {e}; stdout: {}",
            String::from_utf8_lossy(stdout)
        )
    })
}

fn row<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["legs"]
        .as_array()
        .expect("report has legs")
        .iter()
        .find(|row| row["leg_id"] == id)
        .unwrap_or_else(|| panic!("no row for {id}: {report}"))
}

/// A leg whose provider announced no end date reports unknown, and the run
/// succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_reports_unknown_when_no_end_date_is_known() {
    let server = TestServer::start(free_upstream()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let base = format!("{}/v1", server.url());
    let config = write_config(dir.path(), &leg("free-unknown-end", &base, ""));
    let out = run_verify(&config);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = report_of(&out.stdout);
    let row = row(&report, "free-unknown-end");
    assert_eq!(row["free_until"], Value::Null, "{row}");
    assert_eq!(row["free_until_source"], Value::Null, "{row}");
    assert_eq!(row["free_status"], "unknown", "{row}");
}

/// A free leg still enabled after the end its own metadata announced is a
/// contradiction the operator must see: a named status and a non-zero exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_free_exits_non_zero_on_free_expired_still_active() {
    let server = TestServer::start(free_upstream()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(
        dir.path(),
        &leg(
            "free-lapsed",
            &format!("{}/v1", server.url()),
            "free_until = 2020-01-01T00:00:00Z\nfree_until_source = \"kilo:expiration_date\"\n",
        ),
    );
    let out = run_verify(&config);
    let report = report_of(&out.stdout);
    let row = row(&report, "free-lapsed");
    assert_eq!(row["free_status"], "free_expired_still_active", "{row}");
    assert!(
        !out.status.success(),
        "a lapsed free offer that is still active must fail the run"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("FREE_EXPIRED_STILL_ACTIVE"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
