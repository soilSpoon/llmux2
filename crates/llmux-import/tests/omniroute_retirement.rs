use llmux_config::RuntimeConfig;
use llmux_import::{ImportOptions, OmniRouteFallback};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const SEVEN_CODEX_GPT_MODELS: [&str; 7] = [
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
];

fn write_fallback_key(dir: &Path) -> String {
    let key_path = dir.join("fallback.key");
    fs::write(&key_path, "synthetic-omniroute-key").unwrap();
    format!("file:{}", key_path.display())
}

fn import_root(
    root: &Value,
    with_fallback: bool,
) -> (
    tempfile::TempDir,
    llmux_import::ImportReport,
    String,
    RuntimeConfig,
) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");
    let canonical_map = dir.path().join("canonical-map.json");
    let fallback_key = write_fallback_key(dir.path());
    let fallback = with_fallback.then_some(OmniRouteFallback {
        base_url: "http://127.0.0.1:20128/v1",
        key: &fallback_key,
    });
    let report = llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions {
            omniroute_fallback: fallback,
            canonical_map: Some(&canonical_map),
            ..ImportOptions::default()
        },
    )
    .unwrap();
    let text = fs::read_to_string(&out).unwrap();
    let cfg = RuntimeConfig::parse(&text).unwrap();
    (dir, report, text, cfg)
}

#[test]
fn native_codex_legs_for_seven_gpt_models_are_owner_only_and_drop_ddgw() {
    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id",
                    "workspaceId": "synthetic-workspace-id"
                }
            },
            {
                "id": "openai-key",
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-openai-key"
            }
        ],
        "combos": [
            {
                "id": "c-luna",
                "name": "gpt-5.6-luna",
                "models": ["ddgw/gpt-5.6-luna", "codex/gpt-5.6-luna"]
            },
            {
                "id": "c-sol",
                "name": "gpt-5.6-sol",
                "models": ["codex/gpt-5.6-sol"]
            },
            {
                "id": "c-public",
                "name": "public-gpt",
                "models": ["openai/public-gpt"]
            }
        ],
        "apiKeys": [
            {
                "id": "owner",
                "name": "personal-owner",
                "key": "synthetic-owner-key"
            },
            {
                "id": "buyer",
                "name": "cheaperinference-2",
                "key": "synthetic-buyer-key",
                "modelAccessMode": "restricted",
                "allowedModels": [
                    "public-gpt",
                    "gpt-5.6-luna",
                    "gpt-5.6-sol",
                    "gpt-5.6-terra",
                    "gpt-6-astra",
                    "gpt-6-sol",
                    "gpt-6.1-sol",
                    "gpt-6.1-terra"
                ]
            }
        ]
    });

    let (_dir, _report, text, cfg) = import_root(&root, true);

    assert!(!text.contains("synthetic-codex-refresh"));
    assert!(!text.contains("synthetic-owner-key"));
    assert!(!text.contains("synthetic-buyer-key"));
    assert!(cfg.catch_all.is_none());

    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let owner_key_ref = parsed["server"]["client_keys"][0]
        .as_str()
        .expect("owner key ref")
        .to_owned();
    let buyer_key_ref = parsed["server"]["client_keys"][1]
        .as_str()
        .expect("buyer key ref")
        .to_owned();
    assert_ne!(owner_key_ref, buyer_key_ref);

    for name in SEVEN_CODEX_GPT_MODELS {
        let model_idx = *cfg
            .model_names
            .get(name)
            .unwrap_or_else(|| panic!("missing native Codex model {name}"));
        let model = &cfg.models[model_idx];
        assert!(
            !model.deployments.is_empty(),
            "{name} must have native Codex deployment"
        );
        for dep_idx in &model.deployments {
            let dep = &cfg.deployments[dep_idx.0 as usize];
            assert_eq!(dep.provider.0.as_ref(), "openai_responses", "{name}");
            assert_eq!(
                dep.base_url.to_string(),
                "https://chatgpt.com/backend-api/codex",
                "{name}"
            );
            assert_eq!(dep.upstream_model.as_ref(), name, "{name}");
            assert!(!dep.fallback, "{name} must not have OmniRoute fallback");
            assert!(
                !dep.id.starts_with("omniroute-"),
                "{name} must not use OmniRoute deployment: {}",
                dep.id
            );
        }

        let toml_model = parsed["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing TOML model {name}"));
        let allowed_keys: HashSet<&str> = toml_model["allowed_keys"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} must set allowed_keys"))
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert!(
            allowed_keys.contains(owner_key_ref.as_str()),
            "{name} must allow owner key"
        );
        assert!(
            !allowed_keys.contains(buyer_key_ref.as_str()),
            "{name} must NOT allow restricted buyer key"
        );
    }
}

#[test]
fn codex_oauth_models_are_not_exposed_when_only_restricted_buyer_keys_exist() {
    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            },
            {
                "id": "openai-key",
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-openai-key"
            }
        ],
        "combos": [
            {
                "id": "c-sol",
                "name": "gpt-5.6-sol",
                "models": ["codex/gpt-5.6-sol"]
            },
            {
                "id": "c-public",
                "name": "public-gpt",
                "models": ["openai/public-gpt"]
            }
        ],
        "apiKeys": [
            {
                "id": "buyer",
                "name": "cheaperinference-2",
                "key": "synthetic-buyer-key",
                "modelAccessMode": "restricted",
                "allowedModels": ["public-gpt", "gpt-5.6-sol"]
            }
        ]
    });

    let (_dir, report, _text, cfg) = import_root(&root, false);
    assert!(cfg.model_names.contains_key("public-gpt"));
    for name in SEVEN_CODEX_GPT_MODELS {
        assert!(
            !cfg.model_names.contains_key(name),
            "{name} must not be exposed when only restricted buyer keys exist"
        );
    }
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("owner") && warning.contains("Codex")),
        "expected owner-only Codex warning, got: {:?}",
        report.warnings
    );
}

#[test]
fn gemini_25_flash_and_pro_alias_to_native_gemini_legs_without_omniroute_fallback() {
    let root = json!({
        "providerConnections": [
            {
                "id": "gem-1",
                "provider": "gemini",
                "authType": "apikey",
                "apiKey": "synthetic-gemini-1"
            },
            {
                "id": "gem-2",
                "provider": "gemini",
                "authType": "apikey",
                "apiKey": "synthetic-gemini-2"
            }
        ],
        "combos": [
            {
                "id": "c-flash",
                "name": "gemini-2.5-flash",
                "models": ["gemini/gemini-3.8-flash"]
            },
            {
                "id": "c-pro",
                "name": "gemini-2.5-pro",
                "models": ["gemini/gemini-3.1-pro-preview"]
            }
        ],
        "apiKeys": [{"key": "synthetic-owner-key"}]
    });

    for with_fallback in [false, true] {
        let (_dir, _report, _text, cfg) = import_root(&root, with_fallback);
        assert!(cfg.catch_all.is_none());

        for (alias, target, upstream) in [
            (
                "gemini-2.5-flash",
                "gemini/gemini-3.8-flash",
                "gemini-3.8-flash",
            ),
            (
                "gemini-2.5-pro",
                "gemini/gemini-3.1-pro-preview",
                "gemini-3.1-pro-preview",
            ),
        ] {
            let target_idx = *cfg
                .model_names
                .get(target)
                .unwrap_or_else(|| panic!("missing native target {target}"));
            let alias_idx = *cfg
                .model_names
                .get(alias)
                .unwrap_or_else(|| panic!("missing alias {alias} (fallback={with_fallback})"));
            assert_eq!(
                alias_idx, target_idx,
                "{alias} must alias {target} directly (fallback={with_fallback})"
            );
            let model = &cfg.models[target_idx];
            let native_count = model
                .deployments
                .iter()
                .filter(|dep_idx| {
                    let dep = &cfg.deployments[dep_idx.0 as usize];
                    !dep.fallback && dep.upstream_model.as_ref() == upstream
                })
                .count();
            assert_eq!(
                native_count, 2,
                "{target} should have both native Gemini legs"
            );
            assert!(
                !cfg.deployments.iter().any(|dep| dep
                    .id
                    .as_ref()
                    .starts_with(&format!("omniroute-fallback-{alias}"))),
                "{alias} must not get its own omniroute-fallback leg"
            );
        }
    }
}

#[test]
fn unofficial_ddgw_cloudflare_playground_and_omniroute_catch_all_are_removed() {
    let root = json!({
        "providerConnections": [
            {
                "id": "openai-key",
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-openai-key"
            }
        ],
        "combos": [
            {
                "id": "c-keep",
                "name": "keep-me",
                "models": ["openai/keep-me"]
            },
            {
                "id": "c-ddgw",
                "name": "ddgw/gpt-6-luna",
                "models": ["ddgw/gpt-6-luna"]
            },
            {
                "id": "c-ddg-web",
                "name": "duckduckgo-web/ddgw/gpt-6-luna",
                "models": ["duckduckgo-web/ddgw/gpt-6-luna"]
            },
            {
                "id": "c-cfpd",
                "name": "cloudflare-playground/deepseek-ai/deepseek-v4-pro-0813",
                "models": ["cloudflare-playground/deepseek-ai/deepseek-v4-pro-0813"]
            }
        ],
        "apiKeys": [{"key": "synthetic-owner-key"}]
    });

    let (dir, _report, _text, cfg) = import_root(&root, true);

    assert!(cfg.model_names.contains_key("keep-me"));
    for removed in [
        "ddgw/gpt-6-luna",
        "duckduckgo-web/ddgw/gpt-6-luna",
        "cloudflare-playground/deepseek-ai/deepseek-v4-pro-0813",
    ] {
        assert!(
            !cfg.model_names.contains_key(removed),
            "{removed} must be removed"
        );
    }
    assert!(
        cfg.catch_all.is_none(),
        "omniroute-catch-all (*) must not be emitted"
    );
    assert!(
        !cfg.deployments
            .iter()
            .any(|dep| dep.id.starts_with("omniroute-catch-all")
                || dep.upstream_model.as_ref() == "*"),
        "no omniroute-catch-all deployment may exist"
    );

    let map: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("canonical-map.json")).unwrap())
            .unwrap();
    let dropped: HashSet<&str> = map["drop_decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["spelling"].as_str())
        .collect();
    for removed in [
        "ddgw/gpt-6-luna",
        "duckduckgo-web/ddgw/gpt-6-luna",
        "cloudflare-playground/deepseek-ai/deepseek-v4-pro-0813",
    ] {
        assert!(
            dropped.contains(removed),
            "{removed} must be recorded in canonical-map.json drop_decisions"
        );
    }
}

#[test]
fn narrowing_codex_allowed_keys_passes_trusted_config_regeneration() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = dir.path().join("secrets");
    let first_out = dir.path().join("trusted.toml");
    let second_out = dir.path().join("regenerated.toml");

    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            }
        ],
        "combos": [
            {
                "id": "c-sol",
                "name": "gpt-5.6-sol",
                "models": ["codex/gpt-5.6-sol"]
            }
        ],
        "apiKeys": [
            {"id": "owner", "key": "synthetic-owner-key"},
            {
                "id": "buyer",
                "key": "synthetic-buyer-key",
                "modelAccessMode": "restricted",
                "allowedModels": ["gpt-5.6-sol"]
            }
        ]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &first_out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    // Simulate a pre-PR trusted config where gpt-5.6-sol had both owner and
    // buyer keys in allowed_keys plus a free leg so regen_guard inspects it.
    let trusted_text = fs::read_to_string(&first_out).unwrap();
    let parsed: toml::Value = toml::from_str(&trusted_text).unwrap();
    let owner_ref = parsed["server"]["client_keys"][0].as_str().unwrap();
    let buyer_ref = parsed["server"]["client_keys"][1].as_str().unwrap();
    let widened = trusted_text.replace(
        &format!("allowed_keys = [\"{owner_ref}\"]"),
        &format!("allowed_keys = [\"{owner_ref}\", \"{buyer_ref}\"]"),
    );
    fs::write(&first_out, widened).unwrap();

    llmux_import::import_with_options(
        &root.to_string(),
        &second_out,
        Some(&secrets),
        &ImportOptions {
            trusted_config: Some(&first_out),
            ..ImportOptions::default()
        },
    )
    .expect("narrowing allowed_keys from trusted config must succeed");
}

#[test]
fn site_overlay_same_version_gemini_route_wins_over_reviewed_alias() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");
    let overlay_path = dir.path().join("site.toml");
    fs::write(
        &overlay_path,
        r#"[[models]]
name = "gemini-2.5-flash"

[[models.deployments]]
id = "site-gemini-25-flash"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "gemini-2.5-flash"
billing = "free"
"#,
    )
    .unwrap();

    let root = json!({
        "providerConnections": [
            {
                "id": "gem-1",
                "provider": "gemini",
                "authType": "apikey",
                "apiKey": "synthetic-gemini-1"
            }
        ],
        "combos": [
            {
                "id": "c-flash",
                "name": "gemini-2.5-flash",
                "models": ["gemini/gemini-3.8-flash"]
            }
        ],
        "apiKeys": [{"key": "synthetic-owner-key"}]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions {
            overlay: Some(&overlay_path),
            ..ImportOptions::default()
        },
    )
    .expect("overlay same-version gemini-2.5-flash must not collide with reviewed alias");

    let cfg = RuntimeConfig::parse(&fs::read_to_string(&out).unwrap()).unwrap();
    let flash_idx = cfg.model_names["gemini-2.5-flash"];
    let native_idx = cfg.model_names["gemini/gemini-3.8-flash"];
    assert_ne!(flash_idx, native_idx);
    assert_eq!(cfg.models[flash_idx].deployments.len(), 1);
    assert_eq!(
        cfg.deployments[cfg.models[flash_idx].deployments[0].0 as usize]
            .upstream_model
            .as_ref(),
        "gemini-2.5-flash"
    );
}

#[test]
fn mixed_model_keeps_non_codex_deployments_when_only_restricted_buyer_keys_exist() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");

    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            },
            {
                "id": "openai-billed",
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-openai-key"
            }
        ],
        "combos": [
            {
                "id": "c-mixed",
                "name": "mixed-gpt",
                "models": ["openai/mixed-gpt", "codex/gpt-5.6-sol"]
            }
        ],
        "apiKeys": [
            {
                "id": "buyer",
                "key": "synthetic-buyer-key",
                "modelAccessMode": "restricted",
                "allowedModels": ["mixed-gpt"]
            }
        ]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    let cfg = RuntimeConfig::parse(&fs::read_to_string(&out).unwrap()).unwrap();
    let idx = *cfg
        .model_names
        .get("mixed-gpt")
        .expect("mixed-gpt must keep its non-Codex deployment");
    assert_eq!(cfg.models[idx].deployments.len(), 1);
    let dep = &cfg.deployments[cfg.models[idx].deployments[0].0 as usize];
    assert_eq!(dep.upstream_model.as_ref(), "mixed-gpt");
    assert!(
        !dep.base_url
            .to_string()
            .contains("chatgpt.com/backend-api/codex"),
        "Codex leg must be stripped when only restricted buyer keys exist"
    );
    assert!(
        !cfg.model_names.contains_key("gpt-5.6-sol"),
        "Codex-only models must still be dropped"
    );
}

#[test]
fn node_backed_codex_oauth_connection_still_emits_native_seven_gpt_models() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");

    let root = json!({
        "providerNodes": [
            {
                "id": "codex",
                "name": "Codex Node",
                "baseUrl": "https://chatgpt.com/backend-api/codex"
            }
        ],
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            }
        ],
        "combos": [],
        "apiKeys": [{"id": "owner", "key": "synthetic-owner-key"}]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    let cfg = RuntimeConfig::parse(&fs::read_to_string(&out).unwrap()).unwrap();
    for model_name in SEVEN_CODEX_GPT_MODELS {
        assert!(
            cfg.model_names.contains_key(model_name),
            "node-backed Codex OAuth must emit {model_name}"
        );
    }
}

#[test]
fn explicit_model_alias_and_combo_mapping_win_over_codex_seeding() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");

    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            },
            {
                "id": "openai-billed",
                "provider": "openai",
                "authType": "apikey",
                "apiKey": "synthetic-openai-key"
            }
        ],
        "combos": [
            {
                "id": "c-api",
                "name": "public-api-gpt",
                "models": ["openai/gpt-6-sol"]
            }
        ],
        "modelAliases": {
            "gpt-6-sol": "public-api-gpt"
        },
        "modelComboMappings": [
            {
                "pattern": "gpt-6.1-*",
                "comboId": "c-api",
                "enabled": true
            }
        ],
        "apiKeys": [
            {"id": "owner", "key": "synthetic-owner-key"},
            {
                "id": "buyer",
                "key": "synthetic-buyer-key",
                "modelAccessMode": "restricted",
                "allowedModels": ["gpt-6-sol", "gpt-6.1-sol", "public-api-gpt"]
            }
        ]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    let text = fs::read_to_string(&out).unwrap();
    let cfg = RuntimeConfig::parse(&text).unwrap();
    let api_idx = cfg.model_names["public-api-gpt"];
    assert_eq!(
        cfg.model_names.get("gpt-6-sol").copied(),
        Some(api_idx),
        "modelAliases gpt-6-sol -> public-api-gpt must not be hijacked by Codex seeding"
    );
    assert_eq!(
        cfg.model_names.get("gpt-6.1-sol").copied(),
        Some(api_idx),
        "modelComboMappings gpt-6.1-sol -> public-api-gpt must not be hijacked by Codex seeding"
    );
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let api_model = parsed["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"].as_str() == Some("public-api-gpt"))
        .unwrap();
    assert!(
        api_model.get("allowed_keys").is_none(),
        "public-api-gpt must remain accessible to buyer keys"
    );
}

#[test]
fn codex_combo_with_inactive_pinned_connection_or_usable_false_is_not_overridden() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");

    let root = json!({
        "providerConnections": [
            {
                "id": "codex-active",
                "provider": "codex",
                "authType": "oauth",
                "isActive": true,
                "refreshToken": "synthetic-codex-refresh-active",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            },
            {
                "id": "codex-inactive",
                "provider": "codex",
                "authType": "oauth",
                "isActive": false,
                "refreshToken": "synthetic-codex-refresh-inactive",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            }
        ],
        "combos": [
            {
                "id": "c-pinned",
                "name": "gpt-6-sol",
                "models": [
                    {
                        "kind": "model",
                        "model": "codex/gpt-6-sol",
                        "connectionId": "codex-inactive"
                    }
                ]
            },
            {
                "id": "c-disabled",
                "name": "gpt-6.1-sol",
                "models": [
                    {
                        "kind": "model",
                        "model": "codex/gpt-6.1-sol",
                        "usable": false
                    }
                ]
            }
        ],
        "apiKeys": [{"id": "owner", "key": "synthetic-owner-key"}]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    let cfg = RuntimeConfig::parse(&fs::read_to_string(&out).unwrap()).unwrap();
    assert!(
        !cfg.model_names.contains_key("gpt-6-sol"),
        "combo pinned to inactive connectionId must not be served by another Codex account"
    );
    assert!(
        !cfg.model_names.contains_key("gpt-6.1-sol"),
        "combo with usable: false step must not be turned back on"
    );
}

#[test]
fn nested_unofficial_bridge_combo_is_replaced_with_native_codex_leg() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("llmux.toml");
    let secrets = dir.path().join("secrets");

    let root = json!({
        "providerConnections": [
            {
                "id": "codex-personal",
                "provider": "codex",
                "authType": "oauth",
                "refreshToken": "synthetic-codex-refresh",
                "providerSpecificData": {
                    "clientId": "synthetic-codex-client-id"
                }
            }
        ],
        "combos": [
            {
                "id": "c-bridge",
                "name": "ddgw-luna-bridge",
                "models": ["ddgw/gpt-5.6-luna"]
            },
            {
                "id": "c-luna",
                "name": "gpt-5.6-luna",
                "models": [{"kind": "combo-ref", "comboName": "ddgw-luna-bridge"}]
            }
        ],
        "apiKeys": [{"id": "owner", "key": "synthetic-owner-key"}]
    });

    llmux_import::import_with_options(
        &root.to_string(),
        &out,
        Some(&secrets),
        &ImportOptions::default(),
    )
    .unwrap();

    let cfg = RuntimeConfig::parse(&fs::read_to_string(&out).unwrap()).unwrap();
    let idx = *cfg
        .model_names
        .get("gpt-5.6-luna")
        .expect("nested unofficial bridge combo for gpt-5.6-luna must fall over to native Codex");
    assert_eq!(cfg.models[idx].deployments.len(), 1);
    let dep = &cfg.deployments[cfg.models[idx].deployments[0].0 as usize];
    assert!(dep
        .base_url
        .to_string()
        .contains("chatgpt.com/backend-api/codex"));
}
