//! `llmux2-deploy snapshot-record`: the tracked half of the snapshot
//! producer.
//!
//! The wrapper regenerates only from a retained snapshot plus a manifest that
//! states when the input was observed, which source produced it, and the
//! model/deployment/credential set it covers. This stage writes that statement
//! beside the bytes and `freshness` then decides the same way the wrapper does:
//! a missing, stale, future-dated, back-dated or serving-inconsistent
//! statement stops the run before the importer reads the snapshot.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const ACTIVE: &str = r#"
[server]
listen = "127.0.0.1:8090"

[[models]]
name = "served-model"
[[models.deployments]]
id = "served-leg"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

const SNAPSHOT: &str =
    r#"{"provider_nodes":[],"provider_connections":[],"api_key":"sk-live-example-value"}"#;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Fixture {
    root: PathBuf,
    export: PathBuf,
    active: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-snapshot-record-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let export = root.join("export.snapshot.json");
        let active = root.join("llmux-a.toml");
        fs::write(&export, SNAPSHOT).unwrap();
        fs::set_permissions(&export, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&active, ACTIVE).unwrap();
        Self {
            root,
            export,
            active,
        }
    }

    fn record(&self, observed_at: Option<u64>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"));
        command.args([
            "snapshot-record",
            "--export",
            self.export.to_str().unwrap(),
            "--active",
            self.active.to_str().unwrap(),
            "--source",
            "omniroute-sqlite-dump+export-filter",
        ]);
        if let Some(at) = observed_at {
            command.args(["--observed-at", &at.to_string()]);
        }
        command.env("HOME", &self.root).output().unwrap()
    }

    fn freshness(&self, at: u64, max_age: u64) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "freshness",
                "--snapshot",
                self.export.to_str().unwrap(),
                "--config",
                self.active.to_str().unwrap(),
                "--now",
                &at.to_string(),
                "--max-age",
                &max_age.to_string(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn manifest_text(&self) -> String {
        fs::read_to_string(format!("{}.manifest.json", self.export.display())).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_refused(output: &Output, expected: &str) {
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains(expected), "{error}");
}

#[test]
fn the_record_makes_the_snapshot_fresh_for_the_wrapper() {
    let fixture = Fixture::new();
    let at = now();
    let stdout = assert_ok(&fixture.record(Some(at)));
    assert!(
        stdout.contains("covers 1 models, 1 deployments, 0 credentials"),
        "the record must state the coverage: {stdout}"
    );
    let manifest: serde_json::Value = serde_json::from_str(&fixture.manifest_text()).unwrap();
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["observed_at_unix"], at);
    assert_eq!(manifest["source"], "omniroute-sqlite-dump+export-filter");
    assert_eq!(manifest["models"], serde_json::json!(["served-model"]));
    assert_eq!(manifest["deployments"], serde_json::json!(["served-leg"]));
    assert_eq!(manifest["credentials"], serde_json::json!([]));
    assert!(
        !fixture.manifest_text().contains("sk-live-example-value"),
        "the manifest must state ids, never key material"
    );

    // The wrapper's own check accepts the statement, and reports what it
    // covered.
    let fresh = assert_ok(&fixture.freshness(at + 10, 60));
    assert!(fresh.contains("serving fully covered"), "{fresh}");
}

#[test]
fn a_manifest_observed_outside_the_window_is_stale() {
    let fixture = Fixture::new();
    let at = now();
    assert_ok(&fixture.record(Some(at - 1_000)));
    // Recording an old observation is allowed; the freshness check is what
    // refuses it, exactly as the wrapper's does.
    assert_refused(&fixture.freshness(at, 60), "past the 60s freshness limit");
}

#[test]
fn the_record_refuses_an_observation_in_the_future() {
    let fixture = Fixture::new();
    let at = now();
    assert_refused(&fixture.record(Some(at + 1_000)), "is in the future of now");
}

#[test]
fn the_record_refuses_a_snapshot_another_account_can_read() {
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.export, fs::Permissions::from_mode(0o644)).unwrap();
    assert_refused(&fixture.record(Some(now())), "must write it 0600");
}

#[test]
fn the_record_refuses_an_empty_snapshot() {
    let fixture = Fixture::new();
    fs::write(&fixture.export, "").unwrap();
    fs::set_permissions(&fixture.export, fs::Permissions::from_mode(0o600)).unwrap();
    assert_refused(&fixture.record(Some(now())), "is empty");
}

#[test]
fn a_serving_slot_that_moved_past_the_record_is_not_covered() {
    let fixture = Fixture::new();
    let at = now();
    assert_ok(&fixture.record(Some(at)));
    // Serving gains a model after the snapshot was observed: the statement
    // no longer covers what the wrapper is about to regenerate, so the run
    // stops before the candidate is removed.
    fs::write(
        &fixture.active,
        format!(
            "{ACTIVE}\n[[models]]\nname = \"new-model\"\n[[models.deployments]]\nid = \"new-leg\"\nprovider = \"openai_responses\"\nupstream_model = \"gpt-5-mini\"\nbilling = \"free\"\n"
        ),
    )
    .unwrap();
    assert_refused(
        &fixture.freshness(at + 10, 60),
        "served models the snapshot manifest does not cover",
    );
}
