//! B1: an upgrade pair that opens a request name is inventory. Regeneration
//! must keep the request row as the legless shell the loader allows beside the
//! pair, so the name a buyer calls today keeps resolving after the cutover.
//!
//! The request model below carries one leg filed under another version, which
//! the import drops as an identity conflict. That is the recorded candidate's
//! shape in miniature: the name's own legs cannot serve it, and the pair is
//! its whole supply.

use llmux_config::{ConfigInventory, RuntimeConfig};
use llmux_import::ImportOptions;
use serde_json::{json, Value};
use std::fs;

const REQUEST: &str = "muse-spark-1.2";
const SUPPLY: &str = "muse-spark-1.3";
const SUPPLY_LEG: &str = "muse-13";

fn fixture() -> Value {
    json!({
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[{"id":"combo-id","name":"canonical","data":{"name":"canonical","models":["openai/test"]}}],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[]
    })
}

/// The site overlay: the request row with the leg the import drops, the supply
/// model with the leg the pair names, and the pair itself.
fn overlay(upstream: &str, supply_deployments: &str) -> String {
    format!(
        r#"
[[models]]
name = "{REQUEST}"
[[models.deployments]]
id = "muse-12"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{upstream}"
billing = "free"

[[models]]
name = "{SUPPLY}"
[[models.deployments]]
id = "{SUPPLY_LEG}"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{SUPPLY}"
billing = "free"

[[model_upgrades]]
request = "{REQUEST}"
supply = "{SUPPLY}"
{supply_deployments}
"#
    )
}

fn run(site: &str) -> Result<(String, Vec<String>, RuntimeConfig), String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(&path, site).unwrap();
    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            ..ImportOptions::default()
        },
    )?;
    // The import writes the key files beside the output, so the runtime loads
    // from the path, not from the text alone.
    let runtime = RuntimeConfig::load(&output).expect("the imported result loads");
    Ok((
        fs::read_to_string(&output).unwrap(),
        report.warnings,
        runtime,
    ))
}

fn model<'a>(
    inventory: &'a ConfigInventory,
    name: &str,
) -> Option<&'a llmux_config::ModelInventory> {
    inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() == name)
}

fn pair_kept(inventory: &ConfigInventory) -> bool {
    inventory
        .model_upgrades
        .iter()
        .any(|pair| pair.request == REQUEST && pair.supply == SUPPLY)
}

#[test]
fn a_pair_opened_request_survives_its_own_legs_leaving() {
    let (text, warnings, runtime) = run(&overlay(
        "muse-spark-1.3",
        &format!("supply_deployments = [\"{SUPPLY_LEG}\"]"),
    ))
    .unwrap();
    assert!(
        warnings.iter().any(|warning| warning
            .contains(&format!("model {REQUEST}: kept as a pair-opened shell"))
            && warning.contains(SUPPLY_LEG)),
        "the import must say which name it kept and which pair opens it: {warnings:?}"
    );

    let inventory = ConfigInventory::parse(&text).expect("the shell and the pair load");
    let request = model(&inventory, REQUEST).expect("the pair-opened request row is kept");
    assert!(
        request.deployments.is_empty(),
        "the row is the legless shell the loader allows, not a row with a leg: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair that opens it is kept: {text}"
    );
    let supply = model(&inventory, SUPPLY).expect("the supply model is carried");
    assert!(
        supply
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == SUPPLY_LEG),
        "the supply leg the pair opens is carried: {text}"
    );

    let request_index = runtime
        .model_names
        .get(REQUEST)
        .copied()
        .expect("the request name resolves");
    let opened: Vec<&str> = runtime
        .deployment_candidates(request_index)
        .map(|idx| runtime.deployments[idx.0 as usize].id.as_ref())
        .collect();
    assert_eq!(
        opened,
        [SUPPLY_LEG],
        "the preserved pair is the request name's routing candidate: {text}"
    );
}

#[test]
fn a_pair_without_its_supply_leg_is_still_skipped() {
    let site = overlay("muse-spark-1.3", "supply_deployments = [\"no-such-leg-0\"]");
    let (text, warnings, _runtime) = run(&site).expect("the import succeeds");

    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    assert!(
        model(&inventory, REQUEST).is_none(),
        "a name whose pair cannot open its supply leaves with the pair: {text}"
    );
    assert!(
        inventory.model_upgrades.is_empty(),
        "no pair survives without the leg it names: {text}"
    );
    assert!(
        warnings.iter().any(
            |warning| warning.contains(&format!("{REQUEST} -> {SUPPLY}"))
                && warning.contains("no-such-leg-0")
        ),
        "the skipped pair must name what the result lacks: {warnings:?}"
    );
}

#[test]
fn a_pair_whose_request_row_is_normal_is_untouched() {
    // The request leg is filed under its own name, so nothing drops it and the
    // shell rule never applies.
    let (text, warnings, _runtime) = run(&overlay(
        REQUEST,
        &format!("supply_deployments = [\"{SUPPLY_LEG}\"]"),
    ))
    .unwrap();

    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the request row is kept");
    assert_eq!(
        request.deployments.len(),
        1,
        "a row with a live leg is not touched: {text}"
    );
    assert!(pair_kept(&inventory), "the pair is kept: {text}");
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("pair-opened shell")),
        "no shell was needed: {warnings:?}"
    );
}
