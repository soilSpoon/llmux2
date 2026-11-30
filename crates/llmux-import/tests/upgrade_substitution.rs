use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use serde_json::{json, Value};
use std::fs;

fn fixture() -> Value {
    json!({
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[{"id":"combo-id","name":"canonical","data":{"name":"canonical","models":["openai/test"]}}],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[]
    })
}

#[test]
fn overlay_preserves_the_explicit_upgrade_pair_through_regeneration() {
    let root = fixture();
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    fs::write(
        &overlay,
        r#"
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "muse-13"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.3"
billing = "free"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
    )
    .unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&overlay),
            ..ImportOptions::default()
        },
    )
    .unwrap();
    let text = fs::read_to_string(&output).unwrap();
    assert!(text.contains("[[model_upgrades]]"), "{text}");
    let config = RuntimeConfig::load(&output).unwrap();
    assert!(config.model_names.contains_key("muse-spark-1.2"));
    assert!(config.model_names.contains_key("muse-spark-1.3"));
}
