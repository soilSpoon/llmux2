use llmux_import::ImportOptions;
use serde_json::{json, Value};

/// The 2026-12-04 server export names this combo for a release none of its
/// legs serve: every leg calls `gemini/gemini-3.8-flash`.
fn stale_combo_root() -> Value {
    json!({
        "provider_connections": [
            {"id": "upstream", "provider": "openai", "auth_type": "apikey", "api_key": "synthetic-upstream", "is_active": 1}
        ],
        "api_keys": [{"key": "synthetic-client"}],
        "combos": [
            {"id": "c-stale", "name": "gemini-2.5-flash", "data": {"name": "gemini-2.5-flash", "models": ["openai/gemini-3.8-flash"]}},
            {"id": "c-family", "name": "claude-haiku-4.5", "data": {"name": "claude-haiku-4.5", "models": ["openai/claude-sonnet-4-6"]}},
            {"id": "c-exact", "name": "gemini-3.8-flash", "data": {"name": "gemini-3.8-flash", "models": ["openai/gemini-3.8-flash"]}}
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
    let output = dir.path().join("llmux.toml");
    let report = llmux_import::import_with_options(
        &root.to_string(),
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

#[test]
fn a_leg_named_for_another_model_is_dropped_not_kept() {
    let (text, warnings) = import(&stale_combo_root(), None).expect("the import succeeds");

    assert!(
        !text.contains("\"gemini-2.5-flash\""),
        "a model whose only leg was dropped is not in the result: {text}"
    );
    assert!(
        text.contains("id = \"gemini-3.8-flash-0\""),
        "a leg that matches its model name is kept: {text}"
    );

    let warning = warnings
        .iter()
        .find(|warning| warning.contains("gemini-2.5-flash-0"))
        .expect("the dropped leg is reported");
    assert!(
        warning.contains("gemini-3.8-flash") && warning.contains("version"),
        "the warning names the upstream and the kind of conflict: {warning}"
    );
    assert!(
        warnings.iter().any(
            |warning| warning.contains("gemini-2.5-flash") && warning.contains("without a leg")
        ),
        "the model left without a leg is listed: {warnings:?}"
    );
}

#[test]
fn a_leg_from_another_family_is_dropped_the_same_way() {
    let (text, warnings) = import(&stale_combo_root(), None).expect("the import succeeds");

    assert!(
        !text.contains("\"claude-haiku-4.5\""),
        "the other-family leg is not in the result: {text}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("claude-haiku-4.5-0") && warning.contains("families")),
        "{warnings:?}"
    );
}
