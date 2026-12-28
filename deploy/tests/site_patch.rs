//! `llmux2-deploy site-patch`: the repo-owned replacement for the box's
//! untracked site-patch.py. A declared deployment goes under its anchor, a
//! missing anchor is a hard failure, and a rerun reproduces the same bytes.
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const CONFIG: &str = r#"
[server]
listen = "127.0.0.1:8090"

[[models]]
name = "anchor"
[[models.deployments]]
id = "anchor-0"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"

[[models]]
name = "other"
[[models.deployments]]
id = "other-0"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

const PATCH: &str = r#"
schema_version = 1

[[patch]]
model = "anchor"
position = "last"

[patch.deployment]
id = "site-leg"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    patch: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-site-patch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let config = root.join("llmux-next.toml");
        let patch = root.join("site-patch.toml");
        fs::write(&config, CONFIG).unwrap();
        fs::write(&patch, PATCH).unwrap();
        Self {
            root,
            config,
            patch,
        }
    }

    fn write_patch(&self, text: &str) {
        fs::write(&self.patch, text).unwrap();
    }

    fn run(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "site-patch",
                "--config",
                self.config.to_str().unwrap(),
                "--patch",
                self.patch.to_str().unwrap(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn config_text(&self) -> String {
        fs::read_to_string(&self.config).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn document(text: &str) -> toml::Value {
    toml::from_str(text).unwrap()
}

/// The deployments of one model, by id, in document order.
fn legs_of(text: &str, name: &str) -> Vec<String> {
    let document = document(text);
    let models = document["models"].as_array().unwrap();
    let model = models
        .iter()
        .find(|model| model["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no model {name}"));
    model["deployments"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|leg| leg["id"].as_str().unwrap().to_owned())
        .collect()
}

fn assert_rejected(output: &Output, expected: &str) {
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(expected), "{error}");
}

#[test]
fn the_deployment_lands_under_its_anchor_at_last() {
    let fixture = Fixture::new();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        legs_of(&fixture.config_text(), "anchor"),
        ["anchor-0", "site-leg"]
    );
    assert_eq!(legs_of(&fixture.config_text(), "other"), ["other-0"]);
}

#[test]
fn the_first_block_goes_to_the_head_of_its_anchor() {
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace("position = \"last\"", "position = \"first\""));
    let output = fixture.run();
    assert!(output.status.success());
    assert_eq!(
        legs_of(&fixture.config_text(), "anchor"),
        ["site-leg", "anchor-0"]
    );
}

#[test]
fn a_second_run_writes_the_same_bytes() {
    let fixture = Fixture::new();
    assert!(fixture.run().status.success());
    let first = fs::read(&fixture.config).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("already present"),
        "a rerun must report the block as already present"
    );
    assert_eq!(fs::read(&fixture.config).unwrap(), first);
}

#[test]
fn a_missing_anchor_is_a_hard_failure() {
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace("model = \"anchor\"", "model = \"absent-model\""));
    let before = fixture.config_text();
    let output = fixture.run();
    assert_rejected(&output, "anchor model absent-model is not in the candidate");
    assert_eq!(
        fixture.config_text(),
        before,
        "a failed patch must not leave a partially attached deployment"
    );
}

#[test]
fn the_box_append_when_the_wo312_anchor_is_missing_is_refused() {
    // The box script looked for the WO312 dependency block and, when it did
    // not find it, appended the block to the end of a model block and exited
    // 0 with `inserted=True`. A patch whose anchor is absent must fail here
    // and leave the candidate byte-identical instead.
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace(
        "model = \"anchor\"",
        "model = \"deepseek-v4.1-flash-1017-1\"",
    ));
    let before = fixture.config_text();
    let output = fixture.run();
    assert_rejected(
        &output,
        "anchor model deepseek-v4.1-flash-1017-1 is not in the candidate",
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a missing WO312 anchor must not append the block anywhere"
    );
}

#[test]
fn a_patch_entry_that_carries_a_secret_is_refused() {
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace(
        "billing = \"free\"",
        "billing = \"free\"\napi_key = \"sk-live-example-value\"",
    ));
    let before = fixture.config_text();
    let output = fixture.run();
    assert_rejected(&output, "secret-shaped field deployment.api_key");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-example-value"),
        "the refusal must not echo the secret value: {error}"
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused patch must leave the candidate untouched"
    );
}

#[test]
fn a_patch_entry_that_puts_a_key_in_a_header_is_refused() {
    let fixture = Fixture::new();
    fixture.write_patch(&format!(
        "{PATCH}\n[patch.deployment.headers]\nAuthorization = \"Bearer sk-live-example-value\"\n"
    ));
    let output = fixture.run();
    assert_rejected(&output, "secret-carrying header authorization");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-example-value"),
        "the refusal must not echo the header value: {error}"
    );
}

#[test]
fn a_secret_in_a_nested_subtable_is_refused() {
    // A secret does not have to be a top-level field: an `[patch.deployment.x]`
    // subtable carries the same key material past a shallow check.
    let fixture = Fixture::new();
    fixture.write_patch(&format!(
        "{PATCH}\n[patch.deployment.client]\napi_key = \"sk-live-example-value\"\n"
    ));
    let output = fixture.run();
    assert_rejected(&output, "secret-shaped field deployment.client.api_key");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-example-value"),
        "the refusal must not echo the value in a subtable: {error}"
    );
}

#[test]
fn a_header_table_that_is_not_a_table_is_refused() {
    // `headers = "Bearer sk-..."` cannot be checked name by name, so it is a
    // smuggling route and not a declaration.
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace(
        "billing = \"free\"",
        "billing = \"free\"\nheaders = \"Bearer sk-live-example-value\"",
    ));
    let output = fixture.run();
    assert_rejected(
        &output,
        "headers at deployment as a value that is not a table",
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-example-value"),
        "the refusal must not echo the header string: {error}"
    );
}

#[test]
fn an_unlisted_auth_header_name_is_refused() {
    let fixture = Fixture::new();
    fixture.write_patch(&format!(
        "{PATCH}\n[patch.deployment.headers]\nX-Goog-Api-Key = \"sk-live-example-value\"\n"
    ));
    let output = fixture.run();
    assert_rejected(&output, "secret-carrying header x-goog-api-key");
}

#[test]
fn a_cookie_header_is_refused() {
    let fixture = Fixture::new();
    fixture.write_patch(&format!(
        "{PATCH}\n[patch.deployment.headers]\nCookie = \"session=abc\"\n"
    ));
    let output = fixture.run();
    assert_rejected(&output, "secret-carrying header cookie");
}

#[test]
fn userinfo_in_base_url_is_refused() {
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace(
        "billing = \"free\"",
        "billing = \"free\"\nbase_url = \"https://user:sk-live-example-value@proxy.example.com/v1\"",
    ));
    let output = fixture.run();
    assert_rejected(&output, "puts credentials in base_url");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-example-value"),
        "the refusal must not echo the userinfo password: {error}"
    );
}

#[test]
fn an_id_under_another_model_may_not_move() {
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace("id = \"site-leg\"", "id = \"other-0\""));
    let output = fixture.run();
    assert_rejected(&output, "may not move or duplicate a leg");
}

#[test]
fn an_existing_leg_may_not_be_rewritten() {
    let fixture = Fixture::new();
    // Declares an id that already exists under the anchor with the same
    // fields — except billing, so this is a rewrite, not a rerun.
    fixture.write_patch(
        &PATCH
            .replace("id = \"site-leg\"", "id = \"anchor-0\"")
            .replace("billing = \"free\"", "billing = \"billed\""),
    );
    let output = fixture.run();
    assert_rejected(&output, "may not rewrite an existing leg");
}

#[test]
fn an_empty_patch_file_is_a_valid_no_op() {
    let fixture = Fixture::new();
    fixture.write_patch("schema_version = 1\n");
    let before = fixture.config_text();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("declares no patches"));
    assert_eq!(fixture.config_text(), before);
}

#[test]
fn a_schema_other_than_one_or_two_is_rejected() {
    // Schema 1 is the block patch this test file exercises; schema 2 is the
    // regeneration rule set (deploy/tests/regen.rs). Any other number is a
    // rule file written by a stage this binary does not carry.
    let fixture = Fixture::new();
    fixture.write_patch(&PATCH.replace("schema_version = 1", "schema_version = 3"));
    let output = fixture.run();
    assert_rejected(&output, "has schema_version 3, not 1 or 2");
}

#[test]
fn invalid_toml_is_rejected() {
    let fixture = Fixture::new();
    fixture.write_patch("schema_version = 1\n[[patch]\n");
    let output = fixture.run();
    assert_rejected(&output, "is not valid TOML");
}

#[test]
fn a_patch_entry_without_a_deployment_table_is_rejected() {
    let fixture = Fixture::new();
    fixture.write_patch("schema_version = 1\n\n[[patch]]\nmodel = \"anchor\"\n");
    let output = fixture.run();
    assert_rejected(&output, "has no [patch.deployment] table");
}

#[test]
fn the_same_deployment_id_declared_twice_is_rejected() {
    let fixture = Fixture::new();
    let entry = PATCH
        .split_once("schema_version = 1")
        .expect("the base patch declares a schema")
        .1;
    fixture.write_patch(&format!("schema_version = 1\n{entry}\n{entry}"));
    let output = fixture.run();
    assert_rejected(&output, "declares deployment site-leg more than once");
}

#[test]
fn the_patched_candidate_still_loads_as_a_gateway_configuration() {
    let fixture = Fixture::new();
    assert!(fixture.run().status.success());
    llmux_config::ConfigInventory::load(&fixture.config).unwrap_or_else(|error| {
        panic!("patched candidate does not load: {error}");
    });
}
