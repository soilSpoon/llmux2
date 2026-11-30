//! An undated canonical combo must never claim a leg whose upstream names a
//! release-date snapshot (`deepseek-v4-1-flash-1017`). `llmux-config` rejects
//! that mix, so the importer moves such legs to the same-version dated
//! canonical instead of dropping the supply. Undated upstreams stay, and a
//! snapshot from another version (`0731`) never joins the `1017` canonical.

use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use serde_json::{json, Value};

fn fixture() -> Value {
    json!({
        "providerConnections": [
            {"id":"vibe", "provider":"vibe-node", "authType":"apikey", "apiKey":"synthetic-vibe"},
            {"id":"numes", "provider":"numes-node", "authType":"apikey", "apiKey":"synthetic-numes"},
            {"id":"other", "provider":"other-node", "authType":"apikey", "apiKey":"synthetic-other"}
        ],
        "providerNodes": [
            {"id":"vibe-node", "prefix":"vibe", "type":"openai-compatible", "baseUrl":"https://api.mistral.ai/v1"},
            {"id":"numes-node", "prefix":"numes", "type":"openai-compatible", "baseUrl":"https://api.numes.ai/api/v1"},
            {"id":"other-node", "prefix":"other", "type":"openai-compatible", "baseUrl":"https://example.com/v1"}
        ],
        "combos":[
            {"name":"deepseek-v4.1-flash", "models":[
                "numes/deepseek/deepseek-v4.1-flash",
                "vibe/deepseek-v4-1-flash-1017",
                "numes/deepseek-v4-1-flash-1017",
                "other/last"
            ]},
            {"name":"deepseek-v4.1-flash-fast", "models":[
                "vibe/deepseek-v4-1-flash-1017",
                "other/fast-last"
            ]},
            {"name":"deepseek-v4.1-flash-1017", "models":[
                "vibe/deepseek-v4-1-flash-1017",
                "other/dated-last"
            ]},
            {"name":"deepseek-v4-flash", "models":[
                "numes/DeepSeek-V4-Flash-0731",
                "other/old-last"
            ]}
        ],
        "apiKeys":[{"key":"synthetic-client"}]
    })
}

fn upstreams(config: &RuntimeConfig, name: &str) -> Vec<String> {
    let model = &config.models[*config.model_names.get(name).unwrap()];
    model
        .deployments
        .iter()
        .map(|index| {
            config.deployments[index.0 as usize]
                .upstream_model
                .to_string()
        })
        .collect()
}

#[test]
fn dated_legs_leave_undated_combos_and_join_the_same_snapshot_canonical() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();

    let undated = upstreams(&config, "deepseek-v4.1-flash");
    assert!(
        !undated.iter().any(|model| model.contains("1017")),
        "undated canonical kept a dated leg: {undated:?}"
    );
    assert!(
        undated
            .iter()
            .any(|model| model == "deepseek/deepseek-v4.1-flash"),
        "verified undated supply was dropped: {undated:?}"
    );

    let dated = upstreams(&config, "deepseek-v4.1-flash-1017");
    assert_eq!(
        dated
            .iter()
            .filter(|model| model.as_str() == "deepseek-v4-1-flash-1017")
            .count(),
        2,
        "the declared Vibe leg and the moved Numes leg should both serve the dated canonical once: {dated:?}"
    );
    assert!(dated.iter().any(|model| model == "dated-last"));

    let fast = upstreams(&config, "deepseek-v4.1-flash-1017-fast");
    assert_eq!(fast, ["deepseek-v4-1-flash-1017"]);
    assert_eq!(
        upstreams(&config, "deepseek-v4.1-flash-fast"),
        ["fast-last"]
    );

    let old = upstreams(&config, "deepseek-v4-flash-0731");
    assert_eq!(old, ["DeepSeek-V4-Flash-0731"]);
    assert_eq!(upstreams(&config, "deepseek-v4-flash"), ["old-last"]);
    assert!(
        !dated.iter().any(|model| model.contains("0731")),
        "a different snapshot mixed into the 1017 canonical: {dated:?}"
    );

    let warnings = report.warnings.join("\n");
    assert!(
        warnings.contains("deepseek-v4.1-flash-1017"),
        "no migration warning for the moved legs: {warnings}"
    );
}

#[test]
fn moving_dated_legs_out_of_an_undated_combo_can_empty_it() {
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash", "models":["vibe/deepseek-v4-1-flash-1017"]},
        {"name":"deepseek-v4.1-flash-1017", "models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();

    assert!(
        !config.model_names.contains_key("deepseek-v4.1-flash"),
        "an empty undated combo should not be emitted"
    );
    assert_eq!(
        upstreams(&config, "deepseek-v4.1-flash-1017"),
        ["deepseek-v4-1-flash-1017"]
    );
}
