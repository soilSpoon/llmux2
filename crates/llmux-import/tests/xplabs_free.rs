use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use serde_json::{json, Value};

const XPLABS: &str = "https://api.experientiallabs.ai/v1";

fn fixture(name: &str, legs: Value) -> Value {
    json!({
        "providerConnections":[
            {"id":"paid","provider":"paid-node","authType":"apikey","apiKey":"synthetic-paid"},
            {"id":"xplabs","provider":"experlabs-node","authType":"apikey","apiKey":"synthetic-xplabs"},
            {"id":"morph","provider":"morph","authType":"apikey","apiKey":"synthetic-morph"}
        ],
        "providerNodes":[
            {"id":"paid-node","prefix":"paid","type":"openai-compatible","baseUrl":"https://paid.example/v1"},
            {"id":"experlabs-node","prefix":"experlabs","type":"openai-compatible","baseUrl":"https://api.experientiallabs.ai/v1/"}
        ],
        "combos":[{"name":name,"models":legs}],
        "apiKeys":[{"key":"synthetic-client"}]
    })
}

fn routes(root: &Value) -> (Vec<(String, String)>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    let report =
        llmux_import::import_with_options(&root.to_string(), &out, None, &ImportOptions::default())
            .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(!text.contains("synthetic-"));
    assert!(report.warnings.iter().all(|w| !w.contains("synthetic-")));
    let config = RuntimeConfig::load(&out).unwrap();
    let name = root["combos"][0]["name"].as_str().unwrap();
    let model = &config.models[*config.model_names.get(name).unwrap()];
    let mut actual = Vec::new();
    for (priority, i) in model.deployments.iter().enumerate() {
        let dep = &config.deployments[i.0 as usize];
        if root["combos"][0]["strategy"] != "round-robin" {
            assert_eq!(dep.priority, priority as i32);
        }
        actual.push((dep.base_url.to_string(), dep.upstream_model.to_string()));
    }
    (actual, report.warnings)
}

fn pair(base: &str, model: &str) -> (String, String) {
    (base.into(), model.into())
}

#[test]
fn reviewed_free_xplabs_model_is_prepended_ahead_of_paid_legs() {
    for (name, model) in [
        ("gpt-6-luna", "gpt-6-luna"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash-fast", "deepseek-v4.1-flash"),
    ] {
        let (actual, warnings) = routes(&fixture(name, json!(["paid/a", "paid/b"])));
        assert_eq!(
            actual,
            [
                pair(XPLABS, model),
                pair("https://paid.example/v1", "a"),
                pair("https://paid.example/v1", "b"),
            ],
            "{name}"
        );
        assert!(warnings
            .iter()
            .any(|w| w == &format!("combo {name}: prioritized reviewed free XPLabs route")));
    }
}

#[test]
fn declared_xplabs_leg_moves_first_without_duplicating() {
    let (actual, _) = routes(&fixture(
        "deepseek-v4.1-flash",
        json!(["paid/a", "experlabs/deepseek-v4.1-flash", "paid/b"]),
    ));
    assert_eq!(
        actual,
        [
            pair(XPLABS, "deepseek-v4.1-flash"),
            pair("https://paid.example/v1", "a"),
            pair("https://paid.example/v1", "b"),
        ]
    );
    let (actual, warnings) = routes(&fixture(
        "gpt-6-luna",
        json!(["experlabs/gpt-6-luna", "paid/a"]),
    ));
    assert_eq!(
        actual,
        [
            pair(XPLABS, "gpt-6-luna"),
            pair("https://paid.example/v1", "a")
        ]
    );
    assert!(warnings.iter().all(|w| !w.contains("XPLabs")));
}

#[test]
fn free_xplabs_logprobs_route_leads_base_combo_and_follows_morph_in_fast_combo() {
    let legs = json!(["paid/a", "morph/morph-dsv41flash-1017"]);
    let morph = pair("https://api.morphllm.com/v1", "morph-dsv41flash-1017");
    let free = pair(XPLABS, "deepseek-v4.1-flash");
    let paid = pair("https://paid.example/v1", "a");
    let (actual, _) = routes(&fixture("deepseek-v4.1-flash", legs.clone()));
    assert_eq!(actual, [free.clone(), paid.clone(), morph.clone()]);
    let (actual, _) = routes(&fixture("deepseek-v4.1-flash-fast", legs));
    assert_eq!(actual, [morph, free, paid]);
}

#[test]
fn billed_xplabs_models_are_dropped() {
    for (name, model) in [
        ("claude-haiku-5.5", "claude-haiku-5.5"),
        ("qwen3.8-27b", "qwen3.8-27b"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1017"),
    ] {
        let declared = format!("experlabs/{model}");
        let (actual, warnings) = routes(&fixture(name, json!(["paid/a", declared])));
        assert_eq!(actual, [pair("https://paid.example/v1", "a")], "{name}");
        assert!(warnings
            .iter()
            .any(|w| w.contains(&format!("dropped billed XPLabs route {model}"))));
    }
}

#[test]
fn billed_xplabs_leg_drops_in_round_robin_and_only_leg_combos() {
    let mut root = fixture(
        "claude-haiku-5.5",
        json!(["experlabs/claude-haiku-5.5", "paid/a"]),
    );
    root["combos"][0]["strategy"] = "round-robin".into();
    let (actual, warnings) = routes(&root);
    assert_eq!(actual, [pair("https://paid.example/v1", "a")]);
    assert!(warnings
        .iter()
        .any(|w| w.contains("dropped billed XPLabs route claude-haiku-5.5")));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &fixture("claude-haiku-5.5", json!(["experlabs/claude-haiku-5.5"])).to_string(),
        &out,
        None,
        &ImportOptions::default(),
    );
    assert_eq!(
        report.err().as_deref(),
        Some("no importable models; no configuration written")
    );
    assert!(!out.exists());
}

#[test]
fn billed_only_target_blocks_mapped_openrouter_replacement() {
    let mut root = fixture("ok", json!(["paid/a"]));
    root["providerConnections"].as_array_mut().unwrap().push(
        json!({"id":"anthropic","provider":"anthropic","authType":"apikey","apiKey":"synthetic-anthropic"}),
    );
    root["combos"].as_array_mut().unwrap().extend([
        json!({"id":"billed","name":"claude-haiku-5.5","isActive":true,"models":["experlabs/claude-haiku-5.5"]}),
        json!({"name":"openrouter/anthropic/claude-fable-5.2","models":["openai/unverified"]}),
    ]);
    root["modelComboMappings"] = json!([
        {"pattern":"openrouter/anthropic/claude-fable-5.2","comboId":"billed","priority":100,"enabled":true}
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    let report = llmux_import::import_with_options(
        &root.to_string(),
        &out,
        None,
        &ImportOptions {
            openrouter_replacements: true,
            ..Default::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&out).unwrap();
    // the billed-only target is unavailable, so the mapped openrouter combo keeps
    // no reviewed replacement and emits nothing
    for name in ["openrouter/anthropic/claude-fable-5.2", "claude-haiku-5.5"] {
        assert!(!config.model_names.contains_key(name), "unexpected {name}");
    }
    assert!(config.model_names.contains_key("ok"));
    assert!(report
        .warnings
        .iter()
        .any(|w| { w == "combo openrouter/anthropic/claude-fable-5.2: skipped: no deployments" }));
}

#[test]
fn dropped_billed_leg_never_consumes_a_context_override() {
    let mut root = fixture(
        "claude-haiku-5.5",
        json!(["experlabs/claude-haiku-5.5", "paid/a"]),
    );
    root["modelContextOverrides"] = json!([
        {"provider":"experlabs","modelId":"claude-haiku-5.5","realContext":131072},
        {"provider":"paid","modelId":"a","realContext":65536},
    ]);
    let (_, warnings) = routes(&root);
    assert!(warnings.iter().any(
        |w| w == "context overrides: 1 applied, 1 ignored (no imported deployment), 0 invalid"
    ));
}

#[test]
fn free_xplabs_leg_in_a_billed_combo_survives() {
    let (actual, warnings) = routes(&fixture(
        "xplabs-mixed",
        json!([
            "experlabs/deepseek-v4.1-flash",
            "experlabs/claude-haiku-5.5"
        ]),
    ));
    assert_eq!(actual, [pair(XPLABS, "deepseek-v4.1-flash")]);
    assert!(warnings
        .iter()
        .any(|w| w.contains("dropped billed XPLabs route claude-haiku-5.5")));
}

#[test]
fn ineligible_connections_and_combos_are_unchanged() {
    let paid = vec![pair("https://paid.example/v1", "a")];
    let mut cases = Vec::new();
    for edit in [
        json!({"isActive":false}),
        json!({"usable":false}),
        json!({"authType":"oauth","accessToken":"synthetic-token"}),
        json!({"providerSpecificData":{"baseUrl":"https://other.example/v1"}}),
    ] {
        let mut root = fixture("deepseek-v4.1-flash", json!(["paid/a"]));
        for (key, value) in edit.as_object().unwrap() {
            root["providerConnections"][1][key] = value.clone();
        }
        cases.push(root);
    }
    let mut prefix = fixture("deepseek-v4.1-flash", json!(["paid/a"]));
    prefix["providerNodes"][1]["prefix"] = "other-gateway".into();
    cases.push(prefix);
    cases.push(fixture("deepseek-v4.1-flash-free", json!(["paid/a"])));
    let mut round_robin = fixture("deepseek-v4.1-flash", json!(["paid/a"]));
    round_robin["combos"][0]["strategy"] = "round-robin".into();
    cases.push(round_robin);
    for root in cases {
        let (actual, warnings) = routes(&root);
        assert_eq!(actual, paid, "{root}");
        assert!(warnings.iter().all(|w| !w.contains("prioritized")));
    }
}

fn credentials(root: &Value) -> Vec<(String, String)> {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    llmux_import::import_with_options(&root.to_string(), &out, None, &ImportOptions::default())
        .unwrap();
    let config = RuntimeConfig::load(&out).unwrap();
    let name = root["combos"][0]["name"].as_str().unwrap();
    let model = &config.models[*config.model_names.get(name).unwrap()];
    model
        .deployments
        .iter()
        .map(|i| {
            let dep = &config.deployments[i.0 as usize];
            (dep.upstream_model.to_string(), dep.credential.to_string())
        })
        .collect()
}

/// The `uncensored-fast:free` promotion ended audience-gated: on 2026-11-25 the
/// production key got `model_not_granted` ("selected audience") while the billed
/// id stayed up. The combo keeps its other legs; no XPLabs route is generated.
#[test]
fn dead_uncensored_promo_generates_no_xplabs_leg() {
    for legs in [
        json!([
            "paid/a",
            "experlabs/deepseek-v4.1-flash-uncensored-fast:free"
        ]),
        json!(["paid/a"]),
    ] {
        let (actual, _) = routes(&fixture("deepseek-v4.1-flash-1017-uncensored", legs));
        assert_eq!(actual, [pair("https://paid.example/v1", "a")]);
    }
}

/// Drift check against a committed snapshot of the keyless
/// `GET https://api.experientiallabs.ai/api/plan-discounts` (re-fetch to update).
/// Every slug the importer may emit as a free XPLabs leg must still reach a 100%
/// discount on some paid plan — the OCI key bills at that tier (bare ids return
/// usage.cost 0 where the free plan shows 0%). The snapshot cannot see Free Core
/// `:free` routing or audience-gated promotions, so a slug going free here still
/// needs a `llmux-import --scan-free experlabs` probe before it joins the table.
#[test]
fn plan_discounts_fixture_covers_every_verified_free_slug() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/xplabs-plan-discounts.json")).unwrap();
    let models = fixture["models"].as_array().unwrap();
    let hits_100 = |slug: &str| {
        models
            .iter()
            .find(|m| m["slug"] == slug)
            .unwrap_or_else(|| panic!("{slug} missing from plan-discounts snapshot"))
    };
    for id in llmux_import::xplabs_free_ids() {
        let row = hits_100(id);
        assert!(
            ["free", "pro", "max", "ultra"]
                .iter()
                .any(|p| row[p].as_f64() == Some(100.0)),
            "{id} no longer reaches 100% on any plan — re-verify before regen"
        );
    }
    let row = hits_100("deepseek-v4.1-flash-uncensored");
    assert!(["free", "pro", "max", "ultra"]
        .iter()
        .all(|p| row[p].as_f64() != Some(100.0)));
}

#[test]
fn moved_declared_leg_keeps_its_pinned_connection() {
    let legs = json!(["paid/a", {"model":"experlabs/deepseek-v4.1-flash","connectionId":"xplabs"}]);
    let with = |name: &str| {
        let mut root = fixture(name, legs.clone());
        root["providerConnections"][1]["priority"] = 5.into();
        root["providerConnections"].as_array_mut().unwrap().push(json!({"id":"xplabs-other","provider":"experlabs-node","authType":"apikey","apiKey":"synthetic-xplabs-other","priority":1}));
        root
    };
    let declared = credentials(&with("deepseek-v4.1-flash-free"));
    let pinned = declared[0].clone();
    assert_eq!(pinned.0, "deepseek-v4.1-flash");
    let moved = credentials(&with("deepseek-v4.1-flash"));
    assert_eq!(moved, [pinned, declared[1].clone()]);
}

/// A source combo step's own `_reviewed_free` marker is not evidence. The
/// importer must take the reviewed decision only from its reviewed-secondary
/// route code, never from the raw source JSON, so a step that claims both
/// `billing: "free"` and `_reviewed_free: true` on a billed node stays
/// billed under the policy, with or without `--openrouter-replacements`.
#[test]
fn a_source_step_reviewed_free_marker_does_not_make_a_billed_leg_free() {
    for replacements in [false, true] {
        let mut root = fixture("paid-only", json!([]));
        root["combos"][0]["models"] = json!([
            {"model": "paid/a", "billing": "free", "_reviewed_free": true}
        ]);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.toml");
        let report = llmux_import::import_with_options(
            &root.to_string(),
            &out,
            None,
            &ImportOptions {
                openrouter_replacements: replacements,
                ..Default::default()
            },
        )
        .unwrap();
        let config = RuntimeConfig::load(&out).unwrap();
        let dep = config
            .deployments
            .iter()
            .find(|dep| dep.base_url == "https://paid.example/v1")
            .expect("the source step's leg is imported");
        assert_eq!(
            dep.billing,
            llmux_types::Billing::Billed,
            "replacements={replacements}: a raw `_reviewed_free` marker must not turn a billed node free"
        );
        assert!(
            report.warnings.iter().all(|w| !w.contains("synthetic-")),
            "warnings never carry credential values"
        );
    }
}

/// Experiential's free core states its allowance — 10 requests and 250,000
/// input tokens per minute per model, 1M tokens a day shared across the
/// account — so an imported free XPLabs leg must carry that cap and stay in
/// free-only routing instead of landing on the unknown-allowance list.
#[test]
fn imported_free_xplabs_leg_states_its_documented_allowance() {
    let root = fixture("gpt-6-luna", json!(["paid/a"]));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    llmux_import::import_with_options(&root.to_string(), &out, None, &ImportOptions::default())
        .unwrap();
    let config = RuntimeConfig::load(&out).unwrap();
    let dep = config
        .deployments
        .iter()
        .find(|dep| dep.base_url.to_string().starts_with(XPLABS))
        .unwrap();
    assert!(
        config.free_allowance_unknown.is_empty(),
        "{:?}",
        config.free_allowance_unknown
    );
    let quota = &config.shared_quotas[dep.shared_quota.as_deref().unwrap()];
    assert_eq!(
        (quota.rpm, quota.tpm, quota.tpd),
        (Some(10), Some(250_000), Some(900_000))
    );
}

/// A free variant the catalog added after the reviewed table was written is
/// adopted from the sidecar beside the emitted config, with no Rust edit. The
/// entry has to state its own zero-cost evidence; nothing is inferred.
#[test]
fn a_sidecar_variant_file_adopts_a_new_free_xplabs_model() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.toml");
    std::fs::write(
        dir.path().join("xplabs-free-variants.json"),
        json!([
            {"combo": "deepseek-flash-latest",
             "upstream_id": "deepseek-flash-latest:free",
             "cost_basis": "measured_zero",
             "measured_at": "2026-12-17"}
        ])
        .to_string(),
    )
    .unwrap();
    let root = fixture("deepseek-flash-latest", json!(["paid/a"]));
    llmux_import::import_with_options(&root.to_string(), &out, None, &ImportOptions::default())
        .unwrap();
    let config = RuntimeConfig::load(&out).unwrap();
    let model = &config.models[*config
        .model_names
        .get("deepseek-flash-latest")
        .expect("imported model")];
    let first = &config.deployments[model.deployments[0].0 as usize];
    assert_eq!(
        first.base_url.to_string(),
        XPLABS,
        "the sidecar variant must be prioritized like a reviewed free model"
    );
    assert_eq!(first.upstream_model.as_ref(), "deepseek-flash-latest:free");
}

/// An entry without measured zero-cost evidence is not a free variant: it
/// never registers, and a declared leg for it is still dropped as billed.
#[test]
fn a_sidecar_variant_without_zero_cost_evidence_never_registers() {
    let dir = tempfile::tempdir().unwrap();
    for (index, evidence) in [
        json!({"combo":"deepseek-flash-latest","upstream_id":"deepseek-flash-latest:free",
               "cost_basis":"unknown","measured_at":"2026-12-17"}),
        json!({"combo":"deepseek-flash-latest","upstream_id":"deepseek-flash-latest:free",
               "cost_basis":"measured_zero"}),
        json!({"combo":"","upstream_id":"deepseek-flash-latest:free",
               "cost_basis":"measured_zero","measured_at":"2026-12-17"}),
    ]
    .into_iter()
    .enumerate()
    {
        // Each import refuses to overwrite an existing output file, so every
        // probe writes its own fresh path.
        let out = dir.path().join(format!("out-{index}.toml"));
        std::fs::write(
            dir.path().join("xplabs-free-variants.json"),
            json!([evidence]).to_string(),
        )
        .unwrap();
        let root = fixture(
            "deepseek-flash-latest",
            json!(["paid/a", "experlabs/deepseek-flash-latest:free"]),
        );
        llmux_import::import_with_options(&root.to_string(), &out, None, &ImportOptions::default())
            .unwrap();
        let config = RuntimeConfig::load(&out).unwrap();
        let model = &config.models[*config
            .model_names
            .get("deepseek-flash-latest")
            .expect("imported model")];
        let legs: Vec<(String, String)> = model
            .deployments
            .iter()
            .map(|i| {
                let dep = &config.deployments[i.0 as usize];
                (dep.base_url.to_string(), dep.upstream_model.to_string())
            })
            .collect();
        assert_eq!(
            legs,
            [pair("https://paid.example/v1", "a")],
            "{evidence} must not register a free XPLabs leg"
        );
    }
}
