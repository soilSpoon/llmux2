//! `llmux2-deploy export-filter`: the box's untracked `filter-export.py`
//! rules as tracked data, executed by the tracked stage.
//!
//! `fixtures/export-filter-candidate.json` is a synthetic OmniRoute-style
//! export that carries one of every row the tracked rules act on, and
//! `fixtures/export-filter-expected.json` is what the original helper wrote
//! from it. The one substitution is the helper's hardcoded secret path: the
//! box's `/home/opc/llmux2/secrets` does not exist in a test, so both sides
//! point at the same temporary file. Every rule, id and column stays the
//! helper's.
//!
//! Parity is parsed-JSON equality. The stage additionally refuses what the
//! helper let through (a key column that moved, a table that is not a list,
//! an export that is not an object) and writes its output `0600`, because the
//! filtered export is the snapshot the manifest describes.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const RULES: &str = include_str!("../export-filter.toml");
const CANDIDATE: &str = include_str!("fixtures/export-filter-candidate.json");
const EXPECTED: &str = include_str!("fixtures/export-filter-expected.json");
const SECRET: &str = "approved-dahl-key-from-the-site-secret-file\n";
const BOX_SECRET: &str = "/home/opc/llmux2/secrets/upstream-b81dac90-8af2-4bfd-8fc9-94c15b6cd3c6";

struct Fixture {
    root: PathBuf,
    input: PathBuf,
    output: PathBuf,
    rules: PathBuf,
}

impl Fixture {
    fn new(secret: Option<&str>) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-export-filter-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let input = root.join("export.json");
        let output = root.join("export.snapshot.json");
        let rules = root.join("export-filter.toml");
        fs::write(&input, CANDIDATE).unwrap();
        let secret_file = root.join("dahl-secret");
        let text = RULES.replace(BOX_SECRET, secret_file.to_str().unwrap());
        assert!(
            text.contains(secret_file.to_str().unwrap()),
            "the tracked rules must name the box's secret path"
        );
        fs::write(&rules, text).unwrap();
        if let Some(value) = secret {
            fs::write(&secret_file, value).unwrap();
        }
        Self {
            root,
            input,
            output,
            rules,
        }
    }

    fn run(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "export-filter",
                "--input",
                self.input.to_str().unwrap(),
                "--output",
                self.output.to_str().unwrap(),
                "--rules",
                self.rules.to_str().unwrap(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn output_text(&self) -> String {
        fs::read_to_string(&self.output).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn rejected(output: &Output, expected: &str) {
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains(expected), "{error}");
    assert!(
        !error.contains("approved-dahl-key"),
        "the refusal must not echo the key: {error}"
    );
}

fn rows<'a>(document: &'a serde_json::Value, table: &str) -> &'a Vec<serde_json::Value> {
    document
        .get(table)
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("no {table} array in the filtered export"))
}

#[test]
fn the_stage_reproduces_the_helper_output() {
    let fixture = Fixture::new(Some(SECRET));
    let output = fixture.run();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "export-filter failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout.trim(),
        "export-filter: provider_nodes 3->2, provider_connections 3->2, combos 2->1, model_combo_mappings 2->1, secret_override_rows=1"
    );
    assert!(
        !stdout.contains("approved-dahl-key")
            && !String::from_utf8_lossy(&output.stderr).contains("approved-dahl-key"),
        "the stage printed the key"
    );

    let written: serde_json::Value = serde_json::from_str(&fixture.output_text()).unwrap();
    let expected: serde_json::Value = serde_json::from_str(EXPECTED).unwrap();
    assert_eq!(
        written, expected,
        "the filtered export differs from the helper's"
    );

    // The 13-free rule's neighbour: the self-bridge is gone from both tables,
    // the kept rows survive, and the Dahl row carries the secret file's
    // value in both key fields the dump writes.
    let connections = rows(&written, "provider_connections");
    assert!(
        connections.iter().all(|row| row["provider"].as_str()
            != Some("openai-compatible-chat-0957cf29-2802-44a7-a9b4-94cd5a2071c8")),
        "the self-bridge connection is still in the export"
    );
    let dahl = connections
        .iter()
        .find(|row| row["id"].as_str() == Some("b81dac90-8af2-4bfd-8fc9-94c15b6cd3c6"))
        .expect("the Dahl connection is in the export");
    assert_eq!(dahl["api_key"].as_str(), Some(SECRET));
    assert_eq!(dahl["apiKey"].as_str(), Some(SECRET));

    let mode = fs::metadata(&fixture.output).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the filtered export holds keys, so it is 0600");
}

#[test]
fn an_empty_secret_file_is_a_hard_failure() {
    let fixture = Fixture::new(Some(""));
    let output = fixture.run();
    rejected(&output, "is empty");
    assert!(!fixture.output.exists(), "a failed filter wrote an export");
}

#[test]
fn a_missing_secret_file_is_a_hard_failure() {
    let fixture = Fixture::new(None);
    let output = fixture.run();
    rejected(&output, "cannot read the secret file");
    assert!(!fixture.output.exists());
}

#[test]
fn a_connection_whose_key_column_moved_is_refused() {
    // The dump writes `api_key` and `apiKey`; a row with neither means the
    // column moved, and the helper would have written the stale key through.
    let fixture = Fixture::new(Some(SECRET));
    fs::write(
        &fixture.input,
        r#"{"provider_connections": [{"id": "b81dac90-8af2-4bfd-8fc9-94c15b6cd3c6", "provider": "dahl", "token": "stale"}]}"#,
    )
    .unwrap();
    let output = fixture.run();
    rejected(&output, "carries none of the declared key fields");
    assert!(!fixture.output.exists());
}

#[test]
fn an_export_that_is_not_an_object_is_refused() {
    let fixture = Fixture::new(Some(SECRET));
    fs::write(&fixture.input, "[]").unwrap();
    let output = fixture.run();
    rejected(&output, "is not a JSON object");
}

#[test]
fn a_table_that_is_not_an_array_is_refused() {
    let fixture = Fixture::new(Some(SECRET));
    fs::write(&fixture.input, r#"{"provider_nodes": {"id": "x"}}"#).unwrap();
    let output = fixture.run();
    rejected(&output, "is not an array");
}

#[test]
fn invalid_json_is_refused() {
    let fixture = Fixture::new(Some(SECRET));
    fs::write(&fixture.input, "{").unwrap();
    let output = fixture.run();
    rejected(&output, "is not valid JSON");
}
