//! A credential the site retires as a whole is reviewed data, not code: one
//! `[[retire]]` entry names it, and the trusted-config regeneration guard must
//! not resurrect the free routes and the credential row the input no longer
//! carries under it. These tests drive the released binary the way prune does,
//! so the claim is proven on the same command the box runs: the import reads
//! `--retire-credentials` and `--verify-trusted` reads it too.

use llmux_config::ConfigInventory;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const DB_FIXTURE: &str = include_str!("fixtures/db-dump.json");

/// The retired credential's free route lives only in the trusted config: this
/// export carries no leg for the model at all, so the restore stage is the one
/// that would bring it back.
const TRUSTED: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0
"#;

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path
}

fn declaration(credential: &str) -> String {
    format!(
        "schema_version = 1\n\n[[retire]]\ncredential = \"{credential}\"\n\
         reason = \"site_retires_the_whole_supply\"\nevidence_date = \"2026-12-29\"\n"
    )
}

fn run_import(dir: &Path, trusted: &Path, output: &Path, extra: &[PathBuf]) -> Output {
    let input = write(dir, "export.json", DB_FIXTURE);
    let mut command = Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .arg("--input")
        .arg(input)
        .arg("--output")
        .arg(output)
        .arg("--secrets-dir")
        .arg(dir.join("secrets"))
        .arg("--trusted-config")
        .arg(trusted);
    for arg in extra {
        command.arg(arg);
    }
    command.output().unwrap()
}

fn run_verify(dir: &Path, trusted: &Path, config: &Path, extra: &[PathBuf]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .arg("--verify-trusted")
        .arg(config)
        .arg("--trusted-config")
        .arg(trusted)
        .arg("--secrets-dir")
        .arg(dir.join("secrets"));
    for arg in extra {
        command.arg(arg);
    }
    command.output().unwrap()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn retired_args(declaration: &Path) -> Vec<PathBuf> {
    vec![
        PathBuf::from("--retire-credentials"),
        declaration.to_path_buf(),
    ]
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

fn route_ids(inventory: &ConfigInventory) -> Vec<String> {
    inventory
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .map(|deployment| deployment.id.to_string())
        .collect()
}

fn serves_credential(inventory: &ConfigInventory, id: &str) -> bool {
    inventory.credentials.keys().any(|name| name.as_ref() == id)
}

/// A route the declaration names is absent on purpose: the guard must not
/// restore it, and the credential row it draws on must not travel with it.
/// Without the declaration the same bytes restore the route, which is the
/// resurrection the retirement must survive a prune without.
#[test]
fn a_retired_free_route_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED);

    // Control: the trusted route comes back when nothing declares the
    // credential retired. A passing retirement assertion on a route that was
    // never restorable would prove nothing.
    let plain = dir.path().join("plain.toml");
    let output = run_import(dir.path(), &trusted, &plain, &[]);
    assert_success(&output);
    let resurrected = ConfigInventory::load(&plain).unwrap();
    assert!(
        route_ids(&resurrected).contains(&"deepai-claude-haiku-5-5".to_owned()),
        "the fixture must restore the trusted route without a declaration: {:?}",
        route_ids(&resurrected)
    );
    assert!(serves_credential(&resurrected, "deepai-free"));

    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let retired = dir.path().join("retired.toml");
    let output = run_import(dir.path(), &trusted, &retired, &retired_args(&retired_path));
    assert_success(&output);
    let inventory = ConfigInventory::load(&retired).unwrap();
    assert!(
        !route_ids(&inventory).contains(&"deepai-claude-haiku-5-5".to_owned()),
        "a retired free route was restored from the trusted config: {:?}",
        route_ids(&inventory)
    );
    assert!(
        model(&inventory, "claude-haiku-5.5").is_none(),
        "the model left with its only leg"
    );
    assert!(
        !serves_credential(&inventory, "deepai-free"),
        "the retired credential's row was copied back from the trusted config"
    );
}

/// The restore stage only adds: a route the input still carries under the
/// retired credential is not deleted. The overlay is how a site re-adds one
/// after the retirement, and that leg stays.
#[test]
fn a_route_still_in_the_input_stays() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "site-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
"#,
    );
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let output_path = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &output_path, &extra);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(
        route_ids(&inventory).contains(&"site-haiku-5-5".to_owned()),
        "the route the input still carried was deleted: {:?}",
        route_ids(&inventory)
    );
    assert!(model(&inventory, "claude-haiku-5.5").is_some());
}

/// The post-patch guard reads the same declaration: the absence of the retired
/// free route is the decision, not a lost route. Without the declaration the
/// same candidate is refused, which is what a prune would hit.
#[test]
fn verify_trusted_accepts_a_retired_absence() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "paid-credential"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_PAID_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "paid-haiku-5-5"
credential = "paid-credential"
upstream_model = "claude-haiku-5-5"
base_url = "https://paid.example/v1"
"#,
    );
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    let refused = run_verify(dir.path(), &trusted, &candidate, &[]);
    assert!(
        !refused.status.success(),
        "a lost free route passed the guard without a declaration: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("would be lost"), "{error}");

    let accepted = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    assert_success(&accepted);
}

/// Fail closed stays: the declaration explains the credential it names, and a
/// route missing under any other credential is still a regression.
#[test]
fn verify_trusted_still_refuses_an_undeclared_absence() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "paid-credential"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_PAID_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "paid-haiku-5-5"
credential = "paid-credential"
upstream_model = "claude-haiku-5-5"
base_url = "https://paid.example/v1"
"#,
    );
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    let other = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("another-free"),
    );
    let refused = run_verify(dir.path(), &trusted, &candidate, &retired_args(&other));
    assert!(
        !refused.status.success(),
        "an undeclared absence passed the guard: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("would be lost"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// The round-2 fixture, with the upstream header the served route states: the
/// header is the thing a retained route must keep when the retirement leaves
/// its absence tolerance in place.
fn trusted_with_headers() -> String {
    format!("{TRUSTED}\n[models.deployments.headers]\nx-deepai-session = \"env:TRUSTED_DEEPAI_SESSION\"\n")
}

/// The leg the input still carries under the retired credential: the same
/// supply the trusted config serves, one header short.
const RETAINED_LEG: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
"#;

/// The same retained leg, with a header value the served route does not state.
const RETAINED_LEG_WITH_STALE_HEADER: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"

[models.deployments.headers]
x-deepai-session = "env:STALE_DEEPAI_SESSION"
"#;

fn served_billing(config: &Path, id: &str) -> Option<String> {
    let document: toml::Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .find(|deployment| deployment["id"].as_str() == Some(id))
        .and_then(|deployment| deployment.get("billing"))
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn served_header(config: &Path, id: &str, header: &str) -> Option<String> {
    let document: toml::Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .find(|deployment| deployment["id"].as_str() == Some(id))
        .and_then(|deployment| deployment.get("headers"))
        .and_then(|headers| headers.get(header))
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

/// A retirement stops restoring an absent route; it does not stop repairing a
/// route the input still carries. The candidate keeps that leg on the normal
/// path, so its missing upstream header is completed from the served route.
#[test]
fn a_retained_retired_route_keeps_its_headers() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_with_headers());
    let overlay = write(dir.path(), "site.toml", RETAINED_LEG);

    // Control: without the declaration the same input completes the header, so
    // the declared run below fails only because of the retirement skip.
    let plain = dir.path().join("plain.toml");
    let mut plain_extra = vec![PathBuf::from("--overlay"), overlay.clone()];
    let output = run_import(dir.path(), &trusted, &plain, &plain_extra);
    assert_success(&output);
    assert_eq!(
        served_header(&plain, "deepai-claude-haiku-5-5", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "the header path itself must work without a declaration"
    );

    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let retained = dir.path().join("retained.toml");
    plain_extra.extend(retired_args(&retired_path));
    let output = run_import(dir.path(), &trusted, &retained, &plain_extra);
    assert_success(&output);
    assert_eq!(
        served_header(&retained, "deepai-claude-haiku-5-5", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "a retained route under the retired credential lost its completed header: {}",
        fs::read_to_string(&retained).unwrap()
    );
}

/// The post-patch guard still protects a route the input carries: its header is
/// compared with the served one even when the credential is retired, so a
/// mismatched header cannot ride through on the retirement tolerance.
#[test]
fn verify_trusted_still_protects_a_retained_retired_route() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_with_headers());
    let overlay = write(dir.path(), "site.toml", RETAINED_LEG_WITH_STALE_HEADER);
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    // Control: with no declaration the same candidate is refused, so the
    // declared run below must be refused for the same header, not for another
    // reason.
    let undeclared = run_verify(dir.path(), &trusted, &candidate, &[]);
    let error = String::from_utf8_lossy(&undeclared.stderr);
    assert!(
        !undeclared.status.success(),
        "a stale header passed the guard without a declaration: {error}"
    );
    assert!(
        error.contains("header x-deepai-session conflicts"),
        "the control refusal must be the header check: {error}"
    );

    let declared = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    let error = String::from_utf8_lossy(&declared.stderr);
    assert!(
        !declared.status.success(),
        "a retained route under the retired credential skipped the header check: {error}"
    );
    assert!(
        error.contains("header x-deepai-session conflicts"),
        "the declared refusal must name the header, not another check: {error}"
    );
}

/// A served copy states one id per route, but regeneration numbers ids by
/// position: an export that gains a lane in front moves the trusted supply to
/// the next id, and the id the served copy states now names another supply. The
/// retired route the input still carries must be completed and judged under the
/// id the candidate states, and the lanes around it keep the order the export
/// wrote.
const TRUSTED_RENUMBERED: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "claude-haiku-5.5-0"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0

[models.deployments.headers]
x-deepai-session = "env:TRUSTED_DEEPAI_SESSION"
"#;

/// What the new export states: a billed lane now takes the id the served copy
/// gave the trusted free route, so the free route moved to the next id with its
/// header still missing.
const OVERLAY_RENUMBERED: &str = r#"[[credentials]]
id = "paid-credential"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_PAID_KEY"

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "claude-haiku-5.5-0"
credential = "paid-credential"
upstream_model = "claude-haiku-5-5"
base_url = "https://paid.example/v1"
priority = 0

[[models.deployments]]
id = "claude-haiku-5.5-1"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 1
"#;

fn carried_id(config: &Path, base_url: &str) -> Option<String> {
    let document: toml::Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .find(|deployment| deployment["base_url"].as_str() == Some(base_url))
        .and_then(|deployment| deployment["id"].as_str())
        .map(str::to_owned)
}

fn route_priority_order(config: &Path, model_name: &str) -> Vec<String> {
    let document: toml::Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
    let mut lanes: Vec<(i64, String)> = document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["name"].as_str() == Some(model_name))
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .map(|deployment| {
            (
                deployment["priority"].as_integer().unwrap_or_default(),
                deployment["id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    lanes.sort_by_key(|(priority, _)| *priority);
    lanes.into_iter().map(|(_, id)| id).collect()
}

/// A route the input still carries under the retired credential is repaired
/// where it stands. Regeneration numbers ids by position, so the id the served
/// copy states may now name another supply: the header and the post-patch
/// comparison must follow the supply to the id the candidate states, and the
/// route must not be pushed through the priority repair that restores absent
/// lanes into the served order.
#[test]
fn a_retired_route_under_a_new_id_keeps_its_headers() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED_RENUMBERED);
    let overlay = write(dir.path(), "site.toml", OVERLAY_RENUMBERED);
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    // The retired supply stays under the id the new export wrote.
    assert_eq!(
        carried_id(&candidate, "https://deepai.example/v1").as_deref(),
        Some("claude-haiku-5.5-1"),
        "the retired supply must keep the regenerated id: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    // Its served header is completed on that row, not on the rows the served
    // id named on a different export.
    assert_eq!(
        served_header(&candidate, "claude-haiku-5.5-1", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "a retained route under the retired credential lost its completed header: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    assert_eq!(
        served_header(&candidate, "claude-haiku-5.5-0", "x-deepai-session"),
        None,
        "the served header landed on another supply wearing the old id: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    // The post-patch guard compares the same supply, so the candidate ships.
    let verified = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    assert_success(&verified);
    // The lanes keep the order the export wrote: the repair completes a header,
    // it does not place the route by the served copy's priority.
    assert_eq!(
        route_priority_order(&candidate, "claude-haiku-5.5"),
        vec![
            "claude-haiku-5.5-0".to_owned(),
            "claude-haiku-5.5-1".to_owned()
        ],
        "the repair shook the regenerated lane order: {}",
        fs::read_to_string(&candidate).unwrap()
    );
}

/// One credential serves a billed and a free lane on the same upstream and
/// address, and the billed lane holds the id the served copy gave the free
/// route. The id is then not what identifies the carried leg: the billing class
/// does, so the free lane is repaired and the billed sibling is left alone.
const OVERLAY_BILLED_AND_FREE_SIBLINGS: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "claude-haiku-5.5-1"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 1
"#;

#[test]
fn a_retired_credential_keeps_billed_and_free_siblings_apart() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_with_headers());
    let overlay = write(dir.path(), "site.toml", OVERLAY_BILLED_AND_FREE_SIBLINGS);
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    // The classes are routing behavior, not decoration: the carried repair must
    // not read the billed sibling as the free route and must not move a class.
    assert_eq!(
        served_billing(&candidate, "deepai-claude-haiku-5-5").as_deref(),
        Some("billed"),
        "the billed sibling lost its class: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    assert_eq!(
        served_billing(&candidate, "claude-haiku-5.5-1").as_deref(),
        Some("free"),
        "the free lane lost its class: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    // The completion lands on the free lane, and the billed sibling keeps the
    // headers it states (none).
    assert_eq!(
        served_header(&candidate, "claude-haiku-5.5-1", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "the free lane under the retired credential lost its completed header: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    assert_eq!(
        served_header(&candidate, "deepai-claude-haiku-5-5", "x-deepai-session"),
        None,
        "the served header landed on the billed sibling that holds the served id: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    let verified = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    assert_success(&verified);
}

/// Two free lanes share one credential, upstream and address, and differ only
/// by the header each states: the importer's deployment identity tells lanes
/// apart by headers, so each trusted route must be judged by its own lane
/// instead of by the first row that shares its supply.
const TRUSTED_TWO_HEADER_LANES: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "claude-haiku-5.5-0"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0

[models.deployments.headers]
x-deepai-session = "env:TRUSTED_DEEPAI_SESSION"

[[models.deployments]]
id = "claude-haiku-5.5-1"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 1

[models.deployments.headers]
x-deepai-session = "env:TRUSTED_DEEPAI_SESSION_SECOND"
"#;

const OVERLAY_TWO_HEADER_LANES: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "claude-haiku-5.5-0"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0

[models.deployments.headers]
x-deepai-session = "env:TRUSTED_DEEPAI_SESSION"

[[models.deployments]]
id = "claude-haiku-5.5-1"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 1

[models.deployments.headers]
x-deepai-session = "env:TRUSTED_DEEPAI_SESSION_SECOND"
"#;

#[test]
fn a_retired_credential_keeps_two_free_lanes_apart_by_headers() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", TRUSTED_TWO_HEADER_LANES);
    let overlay = write(dir.path(), "site.toml", OVERLAY_TWO_HEADER_LANES);
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    // Each lane keeps the header it states: the second trusted route is
    // compared with its own lane, not with the first row of its supply.
    assert_eq!(
        served_header(&candidate, "claude-haiku-5.5-0", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "the first lane lost the header it states: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    assert_eq!(
        served_header(&candidate, "claude-haiku-5.5-1", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION_SECOND"),
        "the second lane lost the header it states: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    let verified = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    assert_success(&verified);
}

/// An overlay may keep a retired credential's deployment while the credential
/// row comes only from the trusted config: a carried route is repaired in
/// place, but it still draws on that credential, so the row it binds must be
/// copied as a restored route's row is.
const OVERLAY_RETAINED_WITHOUT_CREDENTIAL_ROW: &str = r#"[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "site-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
"#;

#[test]
fn a_retained_retired_route_gets_its_credential_row() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_with_headers());
    let overlay = write(
        dir.path(),
        "site.toml",
        OVERLAY_RETAINED_WITHOUT_CREDENTIAL_ROW,
    );
    let retired_path = write(
        dir.path(),
        "retire-credentials.toml",
        &declaration("deepai-free"),
    );
    let candidate = dir.path().join("out.toml");
    let mut extra = retired_args(&retired_path);
    extra.insert(0, PathBuf::from("--overlay"));
    extra.insert(1, overlay);
    let output = run_import(dir.path(), &trusted, &candidate, &extra);
    assert_success(&output);

    // The candidate carries the retained leg and the credential row it binds.
    let inventory = ConfigInventory::load(&candidate).unwrap();
    assert!(
        route_ids(&inventory).contains(&"site-haiku-5-5".to_owned()),
        "the retained route left the candidate: {:?}",
        route_ids(&inventory)
    );
    assert!(
        serves_credential(&inventory, "deepai-free"),
        "the retained route references a credential the candidate does not carry: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    assert_eq!(
        served_header(&candidate, "site-haiku-5-5", "x-deepai-session").as_deref(),
        Some("env:TRUSTED_DEEPAI_SESSION"),
        "the retained route lost its completed header: {}",
        fs::read_to_string(&candidate).unwrap()
    );
    let verified = run_verify(
        dir.path(),
        &trusted,
        &candidate,
        &retired_args(&retired_path),
    );
    assert_success(&verified);
}
