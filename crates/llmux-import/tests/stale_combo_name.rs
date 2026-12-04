//! A combo named for one model release sometimes routes every leg to a newer
//! release: the 2026-12-04 server export names the combo `gemini-2.5-flash`
//! while all five of its legs call `gemini/gemini-3.8-flash`. Such a leg must
//! not serve under a name that is not its model, but rejecting it aborts the
//! whole import before the site patch can remove it. The importer now keeps the
//! leg under its original name and id, parks it in the past so it never serves,
//! and reports it. Configuration validation accepts a version mismatch only on
//! a parked leg. A leg from another family or SKU (a Claude tier under a
//! `claude-haiku` name, `pro` under a `flash` name) is still rejected.

use llmux_config::RuntimeConfig;
use llmux_import::{ImportOptions, ImportReport};
use serde_json::{json, Value};

fn fixture() -> Value {
    json!({
        "apiKeys":[{"key":"synthetic-client"}],
        "providerConnections":[
            {"id":"gemini-main","provider":"gemini","authType":"apikey","apiKey":"synthetic-gemini-main"},
            {"id":"gemini-main-2","provider":"gemini","authType":"apikey","apiKey":"synthetic-gemini-main-2"}
        ],
        "combos":[
            {"name":"gemini-2.5-flash","models":[
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini","connectionId":"gemini-main"},
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini","connectionId":"gemini-main-2"}
            ]},
            {"name":"gemini-3.8-flash","models":[
                {"kind":"model","model":"gemini/gemini-3.8-flash","providerId":"gemini","connectionId":"gemini-main"}
            ]}
        ],
        "modelComboMappings":[]
    })
}

fn run(root: &Value) -> Result<(RuntimeConfig, ImportReport), String> {
    let dir = tempfile::tempdir().expect("tempdir");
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
    Ok((
        RuntimeConfig::load(&output).map_err(|e| format!("load: {e}"))?,
        report,
    ))
}

#[derive(Debug)]
struct Leg {
    id: String,
    upstream: String,
    parked: bool,
}

fn legs(config: &RuntimeConfig, name: &str) -> Vec<Leg> {
    let index = *config
        .model_names
        .get(name)
        .unwrap_or_else(|| panic!("canonical {name} is missing from the emitted config"));
    config.models[index]
        .deployments
        .iter()
        .map(|&index| {
            let dep = &config.deployments[index.0 as usize];
            Leg {
                id: dep.id.to_string(),
                upstream: dep.upstream_model.to_string(),
                parked: dep.expires_at.is_some_and(|end| {
                    end < std::time::SystemTime::now() + std::time::Duration::from_secs(86400)
                }),
            }
        })
        .collect()
}

#[test]
fn a_leg_naming_a_newer_release_stays_under_its_name_parked_and_reported() {
    let root = fixture();

    let (config, report) = run(&root).unwrap();

    let legs = legs(&config, "gemini-2.5-flash");
    assert_eq!(
        legs.iter().map(|leg| leg.id.as_str()).collect::<Vec<_>>(),
        ["gemini-2.5-flash-0", "gemini-2.5-flash-1"],
        "the combo keeps its name and its leg ids so the site patch can remove it"
    );
    assert!(legs.iter().all(|leg| leg.parked), "{legs:?}");
    assert!(
        legs.iter().all(|leg| leg.upstream == "gemini-3.8-flash"),
        "{legs:?}"
    );
    let parked: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| warning.contains("parked"))
        .collect();
    assert_eq!(
        parked.len(),
        2,
        "each parked leg is reported once: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|warning| warning
            == "combo gemini-2.5-flash: parked leg gemini-3.8-flash under a name for another release"),
        "{:?}",
        report.warnings
    );
}

#[test]
fn the_unrelated_canonical_keeps_its_own_legs() {
    let root = fixture();

    let (config, _report) = run(&root).unwrap();

    let legs = legs(&config, "gemini-3.8-flash");
    assert_eq!(legs.len(), 1, "{legs:?}");
    assert!(!legs[0].parked, "a matching leg is never parked: {legs:?}");
}

#[test]
fn a_different_family_or_sku_is_still_rejected() {
    for upstream in ["gemini/gemini-2.5-pro", "gemini/claude-sonnet-4-5"] {
        let mut root = fixture();
        root["combos"] = json!([{"name":"gemini-2.5-flash","models":[
            {"kind":"model","model":upstream,"providerId":"gemini","connectionId":"gemini-main"}
        ]}]);

        let error = match run(&root) {
            Err(error) => error,
            Ok(_) => panic!("a family or SKU mismatch must still fail: {upstream}"),
        };
        assert!(
            error.contains("model identity mismatch"),
            "{upstream}: {error}"
        );
    }
}

#[test]
fn a_parked_leg_keeps_its_own_credential() {
    let root = fixture();

    let (config, _report) = run(&root).unwrap();

    let index = config.model_names["gemini-2.5-flash"];
    let credentials: Vec<_> = config.models[index]
        .deployments
        .iter()
        .map(|index| config.deployments[index.0 as usize].credential.clone())
        .collect();
    assert_eq!(credentials.len(), 2, "{credentials:?}");
    let mut names: Vec<String> = credentials
        .into_iter()
        .map(|name| name.to_string())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "every parked leg keeps a credential");
    let seconds = names.iter().filter(|name| name.ends_with("main-2")).count();
    assert_eq!(
        seconds, 1,
        "the second connection's leg survives: {names:?}"
    );
}

#[test]
fn a_dated_leg_is_moved_not_parked() {
    let mut root = fixture();
    root["combos"][0]["models"][1]["model"] = json!("gemini/gemini-2.5-flash-1017");

    let (config, report) = run(&root).unwrap();

    let legs = legs(&config, "gemini-2.5-flash");
    assert_eq!(
        legs.len(),
        1,
        "the dated leg leaves the undated combo: {legs:?}"
    );
    assert_eq!(legs[0].upstream, "gemini-3.8-flash", "{legs:?}");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("moved dated leg gemini-2.5-flash-1017")),
        "{:?}",
        report.warnings
    );
}
