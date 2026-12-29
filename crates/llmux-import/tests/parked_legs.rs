//! A parked leg is reviewed data, not code: adding its `[[parked]]` entry
//! takes it out of the regenerated catalog, and deleting the entry puts it
//! back. These tests drive the released binary the way prune does, so the
//! rollback claim is proven on the same command the box runs, and they use a
//! one-model export so each assertion names a leg the catalog cannot confuse
//! with another.

use llmux_config::{parked_legs::ParkedLegs, ConfigInventory};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// One connection and one combo: the smallest export that still yields a
/// catalog the gateway loads, with exactly one leg on one credential.
const ONE_MODEL_EXPORT: &str = r#"{
  "providerConnections": [
    {"id": "one", "provider": "openai", "authType": "apikey", "apiKey": "synthetic-one-key", "priority": 0}
  ],
  "combos": [
    {"name": "one-model", "strategy": "priority", "models": ["openai/gpt-one"]}
  ],
  "apiKeys": [{"id": "client", "key": "synthetic-client-key", "isActive": true}]
}"#;

fn import(input: &Path, output: &Path, parked: Option<&Path>) -> Output {
    import_with_overlay(input, output, parked, None)
}

fn import_with_overlay(
    input: &Path,
    output: &Path,
    parked: Option<&Path>,
    overlay: Option<&Path>,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .arg("--input")
        .arg(input)
        .arg("--output")
        .arg(output);
    if let Some(parked) = parked {
        command.arg("--parked-legs").arg(parked);
    }
    if let Some(overlay) = overlay {
        command.arg("--overlay").arg(overlay);
    }
    command.output().unwrap()
}

fn accepted_with_overlay(
    input: &Path,
    output: &Path,
    parked: Option<&Path>,
    overlay: Option<&Path>,
) -> Output {
    let result = import_with_overlay(input, output, parked, overlay);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn accepted(input: &Path, output: &Path, parked: Option<&Path>) -> Output {
    accepted_with_overlay(input, output, parked, None)
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    path
}

fn parked_doc(entries: &[(&str, &str, &str, &str)]) -> String {
    let mut text = String::from("schema_version = 1\n");
    for (label, model, credential, upstream) in entries {
        text.push_str(&format!(
            "\n[[parked]]\ndeployment = \"{label}\"\nmodel = \"{model}\"\ncredential = \"{credential}\"\nupstream_model = \"{upstream}\"\nreason = \"regeneration_flips_billing_free_to_billed\"\nevidence_date = \"2026-12-28\"\n"
        ));
    }
    text
}

/// The served model and its only leg: name, id, credential, upstream model.
fn served_model(inventory: &ConfigInventory) -> (String, String, String, String) {
    let model = inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() != "*")
        .expect("the one-model export yields a served model");
    let deployment = model
        .deployments
        .first()
        .expect("the one-model export yields a served leg");
    (
        model.name.to_string(),
        deployment.id.to_string(),
        deployment
            .credential
            .as_ref()
            .expect("the one-model export serves this leg on a credential")
            .to_string(),
        deployment.upstream_model.to_string(),
    )
}

fn leg_count(inventory: &ConfigInventory) -> usize {
    inventory
        .models
        .iter()
        .map(|model| model.deployments.len())
        .sum()
}

fn model_named<'a>(
    inventory: &'a ConfigInventory,
    name: &str,
) -> Option<&'a llmux_config::ModelInventory> {
    inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() == name)
}

#[test]
fn a_parked_entry_takes_the_leg_out_and_deleting_it_puts_the_leg_back() {
    let dir = tempfile::tempdir().unwrap();
    let input = write(dir.path(), "export.json", ONE_MODEL_EXPORT);
    let plain = dir.path().join("plain.toml");
    accepted(&input, &plain, None);
    let (model, deployment, credential, upstream) =
        served_model(&ConfigInventory::load(&plain).unwrap());

    let parked_path = write(
        dir.path(),
        "parked-legs.toml",
        &parked_doc(&[(
            deployment.as_str(),
            model.as_str(),
            credential.as_str(),
            upstream.as_str(),
        )]),
    );
    let parked = dir.path().join("parked.toml");
    let output = accepted(&input, &parked, Some(&parked_path));
    let parked_inventory = ConfigInventory::load(&parked).unwrap();
    assert!(
        model_named(&parked_inventory, &model).is_none(),
        "the model did not leave with its only leg"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("parked legs: dropped 1 deployment(s) from the candidate"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The rollback: delete the entry, run the same command, the leg is back.
    write(dir.path(), "parked-legs.toml", "schema_version = 1\n");
    let restored = dir.path().join("restored.toml");
    accepted(&input, &restored, Some(&parked_path));
    let restored_inventory = ConfigInventory::load(&restored).unwrap();
    let restored_model = model_named(&restored_inventory, &model)
        .expect("the model is advertised again after the entry is deleted");
    assert!(
        restored_model
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == deployment),
        "the entry's removal did not put the leg back"
    );
}

#[test]
fn an_entry_that_names_no_served_supply_drops_nothing_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let input = write(dir.path(), "export.json", ONE_MODEL_EXPORT);
    let parked_path = write(
        dir.path(),
        "parked-legs.toml",
        &parked_doc(&[(
            "a-leg-that-does-not-exist-1",
            "no-such-model",
            "no-such-credential",
            "x",
        )]),
    );
    let plain = dir.path().join("plain.toml");
    accepted(&input, &plain, None);
    let before = ConfigInventory::load(&plain).unwrap();
    let served_legs = leg_count(&before);

    let output = dir.path().join("out.toml");
    let result = accepted(&input, &output, Some(&parked_path));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("parked legs: 1 listed leg(s) are not served under that model and credential in this export"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("parked legs: dropped"),
        "a typo must not drop supply: {stderr}"
    );
    let after = ConfigInventory::load(&output).unwrap();
    assert_eq!(
        leg_count(&after),
        served_legs,
        "the catalog the typo list wrote must serve every leg it served before"
    );
    let (model, ..) = served_model(&after);
    assert!(
        model_named(&after, &model).is_some(),
        "the served model stays advertised when the list names nothing it serves"
    );
}

#[test]
fn a_malformed_parked_file_stops_the_import_instead_of_parking_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let input = write(dir.path(), "export.json", ONE_MODEL_EXPORT);
    let parked_path = write(
        dir.path(),
        "parked-legs.toml",
        "schema_version = 1\n[[parked]]\ndeployment = \"mistral-x-1\"\n",
    );
    let output = dir.path().join("refused.toml");
    let result = import(&input, &output, Some(&parked_path));
    assert!(
        !result.status.success(),
        "a malformed list was read as empty"
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("model"), "{stderr}");
    assert!(!output.exists(), "a refused import wrote a catalog");
}

#[test]
fn two_entries_for_one_supply_stop_the_import() {
    let dir = tempfile::tempdir().unwrap();
    let input = write(dir.path(), "export.json", ONE_MODEL_EXPORT);
    let parked_path = write(
        dir.path(),
        "parked-legs.toml",
        &parked_doc(&[("a-label", "m", "c", "u"), ("b-label", "m", "c", "u")]),
    );
    let output = dir.path().join("refused.toml");
    let result = import(&input, &output, Some(&parked_path));
    assert!(!result.status.success(), "two entries claimed one supply");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("own each supply"), "{stderr}");
    assert!(!output.exists(), "a refused import wrote a catalog");
}

/// The reviewed list the release ships: every entry must be readable, name one
/// supply, and match a leg this file can build. Tying the test to the shipped
/// file keeps the evidence and the list from drifting apart.
const DEPLOY_PARKED: &str = include_str!("../../../deploy/parked-legs.toml");

/// One export carrying every parked supply the export can build, plus one model
/// that stays served so the candidate is not an empty catalog. An export
/// derives each credential from the connection id, so it can only carry a
/// credential named `upstream-{connection}`; a parked entry on a hand-named
/// site credential reaches the candidate through the overlay instead.
fn export_of_the_parked_list(legs: &ParkedLegs) -> String {
    let mut connections: Vec<String> = Vec::new();
    let mut combos = Vec::new();
    for (_, entry) in legs.entries() {
        let Some(connection) = entry.credential.strip_prefix("upstream-") else {
            continue;
        };
        let connection = connection.to_owned();
        if !connections.contains(&connection) {
            connections.push(connection.clone());
        }
        // An entry that names the upstream it parks must be offered the leg
        // carrying that upstream, or the export would build a supply the entry
        // does not cover and the drop count would read one short.
        let upstream = entry.upstream_model.as_deref().unwrap_or("leg");
        combos.push(json!({
            "name": entry.model,
            "strategy": "priority",
            "models": [{
                "kind": "model",
                "providerId": "openai",
                "model": upstream,
                "connectionId": connection
            }]
        }));
    }
    combos.push(json!({
        "name": "keep-model",
        "strategy": "priority",
        "models": [{
            "kind": "model",
            "providerId": "openai",
            "model": "keep",
            "connectionId": "keep"
        }]
    }));
    connections.push("keep".to_owned());
    let provider_connections: Vec<_> = connections
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-key",
                "priority": 0
            })
        })
        .collect();
    json!({
        "providerConnections": provider_connections,
        "combos": combos,
        "apiKeys": [{"id": "client", "key": "synthetic-client-key", "isActive": true}]
    })
    .to_string()
}

/// The overlay a regeneration merges before the drop carries the parked
/// supplies the export cannot build: a site credential (`freemodel`) is named
/// by hand in site.toml, not derived from a connection id, so its legs reach
/// the candidate through `--overlay` exactly as they do on the box.
fn overlay_of_the_parked_list(legs: &ParkedLegs, dir: &Path) -> Option<PathBuf> {
    let mut text = String::new();
    let mut credentials: Vec<&str> = Vec::new();
    for (_, entry) in legs.entries() {
        if entry.credential.starts_with("upstream-") {
            continue;
        }
        if !credentials.contains(&entry.credential.as_str()) {
            credentials.push(entry.credential.as_str());
        }
        text.push_str(&format!(
            "\n[[models]]\nname = \"{}\"\n\n[[models.deployments]]\nid = \"{}\"\ncredential = \"{}\"\nbase_url = \"https://site.example/v1\"\nbilling = \"free\"\nupstream_model = \"{}\"\n",
            entry.model,
            entry.deployment,
            entry.credential,
            entry.upstream_model.as_deref().unwrap_or(&entry.model)
        ));
    }
    if credentials.is_empty() {
        return None;
    }
    for (index, credential) in credentials.iter().enumerate() {
        let key = dir.join(format!("overlay-{index}.key"));
        fs::write(&key, "synthetic-overlay-key").unwrap();
        text.push_str(&format!(
            "\n[[credentials]]\nid = \"{credential}\"\nkind = \"api_key\"\nprovider = \"openai_compat\"\nkey = \"file:{}\"\n",
            key.display()
        ));
    }
    Some(write(dir, "overlay.toml", &text))
}

/// The reviewed list parks 74 supplies, the import drops all 74 from the
/// candidate, and deleting every entry carries all 74 back. This is the
/// rollback claim on the shipped file rather than a hand-written fixture.
#[test]
fn the_shipped_parked_list_leaves_the_candidate_and_comes_back_when_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let legs = ParkedLegs::parse(DEPLOY_PARKED, "deploy/parked-legs.toml")
        .expect("the shipped parked list must be readable");
    let reviewed = legs.len();
    // 72 reviewed on 2026-12-28, plus the two free lanes parked on 2026-12-29
    // (apinex-free-deepseek-v4-pro-0813, orcarouter-free-tencent-hy3). The pin
    // is here so an edit to the shipped list has to be looked at.
    assert_eq!(reviewed, 74, "the reviewed list parks 74 supplies");
    let mut models: Vec<&str> = legs
        .entries()
        .map(|(_, entry)| entry.model.as_str())
        .collect();
    models.sort_unstable();
    models.dedup();
    assert_eq!(
        models.len(),
        reviewed,
        "each parked entry must name its own model"
    );
    for (_, entry) in legs.entries() {
        // The reason names the supply fact that stopped: a billing class, a
        // success history, or the free lane disappearing with it.
        assert!(
            entry.reason.contains("billing")
                || entry.reason.contains("success")
                || entry.reason.contains("free"),
            "{} must record why it is parked: {}",
            entry.deployment,
            entry.reason
        );
        // The first review fixed 2026-12-28; a later review appends its own
        // day, never a date before the list existed.
        assert!(
            entry.evidence_date.as_str() >= "2026-12-28",
            "{} must not pre-date the reviewed list: {}",
            entry.deployment,
            entry.evidence_date
        );
    }

    let input = write(dir.path(), "export.json", &export_of_the_parked_list(&legs));
    let overlay = overlay_of_the_parked_list(&legs, dir.path());
    let list_path = write(dir.path(), "parked-legs.toml", DEPLOY_PARKED);

    let parked = dir.path().join("parked.toml");
    let output = accepted_with_overlay(&input, &parked, Some(&list_path), overlay.as_deref());
    let parked_inventory = ConfigInventory::load(&parked).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let dropped_all = format!("parked legs: dropped {reviewed} deployment(s)");
    assert!(stderr.contains(&dropped_all), "{}", stderr);
    for (_, entry) in legs.entries() {
        assert!(
            model_named(&parked_inventory, &entry.model).is_none(),
            "{} stayed in the candidate",
            entry.model
        );
    }
    assert!(
        model_named(&parked_inventory, "keep-model").is_some(),
        "the surviving model left with the parked ones"
    );

    // The rollback is the deletion of the entries and nothing else.
    write(dir.path(), "parked-legs.toml", "schema_version = 1\n");
    let restored = dir.path().join("restored.toml");
    accepted_with_overlay(&input, &restored, Some(&list_path), overlay.as_deref());
    let restored_inventory = ConfigInventory::load(&restored).unwrap();
    for (_, entry) in legs.entries() {
        assert!(
            model_named(&restored_inventory, &entry.model).is_some(),
            "{} did not come back",
            entry.model
        );
    }
}
