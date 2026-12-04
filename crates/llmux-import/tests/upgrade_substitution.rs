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

/// The shape the server carries: one pair, naming the single supply leg the
/// operator vetted. It lives only in the site overlay, never in the export.
const SITE_PAIR: &str = r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = ["deepseek-v4-flash-0731-0"]
"#;

fn deepseek_root() -> Value {
    json!({
        "provider_connections":[
            {"id":"exact","provider":"openai","auth_type":"apikey","api_key":"synthetic-exact","is_active":1},
            {"id":"dahl","provider":"openai","auth_type":"apikey","api_key":"synthetic-dahl","is_active":1}
        ],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"c-exact","name":"deepseek-v4-flash","data":{"name":"deepseek-v4-flash","models":["openai/deepseek-v4-flash"]}},
            {"id":"c-dahl","name":"deepseek-v4-flash-0731","data":{"name":"deepseek-v4-flash-0731","models":["openai/deepseek-v4-flash-0731"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[]
    })
}

fn import_with_pair(root: &Value, pair: &str) -> Result<String, String> {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    fs::write(&overlay, pair).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&overlay),
            ..ImportOptions::default()
        },
    )?;
    let text = fs::read_to_string(&output).unwrap();
    Ok(text)
}

fn blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if line.starts_with("[[model_upgrades]]") {
            current = Some(String::new());
        } else if line.starts_with('[') {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
        } else if let Some(block) = current.as_mut() {
            block.push_str(line.trim());
            block.push('\n');
        }
    }
    blocks.extend(current);
    blocks
}

#[test]
fn regeneration_keeps_the_site_upgrade_pair_with_its_chosen_leg() {
    let root = deepseek_root();

    let text = import_with_pair(&root, SITE_PAIR).unwrap();

    let blocks = blocks(&text);
    assert_eq!(
        blocks,
        ["request = \"deepseek-v4-flash\"\nsupply = \"deepseek-v4-flash-0731\"\nsupply_deployments = \
         [\"deepseek-v4-flash-0731-0\"]\n"],
        "the pair reaches the regenerated file unchanged: {text}"
    );
    let config = RuntimeConfig::load(&output).unwrap();
    let request = config.model_names["deepseek-v4-flash"];
    let ids: Vec<_> = config.model_upgrade_deployments[&request]
        .iter()
        .map(|index| config.deployments[index.0 as usize].id.to_string())
        .collect();
    assert_eq!(
        ids,
        ["deepseek-v4-flash-0731-0"],
        "only the chosen leg is supply"
    );
}

#[test]
fn a_pair_the_site_cannot_serve_is_rejected_not_dropped() {
    // The pair names a leg the regenerated file does not have. Dropping the
    // pair silently would route the request to whatever else serves the name.
    let root = deepseek_root();

    let missing_leg = SITE_PAIR.replace("deepseek-v4-flash-0731-0", "no-such-leg-0");
    let error = import_with_pair(&root, &missing_leg)
        .err()
        .expect("a pair naming a missing leg must fail the import");
    assert!(error.contains("model upgrade"), "{error}");

    let reversed = r#"
[[model_upgrades]]
request = "deepseek-v4-flash-0731"
supply = "deepseek-v4-flash"
"#;
    let error = import_with_pair(&root, reversed)
        .err()
        .expect("a reverse-direction pair must fail the import");
    assert!(error.contains("model upgrade"), "{error}");

    let other_family = r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "no-such-model-xyz"
"#;
    let error = import_with_pair(&root, other_family)
        .err()
        .expect("a pair naming a missing model must fail the import");
    assert!(error.contains("model upgrade"), "{error}");
}
