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
const SUPPLY_B: &str = "muse-spark-1.4";
const SUPPLY_B_LEG: &str = "muse-14";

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

/// The credential every leg in the parking fixtures draws on: the import names
/// a provider connection `upstream-<id>`, and a parked entry is keyed by that
/// credential, so these legs cannot be anonymous.
const CREDENTIAL: &str = "upstream-keyed";

/// The same two-model overlay with legs on a real credential: one leg of the
/// request model the parked list takes, and one supply leg the pair names.
/// `supply_upstream` decides whether the identity cleanup also takes that leg:
/// a leg filed under another version is dropped, and with it the pair.
fn credentialed_overlay(supply_upstream: &str) -> String {
    format!(
        r#"
[[models]]
name = "{REQUEST}"
aliases = ["{REQUEST}-alias"]

[[models.deployments]]
id = "muse-12"
credential = "{CREDENTIAL}"
base_url = "https://example.com/v1"
upstream_model = "{REQUEST}"
billing = "free"

[[models]]
name = "{SUPPLY}"

[[models.deployments]]
id = "{SUPPLY_LEG}"
credential = "{CREDENTIAL}"
base_url = "https://example.com/v1"
upstream_model = "{supply_upstream}"
billing = "free"

[[model_upgrades]]
request = "{REQUEST}"
supply = "{SUPPLY}"
supply_deployments = ["{SUPPLY_LEG}"]
"#
    )
}

/// The reviewed entry that parks the request model's only leg.
fn parked_document() -> String {
    format!(
        r#"
schema_version = 1

[[parked]]
deployment = "muse-12"
model = "{REQUEST}"
credential = "{CREDENTIAL}"
upstream_model = "{REQUEST}"
reason = "the free lane stopped answering and was parked on 2026-12-29"
evidence_date = "2026-12-29"
"#
    )
}

fn run_parked(site: &str, parked: &str) -> Result<(String, Vec<String>, RuntimeConfig), String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(&path, site).unwrap();
    let parked_path = dir.path().join("parked-legs.toml");
    fs::write(&parked_path, parked).unwrap();
    let output = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            parked_legs: Some(&parked_path),
            ..ImportOptions::default()
        },
    )?;
    let runtime = RuntimeConfig::load(&output).expect("the imported result loads");
    Ok((
        fs::read_to_string(&output).unwrap(),
        report.warnings,
        runtime,
    ))
}

/// A shell kept while its pair still opened, whose supply leg the identity
/// cleanup takes right after: the row outlived its pair, and the result is no
/// configuration the loader accepts (a model needs a leg or an explicit pair).
/// The shell decision must read the pairs as they stand after every leg drop,
/// so the row leaves with the pair instead of failing the whole regeneration.
#[test]
fn a_shell_whose_pair_lost_its_supply_leg_leaves_with_the_pair() {
    // The supply leg is filed under another version, so the identity cleanup
    // drops it after the parked list took the request row's only leg.
    let (text, warnings, _runtime) =
        run_parked(&credentialed_overlay("muse-spark-1.5"), &parked_document())
            .expect("a shell with no pair must not fail the regeneration");
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    assert!(
        model(&inventory, REQUEST).is_none(),
        "a row no pair opens leaves instead of staying as an orphan shell: {text}"
    );
    assert!(
        inventory.model_upgrades.is_empty(),
        "the pair left with the supply leg it named: {text}"
    );
    assert!(
        warnings.iter().any(
            |warning| warning.contains(&format!("{REQUEST} -> {SUPPLY}"))
                && warning.contains("no leg")
        ),
        "the skipped pair must name the leg the result lacks: {warnings:?}"
    );
}

/// Control: the same parked row, but the pair's supply leg still states the
/// supply model it is filed under, so the pair opens the name after every drop
/// and the row stays as the shell beside it.
#[test]
fn a_parked_request_name_whose_pair_still_opens_stays_a_shell() {
    let (text, warnings, runtime) = run_parked(&credentialed_overlay(SUPPLY), &parked_document())
        .expect("the parked leg and the shell are both accepted");
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the pair-opened request row is kept");
    assert!(
        request.deployments.is_empty(),
        "the parked last leg leaves the row the legless shell the loader allows: {text}"
    );
    assert!(
        request
            .aliases
            .iter()
            .any(|alias| alias.as_ref() == "muse-spark-1.2-alias"),
        "the shell keeps its aliases: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair that opens it stays: {text}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("pair-opened shell")),
        "the kept shell is reported: {warnings:?}"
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
        "the pair's supply leg still answers the name: {text}"
    );
}

/// The same two models without the request row: the pair is the only statement
/// of the name, as in an export that stopped carrying the model.
fn supply_only_overlay(supply_deployments: &str) -> String {
    format!(
        r#"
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

/// Devin finding 1: the export and the overlay both omit the request row, and
/// the pair is the only thing that answers the name. The pair's supply model and
/// named leg survive, so the name is inventory: the import must add the legless
/// row the loader allows beside it instead of dropping the pair with the name.
#[test]
fn a_pair_opened_request_missing_from_the_export_is_added_as_a_shell() {
    let site = supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]"));
    let (text, warnings, runtime) = run(&site).expect("the import succeeds");

    let inventory = ConfigInventory::parse(&text).expect("the added shell and the pair load");
    let request = model(&inventory, REQUEST).expect("the pair's request name keeps a row");
    assert!(
        request.deployments.is_empty(),
        "the added row is the legless shell the loader allows, not a row with a leg: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair that opens the name stays: {text}"
    );
    assert!(
        warnings.iter().any(|warning| warning
            .contains(&format!("model {REQUEST}: no row in the export"))
            && warning.contains(SUPPLY_LEG)),
        "the import must say which name it added and which pair opens it: {warnings:?}"
    );
    let request_index = runtime
        .model_names
        .get(REQUEST)
        .copied()
        .expect("the added name resolves");
    let opened: Vec<&str> = runtime
        .deployment_candidates(request_index)
        .map(|idx| runtime.deployments[idx.0 as usize].id.as_ref())
        .collect();
    assert_eq!(
        opened,
        [SUPPLY_LEG],
        "the pair's supply leg answers the added name: {text}"
    );
}

/// The credential the trusted copy's last free route draws on, kept apart from
/// the one the parked list names.
const TRUSTED_CREDENTIAL: &str = "trusted-free";
const TRUSTED_LEG: &str = "trusted-free-0";

/// The served copy before the deploy: the same request name, answering through
/// an unparked free route on its own credential. Regeneration must not lose it
/// while parking one leg of the row.
fn trusted_copy() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "{REQUEST}"

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "{REQUEST}"
base_url = "https://free.example/v1"
billing = "free"
"#
    )
}

/// Devin finding 2: parking takes the request row's own leg, but the served
/// copy carried an unparked trusted free route for the same name. Telling the
/// restore that every emptied name is dead skipped it, so a shell with no free
/// route went to the post-patch verification, which refuses the deploy.
#[test]
fn a_parked_pair_opened_name_keeps_its_unparked_trusted_free_route() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(&path, credentialed_overlay(SUPPLY)).unwrap();
    let parked_path = dir.path().join("parked-legs.toml");
    fs::write(&parked_path, parked_document()).unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, trusted_copy()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            parked_legs: Some(&parked_path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the parked leg and the restored free route are both accepted");

    let text = fs::read_to_string(&output).unwrap();
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the request row is kept");
    assert!(
        request
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == TRUSTED_LEG),
        "the unparked trusted free route comes back to the row parking emptied: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair that opens the name stays: {text}"
    );
    // The check the prune runs on the patched candidate, which refused the
    // shell: with the route restored the deployment is admitted.
    llmux_import::verify_trusted_config(
        &output,
        &trusted_path,
        &dir.path().join("secrets"),
        Some(&parked_path),
        None,
        None,
    )
    .expect("the patched candidate keeps the trusted free route");
}

/// The streaming flag the result states for `name`: a row that says nothing
/// takes the loader's default, which is streaming.
fn streams(text: &str, name: &str) -> bool {
    let document = toml::from_str::<toml::Value>(text).expect("the result is TOML");
    document["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find(|model| model["name"].as_str() == Some(name))
        })
        .and_then(|model| model["capabilities"]["stream"].as_bool())
        .unwrap_or(true)
}

/// The supply-only overlay with a supply model that does not stream: the pair
/// the slot served, carried by an export that no longer streams it.
fn nonstreaming_supply_only_overlay(supply_deployments: &str) -> String {
    supply_only_overlay(supply_deployments).replace(
        &format!("name = \"{SUPPLY}\"\n"),
        &format!("name = \"{SUPPLY}\"\ncapabilities = {{ stream = false }}\n"),
    )
}

/// The served copy's request row when the slot never streamed it, on a billed
/// leg the free-route restore does not take: the capability has to survive into
/// the shell because the row itself is synthesized.
fn nonstreaming_trusted_copy() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "{REQUEST}"
capabilities = {{ stream = false }}

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "{REQUEST}"
base_url = "https://paid.example/v1"
billing = "billed"
"#
    )
}

/// Devin finding 5: the pair-opened name is missing from both import inputs and
/// the served copy still has an unparked free route for it. `merge_routes`
/// aborts on a row it finds without a deployments array, so inserting the shell
/// before the restore stopped regeneration instead of writing the route. The
/// restore must state the row first; the shell is only for a name it leaves
/// unstated.
#[test]
fn a_trusted_free_route_still_fills_the_name_a_pair_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]")),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, trusted_copy()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the served copy states the row the pair opens");

    let text = fs::read_to_string(&output).unwrap();
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the served copy's row is kept");
    assert!(
        request
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == TRUSTED_LEG),
        "the served free route fills the name the pair opens: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair that opens the name stays: {text}"
    );
}

/// Devin finding 6: the served copy never streamed the request. A shell built
/// from the name alone takes the loader's streaming default, and the pair
/// validation then refuses the nonstreaming supply the slot served.
#[test]
fn the_shell_keeps_the_nonstreaming_capability_of_the_served_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        nonstreaming_supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]")),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, nonstreaming_trusted_copy()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("a nonstreaming pair that served the slot regenerates");

    let text = fs::read_to_string(&output).unwrap();
    assert!(
        !streams(&text, REQUEST),
        "the shell keeps the served copy's capability, not the loader default: {text}"
    );
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    assert!(
        pair_kept(&inventory),
        "the pair that opens the name stays: {text}"
    );
}

/// Devin finding 6, without a served copy: nothing states the request's
/// capabilities, so the shell takes them from the supply the pair opens. A
/// nonstreaming supply cannot carry a streaming request.
#[test]
fn a_shell_without_a_served_row_derives_streaming_from_its_supply() {
    let site =
        nonstreaming_supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]"));
    let (text, _warnings, _runtime) = run(&site).expect("the nonstreaming pair regenerates");

    assert!(
        !streams(&text, REQUEST),
        "the shell derives the capability from the supply it opens: {text}"
    );
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    assert!(
        model(&inventory, REQUEST).is_some(),
        "the pair-opened name is kept: {text}"
    );
}

/// The served copy's other model answers to the pair-opened spelling as an
/// alias, on a free route the restore brings back. Devin finding 1's example:
/// the exported model is gone, the overlay declares only the pair, and the
/// trusted copy still owns the spelling.
fn alias_owner_copy() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "muse-spark-1.1"
aliases = ["{REQUEST}"]

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "muse-spark-1.1"
base_url = "https://free.example/v1"
billing = "free"
"#
    )
}

/// Devin finding 1: restored alias ownership of the pair-opened spelling. The
/// loader refuses a pair whose request is an alias, and the site's declared pair
/// is the name's only statement, so the canonical spelling wins and the restored
/// alias yields: the served owner keeps its row and its free route, and the pair
/// keeps a legless canonical row instead of the two competing spellings.
#[test]
fn a_restored_alias_yields_the_spelling_a_declared_pair_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]")),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, alias_owner_copy()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the restored alias yields instead of colliding with the pair");

    let text = fs::read_to_string(&output).unwrap();
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the pair keeps a canonical row");
    assert!(
        request.deployments.is_empty(),
        "the canonical row is the legless shell, not a second route: {text}"
    );
    let owner = model(&inventory, "muse-spark-1.1").expect("the restored owner keeps its row");
    assert!(
        owner
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == TRUSTED_LEG),
        "the restored owner keeps the free route the restore brought back: {text}"
    );
    assert!(
        !owner.aliases.iter().any(|alias| alias.as_ref() == REQUEST),
        "the owner yields the spelling the declared pair opens: {text}"
    );
    assert!(
        pair_kept(&inventory),
        "the pair still opens the name: {text}"
    );
}

/// The served copy's request row, carried only as an alias holder: no leg, one
/// alias the operator excluded and one it did not.
fn aliased_trusted_copy() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "{REQUEST}"
aliases = ["muse-latest", "{REQUEST}-curated"]

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "{REQUEST}"
base_url = "https://paid.example/v1"
billing = "billed"
"#
    )
}

/// Devin finding 7: an alias the operator excluded must not come back on a
/// row the import synthesizes. The final alias cleanup only runs when a model
/// was removed, so the shell has to filter its copied aliases itself.
#[test]
fn an_excluded_spelling_does_not_return_on_the_added_shell() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        supply_only_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]")),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, aliased_trusted_copy()).unwrap();
    let excluded = dir.path().join("excluded.json");
    fs::write(&excluded, r#"["muse-latest"]"#).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            exclude_models: Some(&excluded),
            ..ImportOptions::default()
        },
    )
    .expect("the shell and the pair regenerate");

    let text = fs::read_to_string(&output).unwrap();
    let inventory = ConfigInventory::parse(&text).expect("the result loads");
    let request = model(&inventory, REQUEST).expect("the pair keeps its shell");
    assert!(
        !request
            .aliases
            .iter()
            .any(|alias| alias.as_ref() == "muse-latest"),
        "the excluded spelling stays out of the added shell: {text}"
    );
    assert!(
        request
            .aliases
            .iter()
            .any(|alias| alias.as_ref() == "muse-spark-1.2-curated"),
        "the aliases the operator kept stay: {text}"
    );
}

/// One active client key for the buyer the owner row restricts, one for everyone
/// else: the pair's supply allows both.
fn two_key_fixture() -> Value {
    json!({
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-buyer-key"},{"key":"synthetic-other-key"}],
        "combos":[{"id":"combo-id","name":"canonical","data":{"name":"canonical","models":["openai/test"]}}],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[]
    })
}

/// The owner row with the buyer-only restriction on the spelling it leases to
/// the pair, and a free route so the restore states it.
const BUYER_KEY: &str = "env:LLMUX_TEST_BUYER_KEY";

fn restricted_alias_owner() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "muse-spark-1.1"
aliases = ["{REQUEST}"]
allowed_keys = ["{BUYER_KEY}"]

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "muse-spark-1.1"
base_url = "https://free.example/v1"
billing = "free"
"#
    )
}

/// The overlay: the supply row allowing both client keys the import emits, and
/// the pair that leases the restricted spelling.
fn two_key_overlay(supply_deployments: &str) -> String {
    format!(
        r#"
[[models]]
name = "{SUPPLY}"
allowed_keys = ["{{key0}}", "{{key1}}"]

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

/// Devin finding 8 (security): a pair that claims a restricted spelling must not
/// hand it to the supply's wider key set. The shell states the intersection of
/// the supply's keys and the owner's, so a gateway key that was denied stays
/// denied.
#[test]
fn a_reassigned_spelling_keeps_the_key_restriction_the_owner_had() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LLMUX_TEST_BUYER_KEY", "synthetic-buyer-key");
    let key1 = format!("file:{}/secrets/client-1", dir.path().display());
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        two_key_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]"))
            .replace("{key0}", BUYER_KEY)
            .replace("{key1}", &key1),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, restricted_alias_owner()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &two_key_fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the restricted spelling and the pair regenerate");

    let text = fs::read_to_string(&output).unwrap();
    let document = toml::from_str::<toml::Value>(&text).expect("the result is TOML");
    let shell = document["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find(|model| model["name"].as_str() == Some(REQUEST))
        })
        .expect("the pair-opened name keeps a row");
    let allowed: Vec<&str> = shell["allowed_keys"]
        .as_array()
        .map(|keys| keys.iter().filter_map(|key| key.as_str()).collect())
        .unwrap_or_default();
    assert_eq!(
        allowed,
        [BUYER_KEY],
        "the reassigned spelling keeps the owner's key restriction, not the supply's: {text}"
    );
}

/// The gateway key an `allowed_keys` reference resolves to, so a test can assert
/// what a client may actually call rather than which spelling the row used.
fn resolves(reference: &str) -> String {
    if let Some(name) = reference.strip_prefix("env:") {
        return std::env::var(name).unwrap_or_default();
    }
    if let Some(path) = reference.strip_prefix("file:") {
        return fs::read_to_string(path)
            .unwrap_or_default()
            .trim_end_matches(['\r', '\n'])
            .to_owned();
    }
    reference.to_owned()
}

/// The keys the row named `name` allows, by the values they resolve to.
fn allowed_values(text: &str, name: &str) -> Vec<String> {
    let document = toml::from_str::<toml::Value>(text).expect("the result is TOML");
    let row = document["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find(|model| model["name"].as_str() == Some(name))
        })
        .expect("the row is in the result");
    row["allowed_keys"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .filter_map(|key| key.as_str())
                .map(resolves)
                .collect()
        })
        .unwrap_or_default()
}

const OTHER_KEY: &str = "env:LLMUX_TEST_OTHER_KEY";

/// The alias holder allowing both client keys, one by environment reference and
/// one by the value the supply states through a file reference.
fn both_key_alias_owner() -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{BUYER_KEY}", "{OTHER_KEY}"]

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "muse-spark-1.1"
aliases = ["{REQUEST}"]
allowed_keys = ["{BUYER_KEY}", "{OTHER_KEY}"]

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "muse-spark-1.1"
base_url = "https://free.example/v1"
billing = "free"
"#
    )
}

/// Devin finding 9: the shell's key set is compared by the gateway key each
/// reference resolves to, because the loader compares resolved values. The same
/// key stated as `env:NAME` by one row and as `file:PATH` by the other is one
/// key, and dropping it denied a client that both rows allowed.
#[test]
fn a_key_both_rows_allow_under_different_references_stays_allowed() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LLMUX_TEST_BUYER_KEY", "synthetic-buyer-key");
    std::env::set_var("LLMUX_TEST_OTHER_KEY", "synthetic-other-key");
    let other_file = format!("file:{}/secrets/client-1", dir.path().display());
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        two_key_overlay(&format!("supply_deployments = [\"{SUPPLY_LEG}\"]"))
            .replace("{key0}", BUYER_KEY)
            .replace("{key1}", &other_file),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, both_key_alias_owner()).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &two_key_fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the pair and the shared keys regenerate");

    let text = fs::read_to_string(&output).unwrap();
    let mut allowed = allowed_values(&text, REQUEST);
    allowed.sort();
    assert_eq!(
        allowed,
        ["synthetic-buyer-key", "synthetic-other-key"],
        "both keys the holder allowed stay allowed however they are referenced: {text}"
    );
}

/// Two supply models opening the same request name, each restricted to a different
/// client key: the request row cannot honour both restrictions at once.
fn disjoint_supplies_overlay() -> String {
    format!(
        r#"
[[models]]
name = "{SUPPLY}"
allowed_keys = ["{{buyer}}"]
[[models.deployments]]
id = "{SUPPLY_LEG}"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{SUPPLY}"
billing = "free"

[[models]]
name = "{SUPPLY_B}"
allowed_keys = ["{{other}}"]
[[models.deployments]]
id = "{SUPPLY_B_LEG}"
auth = "none"
provider = "openai_compat"
base_url = "https://example.example/v1"
upstream_model = "{SUPPLY_B}"
billing = "free"

[[model_upgrades]]
request = "{REQUEST}"
supply = "{SUPPLY}"
supply_deployments = ["{SUPPLY_LEG}"]

[[model_upgrades]]
request = "{REQUEST}"
supply = "{SUPPLY_B}"
supply_deployments = ["{SUPPLY_B_LEG}"]
"#
    )
}

/// Devin finding 10 (security): two restrictions that allow no key in common
/// cannot both be honoured on one request row. The old import wrote the row
/// with no `allowed_keys` at all, which admits every client key, so a supply's
/// restriction silently disappeared. The import now stops instead of choosing.
#[test]
fn a_request_row_the_supplies_restrict_differently_stops_the_import() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LLMUX_TEST_BUYER_KEY", "synthetic-buyer-key");
    std::env::set_var("LLMUX_TEST_OTHER_KEY", "synthetic-other-key");
    let other_file = format!("file:{}/secrets/client-1", dir.path().display());
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        disjoint_supplies_overlay()
            .replace("{buyer}", BUYER_KEY)
            .replace("{other}", &other_file),
    )
    .unwrap();
    let output = dir.path().join("out.toml");
    let error = llmux_import::import_with_options(
        &two_key_fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            ..ImportOptions::default()
        },
    )
    .err()
    .expect("the import refuses a request whose supplies allow disjoint keys");

    assert!(
        error.contains(REQUEST) && error.contains("key sets they do not share"),
        "the refusal names the spelling and the reason: {error}"
    );
    assert!(
        !output.exists(),
        "the import writes no candidate when it stops: {error}"
    );
}

/// Devin finding 11 (security): the refusal must not print a stated
/// `allowed_keys` entry. Valid configuration states keys by reference, so this
/// checks the reference names too: the refusal names the model and the reason,
/// never the key material or the reference that locates it.
fn single_key_overlay(key: &str, supply_deployments: &str) -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["{key}", "{BUYER_KEY}"]

[[models]]
name = "{SUPPLY}"
allowed_keys = ["{key}"]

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

/// A TOML list of quoted references.
fn quoted(references: &[&str]) -> String {
    let mut text = String::from("[");
    for (index, reference) in references.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        text.push('"');
        text.push_str(reference);
        text.push('"');
    }
    text.push(']');
    text
}

/// The owner row whose restriction on the leased spelling shares no key with
/// the supply the shell copies. Its own `client_keys` admit the key it states,
/// which the loader requires of every row.
fn disjoint_alias_owner(key: &str) -> String {
    let client_keys = quoted(&[BUYER_KEY, key]);
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = {client_keys}

[[credentials]]
id = "{TRUSTED_CREDENTIAL}"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREE_KEY"

[[models]]
name = "muse-spark-1.1"
aliases = ["{REQUEST}"]
allowed_keys = ["{key}"]

[[models.deployments]]
id = "{TRUSTED_LEG}"
credential = "{TRUSTED_CREDENTIAL}"
upstream_model = "muse-spark-1.1"
base_url = "https://free.example/v1"
billing = "free"
"#
    )
}

fn disjoint_shell_error(supply_key: &str, owner_key: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LLMUX_TEST_BUYER_KEY", "synthetic-buyer-key");
    std::env::set_var("LLMUX_TEST_SUPPLY_KEY", "synthetic-supply-key");
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        single_key_overlay(
            supply_key,
            &format!("supply_deployments = [\"{SUPPLY_LEG}\"]"),
        ),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, disjoint_alias_owner(owner_key)).unwrap();
    let output = dir.path().join("out.toml");
    let error = llmux_import::import_with_options(
        &two_key_fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .err()
    .expect("the import stops when the two restrictions share no key");
    assert!(!output.exists(), "no candidate is written: {error}");
    error
}

const SUPPLY_KEY: &str = "env:LLMUX_TEST_SUPPLY_KEY";

#[test]
fn a_stated_gateway_key_never_reaches_the_import_error() {
    let error = disjoint_shell_error(SUPPLY_KEY, BUYER_KEY);
    assert!(
        error.contains(REQUEST),
        "the refusal still names the spelling: {error}"
    );
    assert!(
        !error.contains("LLMUX_TEST_SUPPLY_KEY")
            && !error.contains("LLMUX_TEST_BUYER_KEY")
            && !error.contains("synthetic-"),
        "the refusal prints neither stated reference nor the key it names: {error}"
    );
}

#[test]
fn an_unreadable_reference_is_reported_as_unproven_not_as_disjoint() {
    std::env::remove_var("LLMUX_TEST_OFFLINE_SUPPLY_KEY");
    std::env::remove_var("LLMUX_TEST_OFFLINE_OWNER_KEY");
    let error = disjoint_shell_error(
        "env:LLMUX_TEST_OFFLINE_SUPPLY_KEY",
        "env:LLMUX_TEST_OFFLINE_OWNER_KEY",
    );
    assert!(
        error.contains("cannot prove"),
        "the refusal states that this host could not prove a shared key: {error}"
    );
    assert!(
        !error.contains("no key in common"),
        "an unreadable reference is not reported as a confirmed mismatch: {error}"
    );
    assert!(
        !error.contains("LLMUX_TEST_OFFLINE"),
        "the refusal prints no reference: {error}"
    );
}

/// Devin finding 12, control: two rows naming the same unreadable reference
/// name the same gateway key, because the name is what identifies it. Refusing
/// this pair would drop a key both rows really allow.
#[test]
fn two_rows_naming_the_same_unreadable_reference_still_share_it() {
    const SHARED: &str = "env:LLMUX_TEST_OFFLINE_SHARED_KEY";
    std::env::remove_var("LLMUX_TEST_OFFLINE_SHARED_KEY");
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("LLMUX_TEST_BUYER_KEY", "synthetic-buyer-key");
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        single_key_overlay(SHARED, &format!("supply_deployments = [\"{SUPPLY_LEG}\"]")),
    )
    .unwrap();
    let trusted_path = dir.path().join("trusted.toml");
    fs::write(&trusted_path, disjoint_alias_owner(SHARED)).unwrap();
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &two_key_fixture().to_string(),
        &output,
        None,
        &ImportOptions {
            overlay: Some(&path),
            trusted_config: Some(&trusted_path),
            ..ImportOptions::default()
        },
    )
    .expect("the shared reference regenerates");

    let text = fs::read_to_string(&output).unwrap();
    let shell = toml::from_str::<toml::Value>(&text).expect("the result is TOML");
    let shell = shell["models"]
        .as_array()
        .and_then(|models| {
            models
                .iter()
                .find(|model| model["name"].as_str() == Some(REQUEST))
        })
        .expect("the pair-opened name keeps a row");
    let allowed: Vec<&str> = shell["allowed_keys"]
        .as_array()
        .map(|keys| keys.iter().filter_map(|key| key.as_str()).collect())
        .unwrap_or_default();
    assert_eq!(
        allowed,
        [SHARED],
        "the shell states the shared reference: {text}"
    );
}
