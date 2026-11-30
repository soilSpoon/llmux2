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
    let index = *config
        .model_names
        .get(name)
        .unwrap_or_else(|| panic!("canonical {name} is missing from the emitted config"));
    let model = &config.models[index];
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

#[test]
fn round_robin_destination_keeps_equal_priorities_after_a_merge() {
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","strategy":"round-robin","models":["vibe/deepseek-v4-1-flash-1017"]},
        {"name":"deepseek-v4.1-flash","models":["numes/deepseek-v4-1-flash-1017"]}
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
    let model = &config.models[*config.model_names.get("deepseek-v4.1-flash-1017").unwrap()];
    assert_eq!(model.deployments.len(), 2, "the moved leg should join");
    for index in &model.deployments {
        assert_eq!(config.deployments[index.0 as usize].priority, 0);
    }
}

#[test]
fn anonymous_legs_with_different_headers_survive_the_move() {
    let mut root = fixture();
    root["providerConnections"] = json!([
        {"id":"a","provider":"kilo","authType":"none","providerSpecificData":{"customHeaders":{"X-Route":"a"}}},
        {"id":"b","provider":"kilo","authType":"none","providerSpecificData":{"customHeaders":{"X-Route":"b"}}}
    ]);
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":[
            {"providerId":"kilo","model":"deepseek-v4-1-flash-1017","connectionId":"a"}
        ]},
        {"name":"deepseek-v4.1-flash","models":[
            {"providerId":"kilo","model":"deepseek-v4-1-flash-1017","connectionId":"b"}
        ]}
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
    let model = &config.models[*config.model_names.get("deepseek-v4.1-flash-1017").unwrap()];
    let mut routes: Vec<String> = model
        .deployments
        .iter()
        .map(|index| {
            config.deployments[index.0 as usize]
                .headers
                .get("x-route")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    routes.sort();
    assert_eq!(routes, ["a", "b"]);
}

#[test]
fn a_site_overlay_model_absorbs_moved_legs_instead_of_colliding() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"
aliases = ["site-dated"]

[[models.deployments]]
id = "site-dated-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash","models":["numes/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let model = &config.models[*config.model_names.get("deepseek-v4.1-flash-1017").unwrap()];
    let upstreams: Vec<_> = model
        .deployments
        .iter()
        .map(|index| {
            config.deployments[index.0 as usize]
                .upstream_model
                .to_string()
        })
        .collect();
    assert_eq!(
        upstreams,
        ["deepseek-v4-1-flash-1017", "deepseek-v4-1-flash-1017"]
    );
    assert_eq!(
        config.model_names.get("site-dated"),
        config.model_names.get("deepseek-v4.1-flash-1017")
    );
}

#[test]
fn a_tagged_undated_combo_gets_the_dated_tagged_canonical() {
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash:free","models":["numes/deepseek-v4-1-flash-1017"]}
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
    assert_eq!(
        upstreams(&config, "deepseek-v4.1-flash-1017:free"),
        ["deepseek-v4-1-flash-1017"]
    );
    assert!(!config.model_names.contains_key("deepseek-v4.1-flash:free"));
}

#[test]
fn an_overlay_merge_keeps_both_sides_aliases_and_drops_duplicate_routes() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"
aliases = ["site-dated"]

[[models.deployments]]
id = "site-dated-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[models.deployments]]
id = "site-numes-repeat"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "deepseek-v4-1-flash-1017"
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash","models":["numes/deepseek-v4-1-flash-1017"]},
        {"name":"deepseek-v4.1-flash-1017","aliases":["exported-dated"],"models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    root["modelAliases"] = json!({"buyer-alias":"deepseek-v4.1-flash-1017"});
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let index = *config.model_names.get("buyer-alias").unwrap();
    // Exported and site aliases both resolve to the merged model.
    assert_eq!(config.model_names.get("site-dated"), Some(&index));
    let model = &config.models[index];
    // The overlay repeats the numes route verbatim: it is not served twice.
    let repeated = model
        .deployments
        .iter()
        .filter(|deployment| {
            let dep = &config.deployments[deployment.0 as usize];
            let base = dep.base_url.to_string();
            base == "https://example.com/v1"
        })
        .count();
    assert_eq!(repeated, 1);
}

#[test]
fn malformed_overlay_deployments_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[models.deployments]
id = "site-dated-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    let error = llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .err()
    .unwrap();
    assert!(error.contains("[[models.deployments]]"), "{error}");
    assert!(!output.exists());
}

#[test]
fn a_renamed_overlay_deployment_keeps_its_budget_guard_reference() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    // The overlay reuses the id the exporter generates for the dated model's
    // first leg, so the merge must rename it and follow the guard.
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[[models.deployments]]
id = "deepseek-v4.1-flash-1017-0"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[budget_guards]]
id = "site-budget"
credential = "upstream-numes"
deployments = ["deepseek-v4.1-flash-1017-0"]
usage_url = "https://api.numes.ai/usage"
internal_budget_usd = 1.0
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let guard = config
        .budget_guards
        .iter()
        .find(|guard| guard.id.as_ref() == "site-budget")
        .unwrap();
    let references: Vec<_> = guard.deployments.iter().map(|id| id.as_ref()).collect();
    assert_eq!(references.len(), 1);
    assert_ne!(references[0], "deepseek-v4.1-flash-1017-0");
    assert!(config.deployments.iter().any(|deployment| {
        let base = deployment.base_url.to_string();
        deployment.id.as_ref() == references[0] && base == "https://site.example/v1"
    }));
}

#[test]
fn a_dropped_overlay_duplicate_reroutes_its_budget_guard() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    // The second leg repeats the first verbatim, so the merge drops it. A
    // budget guard that names the dropped leg must follow the survivor instead
    // of dangling (config validation rejects an unknown deployment id).
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[[models.deployments]]
id = "site-unique-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[models.deployments]]
id = "site-dup-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[budget_guards]]
id = "site-budget"
credential = "upstream-vibe"
deployments = ["site-dup-leg"]
usage_url = "https://api.numes.ai/usage"
internal_budget_usd = 1.0
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let guard = config
        .budget_guards
        .iter()
        .find(|guard| guard.id.as_ref() == "site-budget")
        .unwrap();
    let references: Vec<_> = guard.deployments.iter().map(|id| id.as_ref()).collect();
    assert_eq!(references, ["site-unique-leg"]);
    assert!(config
        .deployments
        .iter()
        .any(|deployment| deployment.id.as_ref() == "site-unique-leg"));
}

#[test]
fn an_overlay_route_with_different_routing_settings_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    // Same upstream and endpoint, but the site prefers its own leg by priority.
    // Discarding it as a duplicate would silently ignore that preference.
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[[models.deployments]]
id = "site-default"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
priority = 0

[[models.deployments]]
id = "site-preferred"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
priority = -1
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let site_legs: Vec<_> = config
        .deployments
        .iter()
        .filter(|deployment| deployment.base_url == "https://site.example/v1")
        .map(|deployment| deployment.priority)
        .collect();
    assert_eq!(site_legs.len(), 2, "overlay routing preference was dropped");
    assert!(site_legs.contains(&-1));
}

#[test]
fn a_scalar_alias_in_an_overlay_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"
aliases = "site-dated"
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    let error = llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .err()
    .unwrap();
    assert!(error.contains("deepseek-v4.1-flash-1017"), "{error}");
    assert!(error.contains("aliases"), "{error}");
    assert!(!output.exists());
}

#[test]
fn an_overlay_repeat_that_spells_out_defaults_is_still_a_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    // `priority = 0` and `fallback = false` are the omitted defaults. Spelling
    // them out must not create a second route that escapes the budget guard of
    // the first one.
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[[models.deployments]]
id = "site-route"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[models.deployments]]
id = "site-route-defaults"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
priority = 0
fallback = false
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let site_legs = config
        .deployments
        .iter()
        .filter(|deployment| deployment.base_url == "https://site.example/v1")
        .count();
    assert_eq!(
        site_legs, 1,
        "an explicit default created a duplicate route"
    );
}

#[test]
fn an_overlay_default_with_the_wrong_type_is_not_a_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = dir.path().join("site.toml");
    // `priority = "1"` is not a default: it must reach config validation and
    // fail the import rather than be silently merged away.
    std::fs::write(
        &overlay,
        r#"[[models]]
name = "deepseek-v4.1-flash-1017"

[[models.deployments]]
id = "site-route"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"

[[models.deployments]]
id = "site-typed"
auth = "none"
provider = "openai_compat"
base_url = "https://site.example/v1"
upstream_model = "deepseek-v4-1-flash-1017"
priority = "1"
"#,
    )
    .unwrap();
    let mut root = fixture();
    root["combos"] = json!([
        {"name":"deepseek-v4.1-flash-1017","models":["vibe/deepseek-v4-1-flash-1017"]}
    ]);
    let output = dir.path().join("out.toml");
    let result = llmux_import::import_with_options(
        &root.to_string(),
        &output,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            overlay: Some(overlay.as_path()),
            ..Default::default()
        },
    );
    assert!(
        result.is_err(),
        "a string priority was accepted: {result:?}"
    );
    assert!(!output.exists());
}
