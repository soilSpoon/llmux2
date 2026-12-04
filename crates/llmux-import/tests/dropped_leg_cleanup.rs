use llmux_import::ImportOptions;
use serde_json::{json, Value};
use std::fs;

/// A combo filed under a release none of its legs serve.
fn stale_combo_root() -> Value {
    json!({
        "provider_connections": [
            {"id": "upstream", "provider": "openai", "auth_type": "apikey", "api_key": "synthetic-upstream", "is_active": 1}
        ],
        "api_keys": [{"key": "synthetic-client"}],
        "combos": [
            {"id": "c-stale", "name": "gemini-2.5-flash", "data": {"name": "gemini-2.5-flash", "models": ["openai/gemini-3.8-flash"]}},
            {"id": "c-exact", "name": "gemini-3.8-flash", "data": {"name": "gemini-3.8-flash", "models": ["openai/gemini-3.8-flash"]}}
        ],
        "key_value": {"modelAliases": {}},
        "model_combo_mappings": []
    })
}

fn import(root: &Value, overlay: &str) -> Result<(String, Vec<String>), String> {
    let dir = tempfile::tempdir().unwrap();
    let overlay_path = dir.path().join("site.toml");
    fs::write(&overlay_path, overlay).unwrap();
    let output = dir.path().join("llmux.toml");
    let report = llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&overlay_path),
            ..ImportOptions::default()
        },
    )?;
    let text = fs::read_to_string(&output).unwrap();
    Ok((text, report.warnings))
}

/// A model can lose one leg and keep another. A guard that names the
/// dropped leg and the surviving one keeps only the surviving entry.
#[test]
#[ignore = "red evidence #287 N1: covered by run 47384534511"]
fn a_budget_guard_forgets_a_dropped_leg_and_keeps_the_rest() {
    let overlay = r#"
[[models]]
name = "gemini-2.5-flash"

[[models.deployments]]
id = "stale-guard-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "gemini-3.8-flash"
billing = "free"

[[models.deployments]]
id = "stale-guard-leg-kept"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "gemini-2.5-flash"
billing = "free"

[[models]]
name = "gemini-3.8-flash"

[[budget_guards]]
id = "guard"
credential = "upstream-upstream"
usage_url = "https://example.com/usage"
internal_budget_usd = 1.0
deployments = ["stale-guard-leg", "gemini-3.8-flash-0"]
"#;
    let (text, warnings) = import(&stale_combo_root(), overlay).expect("the import succeeds");

    let value: toml::Value = toml::from_str(&text).unwrap();
    let guards = value["budget_guards"]
        .as_array()
        .expect("the guard is kept");
    assert_eq!(guards.len(), 1, "exactly one guard is kept: {text}");
    let kept: Vec<&str> = guards[0]["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert_eq!(kept, ["gemini-3.8-flash-0"]);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("budget guard") && warning.contains("stale-guard-leg")),
        "the guard cleanup is reported: {warnings:?}"
    );
}

/// A pair whose request model lost its last leg leaves with the model, so
/// validation does not reject the dangling pair.
#[test]
#[ignore = "red evidence #287 N1: covered by run 47384534511"]
fn an_upgrade_pair_leaves_with_the_model_that_lost_its_last_leg() {
    let overlay = r#"
[[models]]
name = "gemini-2.5-flash"

[[model_upgrades]]
request = "gemini-2.5-flash"
supply = "gemini-3.8-flash"
"#;
    let (text, warnings) = import(&stale_combo_root(), overlay).expect("the import succeeds");

    assert!(
        !text.contains("[[model_upgrades]]"),
        "the pair leaves with its model: {text}"
    );
    assert!(
        warnings.iter().any(|warning| {
            warning.contains("gemini-2.5-flash -> gemini-3.8-flash") && warning.contains("skipped")
        }),
        "the skipped pair is reported: {warnings:?}"
    );
}

/// The removed model's aliases join the catch-all exclusion with its name.
#[test]
fn the_aliases_of_a_removed_model_are_excluded_from_the_catch_all() {
    let overlay = r#"
[[models]]
name = "gemini-2.5-flash"
aliases = ["gemini-2.5-flash-alias"]

[[models]]
name = "gemini-3.8-flash"

[[models]]
name = "*"

[[models.deployments]]
id = "catch-all"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "*"
billing = "free"
"#;
    let (text, _) = import(&stale_combo_root(), overlay).expect("the import succeeds");

    let value: toml::Value = toml::from_str(&text).unwrap();
    let wildcard = value["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"].as_str() == Some("*"))
        .expect("the catch-all stays");
    let exclude: Vec<&str> = wildcard["exclude"]
        .as_array()
        .map(|entries| entries.iter().filter_map(toml::Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        exclude.contains(&"gemini-2.5-flash") && exclude.contains(&"gemini-2.5-flash-alias"),
        "name and alias are both excluded: {exclude:?}\n{text}"
    );
}
