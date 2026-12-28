//! `llmux2-deploy freshness`: the snapshot manifest contract that sits in
//! front of the prune import. A missing, stale, back-dated or
//! serving-inconsistent manifest stops the run before any regeneration.
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ACTIVE: &str = r#"
[server]
listen = "127.0.0.1:8090"

[[credentials]]
kind = "api_key"
id = "cred-1"
provider = "openai"
key = "test"

[[models]]
name = "m-one"
[[models.deployments]]
id = "leg-one"
credential = "cred-1"
base_url = "https://api.openai.com/v1"
upstream_model = "gpt-5-mini"
billing = "free"

[[models]]
name = "m-two"
[[models.deployments]]
id = "leg-two"
credential = "cred-1"
base_url = "https://api.openai.com/v1"
upstream_model = "gpt-5-mini"
billing = "billed"
"#;

struct Fixture {
    root: PathBuf,
    snapshot: PathBuf,
    manifest: PathBuf,
    active: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-snapshot-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let snapshot = root.join("export.snapshot.json");
        fs::write(&snapshot, b"{\"credentials\":[]}").unwrap();
        let manifest = root.join("export.snapshot.json.manifest.json");
        let active = root.join("llmux-a.toml");
        fs::write(&active, ACTIVE).unwrap();
        Self {
            root,
            snapshot,
            manifest,
            active,
        }
    }

    /// The manifest a conforming producer writes: observation time, source
    /// and the full set of identity names the snapshot covers.
    fn write_manifest(&self, observed_at: u64, source: &str, coverage: Value) {
        let manifest = json!({
            "schema_version": 1,
            "observed_at_unix": observed_at,
            "source": source,
            "models": coverage["models"],
            "deployments": coverage["deployments"],
            "credentials": coverage["credentials"],
        });
        fs::write(&self.manifest, serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    fn full_coverage(&self, observed_at: u64) {
        self.write_manifest(
            observed_at,
            "omniroute-sqlite-dump",
            json!({
                "models": ["m-one", "m-two"],
                "deployments": ["leg-one", "leg-two"],
                "credentials": ["cred-1"],
            }),
        );
    }

    fn run(&self, now: u64, max_age: u64) -> Output {
        let now = now.to_string();
        let max_age = max_age.to_string();
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "freshness",
                "--snapshot",
                self.snapshot.to_str().unwrap(),
                "--config",
                self.active.to_str().unwrap(),
                "--now",
                now.as_str(),
                "--max-age",
                max_age.as_str(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn stderr(&self, output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn assert_rejected(output: &Output, fixture: &Fixture, expected: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", fixture.stderr(output));
    let error = fixture.stderr(output);
    assert!(error.contains(expected), "{error}");
}

#[test]
fn freshness_accepts_a_fresh_manifest_that_covers_serving() {
    let fixture = Fixture::new();
    fixture.full_coverage(now());
    let output = fixture.run(now(), 3600);
    assert!(output.status.success(), "{}", fixture.stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("serving fully covered"), "{stdout}");
    assert!(
        stdout.contains("covers 2 models, 2 deployments, 1 credentials"),
        "{stdout}"
    );
}

#[test]
fn freshness_accepts_a_snapshot_that_covers_more_than_serving() {
    let fixture = Fixture::new();
    fixture.write_manifest(
        now(),
        "site-dump",
        json!({
            "models": ["m-one", "m-two", "not-served"],
            "deployments": ["leg-one", "leg-two", "not-served-leg"],
            "credentials": ["cred-1", "not-served-cred"],
        }),
    );
    let output = fixture.run(now(), 3600);
    assert!(output.status.success(), "{}", fixture.stderr(&output));
}

#[test]
fn freshness_rejects_a_snapshot_without_a_manifest() {
    let fixture = Fixture::new();
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "no readable snapshot manifest");
    assert!(
        fixture.stderr(&output).contains("observed_at_unix"),
        "the failure must name what the producer has to record: {}",
        fixture.stderr(&output)
    );
}

#[test]
fn freshness_rejects_an_observation_past_the_limit() {
    let fixture = Fixture::new();
    fixture.full_coverage(now() - 600);
    let output = fixture.run(now(), 60);
    assert!(
        !output.status.success(),
        "a stale snapshot must stop the run"
    );
    assert!(
        fixture
            .stderr(&output)
            .contains("past the 60s freshness limit"),
        "{}",
        fixture.stderr(&output)
    );
}

#[test]
fn freshness_rejects_an_observation_in_the_future() {
    let fixture = Fixture::new();
    fixture.full_coverage(now() + 3600);
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "in the future of now");
}

#[test]
fn freshness_rejects_a_manifest_written_before_the_snapshot_bytes() {
    let fixture = Fixture::new();
    let observed = now();
    fixture.full_coverage(observed);
    // Second-resolution mtimes: a full second guarantees the snapshot is
    // newer than the statement made about it.
    thread::sleep(Duration::from_millis(1100));
    fs::write(&fixture.snapshot, b"{\"credentials\":[]}").unwrap();
    let output = fixture.run(observed + 2, 3600);
    assert_rejected(&output, &fixture, "written before the snapshot bytes");
}

#[test]
fn freshness_rejects_a_manifest_short_of_served_models() {
    let fixture = Fixture::new();
    fixture.write_manifest(
        now(),
        "site-dump",
        json!({
            "models": ["m-one"],
            "deployments": ["leg-one", "leg-two"],
            "credentials": ["cred-1"],
        }),
    );
    let output = fixture.run(now(), 3600);
    assert_rejected(
        &output,
        &fixture,
        "served models the snapshot manifest does not cover",
    );
    assert!(fixture.stderr(&output).contains("m-two"));
}

#[test]
fn freshness_rejects_a_manifest_short_of_served_deployments() {
    let fixture = Fixture::new();
    fixture.write_manifest(
        now(),
        "site-dump",
        json!({
            "models": ["m-one", "m-two"],
            "deployments": ["leg-one"],
            "credentials": ["cred-1"],
        }),
    );
    let output = fixture.run(now(), 3600);
    assert_rejected(
        &output,
        &fixture,
        "served deployments the snapshot manifest does not cover",
    );
    assert!(fixture.stderr(&output).contains("leg-two"));
}

#[test]
fn freshness_rejects_a_manifest_short_of_served_credentials() {
    let fixture = Fixture::new();
    fixture.write_manifest(
        now(),
        "site-dump",
        json!({
            "models": ["m-one", "m-two"],
            "deployments": ["leg-one", "leg-two"],
            "credentials": [],
        }),
    );
    let output = fixture.run(now(), 3600);
    assert_rejected(
        &output,
        &fixture,
        "served credentials the snapshot manifest does not cover",
    );
    assert!(fixture.stderr(&output).contains("cred-1"));
}

#[test]
fn freshness_rejects_a_manifest_with_another_schema_or_no_source() {
    let fixture = Fixture::new();
    let manifest = json!({
        "schema_version": 2,
        "observed_at_unix": now(),
        "source": "site-dump",
        "models": ["m-one", "m-two"],
        "deployments": ["leg-one", "leg-two"],
        "credentials": ["cred-1"],
    });
    fs::write(&fixture.manifest, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "has schema_version 2, not 1");

    let manifest = json!({
        "schema_version": 1,
        "observed_at_unix": now(),
        "source": "  ",
        "models": ["m-one", "m-two"],
        "deployments": ["leg-one", "leg-two"],
        "credentials": ["cred-1"],
    });
    fs::write(&fixture.manifest, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "names no source");
}

#[test]
fn freshness_rejects_an_empty_snapshot() {
    let fixture = Fixture::new();
    fs::write(&fixture.snapshot, b"").unwrap();
    fixture.full_coverage(now());
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "is empty");
}

#[test]
fn freshness_rejects_an_active_config_the_gateway_would_not_load() {
    let fixture = Fixture::new();
    fs::write(&fixture.active, b"not a config").unwrap();
    fixture.full_coverage(now());
    let output = fixture.run(now(), 3600);
    assert_rejected(&output, &fixture, "not one the gateway loads");
}

#[test]
fn freshness_requires_every_option() {
    let fixture = Fixture::new();
    for args in [
        vec!["freshness", "--snapshot", "x"],
        vec!["freshness", "--snapshot", "x", "--config", "y"],
        vec![
            "freshness",
            "--snapshot",
            "x",
            "--config",
            "y",
            "--now",
            "1",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args(&args)
            .env("HOME", &fixture.root)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("required:"));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
        .args([
            "freshness",
            "--now",
            "x",
            "--snapshot",
            "s",
            "--config",
            "c",
            "--max-age",
            "1",
        ])
        .env("HOME", &fixture.root)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid value"));
}
