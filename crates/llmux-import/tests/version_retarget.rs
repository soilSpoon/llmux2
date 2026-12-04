//! A combo named for one model release sometimes routes every leg to a newer
//! release of the same model: the 2026-12-03 server export names the combo
//! `gemini-2.5-flash` while all five of its legs call `gemini/gemini-3.8-flash`.
//! `llmux-config` rejects that mix, so before this retarget the whole import
//! failed with exit 1 and no overlay could be applied. The importer now moves
//! such a leg to the canonical its upstream names instead of dropping the
//! supply or inventing a model. A leg from a different family or SKU (a Claude
//! tier, a `pro` under a `flash` name) is still left for config validation to
//! reject.

use llmux_config::RuntimeConfig;
use llmux_import::{ImportOptions, ImportReport};
use serde_json::{json, Value};

fn fixture() -> Value {
    json!({
        "apiKeys":[{"key":"synthetic-client"}],
        "providerNodes":[
            {"id":"gemini-node","prefix":"gemini","type":"gemini","baseUrl":"https://generativelanguage.googleapis.com"}
        ],
        "providerConnections":[
            {"id":"gemini-main","provider":"gemini-node","authType":"apikey","apiKey":"synthetic-gemini-main"},
            {"id":"gemini-main-2","provider":"gemini-node","authType":"apikey","apiKey":"synthetic-gemini-main-2"}
        ],
        "combos":[
            {"name":"gemini-2.5-flash","models":[
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini-node","connectionId":"gemini-main"},
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini-node","connectionId":"gemini-main-2"}
            ]},
            {"name":"gemini-3.8-flash","models":[
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini-node","connectionId":"gemini-main"}
            ]}
        ],
        "modelComboMappings":[]
    })
}

fn run(root: &Value) -> Result<(RuntimeConfig, ImportReport), String> {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            ..Default::default()
        },
    )?;
    Ok((RuntimeConfig::load(&output).map_err(|e| format!("load: {e}"))?, report))
}

fn upstreams(config: &RuntimeConfig, name: &str) -> Vec<String> {
    let index = *config
        .model_names
        .get(name)
        .unwrap_or_else(|| panic!("canonical {name} is missing from the emitted config"));
    config.models[index]
        .deployments
        .iter()
        .map(|index| config.deployments[index.0 as usize].upstream_model.to_string())
        .collect()
}

#[test]
fn a_leg_naming_a_newer_release_joins_the_canonical_its_upstream_names() {
    let root = fixture();

    let (config, report) = run(&root).unwrap();

    assert_eq!(upstreams(&config, "gemini-3.8-flash"), ["gemini-3.8-flash"; 3]);
    assert!(
        !config.model_names.contains_key("gemini-2.5-flash"),
        "a combo whose every leg moved away should not be emitted"
    );
    let moved: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| warning.contains("moved"))
        .collect();
    assert_eq!(
        moved.len(),
        2,
        "each moved leg is reported once: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|warning| warning
            == "combo gemini-2.5-flash: moved leg gemini-3.8-flash to canonical gemini-3.8-flash"),
        "{:?}",
        report.warnings
    );
}

#[test]
fn a_stale_combo_name_keeps_serving_when_no_canonical_names_the_new_release_yet() {
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"gemini-2.5-flash","models":[
            {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini-node","connectionId":"gemini-main"}
        ]}
    ]);

    let (config, _report) = run(&root).unwrap();

    assert_eq!(upstreams(&config, "gemini-3.8-flash"), ["gemini-3.8-flash"]);
    assert!(!config.model_names.contains_key("gemini-2.5-flash"));
}

#[test]
fn a_different_family_or_sku_is_still_rejected() {
    for upstream in ["anthropic/claude-sonnet-4-5", "gemini/gemini-2.5-pro"] {
        let mut root = fixture();
        root["combos"] = json!([{"name":"gemini-2.5-flash","models":[upstream]}]);

        let error = run(&root).expect_err("a family or SKU mismatch must still fail");
        assert!(
            error.contains("model identity mismatch"),
            "{upstream}: {error}"
        );
    }
}

#[test]
fn a_relocated_leg_keeps_its_own_credential() {
    let root = fixture();

    let (config, _report) = run(&root).unwrap();

    let index = config.model_names["gemini-3.8-flash"];
    let credentials: Vec<_> = config.models[index]
        .deployments
        .iter()
        .map(|index| config.deployments[index.0 as usize].credential.clone())
        .collect();
    assert_eq!(credentials.len(), 3, "{credentials:?}");
    let mut names: Vec<_> = credentials.into_iter().flatten().collect();
    names.sort();
    assert_eq!(names.len(), 3, "every moved leg keeps a credential");
    let seconds = names.iter().filter(|name| name.ends_with("main-2")).count();
    assert_eq!(seconds, 1, "the second connection's leg survives the move: {names:?}");
}
