use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use serde_json::{json, Value};

/// The 2026-12-04 server export names this combo for a release none of its
/// legs serve: every leg calls `gemini/gemini-3.8-flash`.
fn stale_combo_root() -> Value {
    json!({
        "provider_connections": [
            {"id": "google", "provider": "gemini", "auth_type": "apikey", "api_key": "synthetic-google", "is_active": 1},
            {"id": "other", "provider": "openai", "auth_type": "apikey", "api_key": "synthetic-other", "is_active": 1}
        ],
        "api_keys": [{"key": "synthetic-client"}],
        "combos": [
            {"id": "c-stale", "name": "gemini-2.5-flash", "data": {"name": "gemini-2.5-flash", "models": ["gemini/gemini-3.8-flash"]}},
            {"id": "c-family", "name": "claude-haiku-4.5", "data": {"name": "claude-haiku-4.5", "models": ["other/claude-sonnet-4-6"]}},
            {"id": "c-exact", "name": "gemini-3.8-flash", "data": {"name": "gemini-3.8-flash", "models": ["gemini/gemini-3.8-flash"]}}
        ],
        "key_value": {"modelAliases": {}},
        "model_combo_mappings": []
    })
}

fn import(
    root: &Value,
    overlay: Option<&std::path::Path>,
) -> Result<(String, Vec<String>), String> {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("export.json");
    std::fs::write(&input, root.to_string()).unwrap();
    let output = dir.path().join("llmux.toml");
    let report = llmux_import::import_with_options(
        input.to_str().unwrap(),
        &output,
        None,
        &ImportOptions {
            overlay,
            ..ImportOptions::default()
        },
    )?;
    let text = std::fs::read_to_string(&output).unwrap();
    Ok((text, report.warnings))
}

fn leg_ids(text: &str, model: &str) -> Vec<String> {
    let config = RuntimeConfig::parse(text).unwrap();
    let index = config.model_names[model];
    config.models[index]
        .deployments
        .iter()
        .map(|idx| config.deployments[idx.0 as usize].id.to_string())
        .collect()
}

#[test]
fn a_leg_named_for_another_model_is_dropped_not_kept() {
    let (text, warnings) = import(&stale_combo_root(), None).expect("the import succeeds");

    let dropped = leg_ids(&text, "gemini-2.5-flash");
    assert!(
        dropped.is_empty(),
        "the mismatched leg is not in the result: {text}"
    );

    let kept = leg_ids(&text, "gemini-3.8-flash");
    assert_eq!(
        kept.iter().map(|leg| leg.id.as_str()).collect::<Vec<_>>(),
        ["gemini-3.8-flash-0"],
        "a leg that matches its model name is kept"
    );

    let warning = warnings
        .iter()
        .find(|warning| warning.contains("gemini-2.5-flash"))
        .expect("the dropped leg is reported");
    assert!(
        warning.contains("gemini/gemini-3.8-flash") && warning.contains("version"),
        "the warning names the model, the upstream and the kind: {warning}"
    );
    assert!(
        warning.contains("gemini-2.5-flash-0"),
        "the warning names the leg id: {warning}"
    );
}

#[test]
fn a_leg_from_another_family_is_dropped_the_same_way() {
    let (text, warnings) = import(&stale_combo_root(), None).expect("the import succeeds");

    assert!(
        leg_ids(&text, "claude-haiku-4.5").is_empty(),
        "the other-family leg is not in the result: {text}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("claude-haiku-4.5") && warning.contains("family")),
        "{warnings:?}"
    );
}

#[test]
fn the_result_loads_without_a_relaxed_validation() {
    let (text, _) = import(&stale_combo_root(), None).expect("the import succeeds");

    // The unchanged loader rejects a mismatched leg; the result carries none.
    RuntimeConfig::parse(&text).unwrap();
}
