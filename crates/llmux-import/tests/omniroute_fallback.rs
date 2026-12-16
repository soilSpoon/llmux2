use llmux_config::RuntimeConfig;
use serde_json::{json, Value};
use std::{fs, process::Command};

fn fixture() -> Value {
    json!({
        "providerConnections":[{"id":"openai","provider":"openai","authType":"apikey","apiKey":"synthetic-upstream"}],
        "providerNodes":[{"id":"codex","prefix":"cx"}],
        "apiKeys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"safe","name":"public","models":["openai/first","openai/second"]},
            {"id":"private","name":"owner","models":["cx/gpt","openai/first"]},
            {"id":"nested","name":"nested-owner","models":[{"kind":"combo-ref","comboName":"owner"}]},
            {"id":"only","name":"codex-only","models":[{"providerId":"codex","model":"gpt"}]}
        ],
        "modelAliases":{"owner-alias":"nested-owner","chain":"owner-alias","direct-owner":{"provider":"cx","model":"gpt"},"public-alias":"public"},
        "modelComboMappings":[
            {"pattern":"private-*","comboId":"nested","enabled":true},
            {"pattern":"mapped-owner","comboId":"private","enabled":1},
            {"pattern":"ignored?","comboId":"private","enabled":false}
        ]
    })
}

fn run(root: &Value, args: &[&str]) -> (tempfile::TempDir, std::process::Output) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("input.json"), root.to_string()).unwrap();
    fs::write(dir.path().join("key"), "synthetic-omniroute").unwrap();
    let args: Vec<_> = args
        .iter()
        .map(|arg| {
            arg.replace(
                "KEY_REF",
                &format!("file:{}", dir.path().join("key").display()),
            )
        })
        .collect();
    let output = Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--input", "input.json", "--output", "out.toml"])
        .args(args)
        .env("LLMUX_IMPORT_TEST_OMNI_KEY", "synthetic-omniroute")
        .current_dir(dir.path())
        .output()
        .unwrap();
    (dir, output)
}

#[test]
fn retire_omniroute_fallback_overrides_legacy_flags() {
    let (dir, result) = run(
        &fixture(),
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
            "--retire-omniroute-fallback",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let config = RuntimeConfig::load(dir.path().join("out.toml")).unwrap();
    assert!(config
        .models
        .iter()
        .any(|model| model.name.as_ref() == "public"));
    assert!(config.models.iter().all(|model| model.name.as_ref() != "*"));
    assert!(config.deployments.iter().all(|leg| !leg.fallback));
    assert!(!fs::read_to_string(dir.path().join("out.toml"))
        .unwrap()
        .contains("omniroute-fallback"));
}

#[test]
fn openrouter_routes_are_excluded_from_fallback_without_replacements() {
    let mut root = fixture();
    root["providerNodes"] = json!([{"id":"relay","prefix":"proxy","type":"openai-compatible","baseUrl":"https://openrouter.ai/api/v1"}]);
    root["combos"].as_array_mut().unwrap().push(json!({
        "name":"with-router","models":["openrouter/vendor/model","proxy/vendor/model","openai/first"]
    }));
    root["modelAliases"]["router-alias"] = json!("with-router");
    let (dir, result) = run(
        &root,
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = fs::read_to_string(dir.path().join("out.toml")).unwrap();
    let config: toml::Value = toml::from_str(&output).unwrap();
    let models = config["models"].as_array().unwrap();
    let catch_all = models
        .iter()
        .find(|m| m["name"].as_str() == Some("*"))
        .unwrap();
    let excludes = catch_all["exclude"].as_array().unwrap();
    for name in ["openrouter/*", "proxy/*", "with-router", "router-alias"] {
        assert!(
            excludes.iter().any(|value| value.as_str() == Some(name)),
            "missing fallback exclusion {name}"
        );
    }
    let mixed = models
        .iter()
        .find(|m| m["name"].as_str() == Some("with-router"))
        .unwrap();
    assert_eq!(mixed["deployments"].as_array().unwrap().len(), 1);
}

#[test]
fn custom_chat_path_does_not_hide_openrouter_override_from_fallback() {
    let mut root = fixture();
    root["providerNodes"].as_array_mut().unwrap().push(json!({
        "id":"relay","prefix":"proxy","type":"openai-compatible",
        "baseUrl":"https://example.com/v1","chatPath":"/custom/chat"
    }));
    root["providerConnections"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id":"router","provider":"relay","authType":"apikey","apiKey":"synthetic-router",
            "providerSpecificData":{"baseUrl":"https://openrouter.ai/api/v1"}
        }));
    let (dir, result) = run(
        &root,
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let config = RuntimeConfig::load(dir.path().join("out.toml")).unwrap();
    assert!(
        config
            .catch_all_exclude
            .iter()
            .any(|name| name == "proxy/*"),
        "OpenRouter override escaped the catch-all exclusion"
    );
}

#[test]
fn inactive_openrouter_override_does_not_exclude_active_provider_from_fallback() {
    let mut root = fixture();
    root["providerNodes"].as_array_mut().unwrap().push(json!({
        "id":"relay","prefix":"proxy","type":"openai-compatible","baseUrl":"https://example.com/v1"
    }));
    root["providerConnections"].as_array_mut().unwrap().extend([
        json!({"id":"direct","provider":"relay","authType":"apikey","apiKey":"synthetic-active","isActive":true}),
        json!({
            "id":"router","provider":"relay","authType":"apikey","apiKey":"synthetic-inactive","isActive":false,
            "providerSpecificData":{"baseUrl":"https://openrouter.ai/api/v1"}
        }),
    ]);
    let (dir, result) = run(
        &root,
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let config = RuntimeConfig::load(dir.path().join("out.toml")).unwrap();
    assert!(config.catch_all.is_some());
    assert!(
        !config
            .catch_all_exclude
            .iter()
            .any(|name| name == "proxy/*"),
        "inactive OpenRouter override blocked the active provider prefix"
    );
}

#[test]
fn fallback_is_last_and_codex_routes_are_excluded() {
    let (dir, result) = run(
        &fixture(),
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = fs::read_to_string(dir.path().join("out.toml")).unwrap();
    assert!(!text.contains("synthetic-omniroute"));
    let cfg = RuntimeConfig::parse(&text).unwrap();
    let public = &cfg.models[cfg.model_names["public"]];
    let deps: Vec<_> = public
        .deployments
        .iter()
        .map(|idx| &cfg.deployments[idx.0 as usize])
        .collect();
    let fallback = deps.last().unwrap();
    assert!(fallback.fallback);
    assert!(deps[..deps.len() - 1].iter().all(|dep| !dep.fallback));
    let raw: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        raw["models"][0]["deployments"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["fallback"]
            .as_bool(),
        Some(true)
    );
    assert!(deps[..deps.len() - 1]
        .iter()
        .all(|dep| dep.priority < fallback.priority));
    assert_eq!(fallback.upstream_model.as_ref(), "public");
    assert_eq!(fallback.provider.0.as_ref(), "openai_compat");
    assert_eq!(fallback.base_url.to_string(), "http://127.0.0.1:20128/v1");
    assert_eq!(
        cfg.api_keys[&fallback.credential].key.as_ref(),
        "synthetic-omniroute"
    );
    for name in ["owner", "nested-owner"] {
        let model = &cfg.models[cfg.model_names[name]];
        assert!(model
            .deployments
            .iter()
            .all(|idx| cfg.deployments[idx.0 as usize].credential != fallback.credential));
    }
    assert!(!cfg.model_names.contains_key("*"));
    let catch_all = &cfg.models[cfg.catch_all.unwrap()];
    assert_eq!(catch_all.deployments.len(), 1);
    assert!(cfg.deployments[catch_all.deployments[0].0 as usize].fallback);
    assert_eq!(
        cfg.deployments[catch_all.deployments[0].0 as usize]
            .upstream_model
            .as_ref(),
        "*"
    );
    assert_eq!(
        cfg.catch_all_exclude,
        [
            "cfp/moonshotai/kimi-k2.6",
            "cfpd/moonshotai/kimi-k2.6",
            "chain",
            "cloudflare-direct/moonshotai/kimi-k2.6",
            "cloudflare-playground/moonshotai/kimi-k2.6",
            "codex-only",
            "codex/*",
            "cx/*",
            "ddgw/gpt-5.4-mini",
            "direct-owner",
            "duckduckgo-web/ddgw/gpt-5.4-mini",
            "duckduckgo-web/ddgw/gpt-5.6-luna",
            "gpt-5.6-luna",
            "kimi-k2.6",
            "mapped-owner",
            "moonshotai/kimi-k2.6",
            "nested-owner",
            "openrouter/*",
            "owner",
            "owner-alias",
            "private-*"
        ]
    );
}

#[test]
fn exclude_models_drops_dead_routes_and_their_aliases() {
    let mut dead_list = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    std::io::Write::write_all(
        &mut dead_list,
        br#"["public","mapped-owner","owner-alias","owner"]"#,
    )
    .unwrap();
    let mut root = fixture();
    // A live combo with a disabled reference to the dead "owner" must still be
    // advertised: usable:false legs never expand, so they are not dead legs.
    root["combos"].as_array_mut().unwrap().push(json!({
        "id":"surv","name":"survives","models":["openai/first",{"kind":"combo-ref","comboName":"owner","usable":false}]
    }));
    // An alias pointing straight at a combo that only collapses during emit.
    root["modelAliases"]["ghost"] = json!("nested-owner");
    let (dir, result) = run(
        &root,
        &[
            "--omniroute-fallback",
            "http://127.0.0.1:20128/v1",
            "--omniroute-key",
            "KEY_REF",
            "--exclude-models",
            dead_list.path().to_str().unwrap(),
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("public") && stderr.contains("dropped"),
        "{stderr}"
    );
    let cfg =
        RuntimeConfig::parse(&fs::read_to_string(dir.path().join("out.toml")).unwrap()).unwrap();
    for gone in [
        "public",
        "public-alias",
        "mapped-owner",
        "owner-alias",
        "owner",
    ] {
        assert!(!cfg.model_names.contains_key(gone), "{gone}");
    }
    // A dropped route is never served again: it lands in the catch-all
    // exclusion list, and aliases resolving to it (public-alias) or into a
    // dropped mapping are pruned too. A nested combo whose only leg is the
    // excluded "owner" collapses to no deployments and dies with it — and the
    // "chain" alias into it never attaches.
    for collapsed in ["nested-owner", "chain"] {
        assert!(!cfg.model_names.contains_key(collapsed), "{collapsed}");
    }
    for excluded in [
        "public",
        "public-alias",
        "mapped-owner",
        "owner-alias",
        "owner",
        "nested-owner",
    ] {
        assert!(
            cfg.catch_all_exclude.contains(&excluded.to_string()),
            "{excluded}"
        );
    }
    // The catch-all still serves, with the dead names excluded. The disabled
    // reference on "survives" does not count as a dead leg.
    assert!(cfg.catch_all.is_some());
    assert!(!cfg.catch_all_exclude.contains(&"*".to_string()));
    assert!(cfg.model_names.contains_key("survives"));
    // An alias into a combo that collapsed during emit is unreachable too.
    assert!(!cfg.model_names.contains_key("ghost"));
    assert!(cfg.catch_all_exclude.contains(&"ghost".to_string()));
}

#[test]
fn exclude_models_rejects_malformed_lists_without_writing_config() {
    for body in [r#"["ok", 1]"#, r#"{"not":"a list"}"#, "not json", r#"[""]"#] {
        let mut dead_list = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
        std::io::Write::write_all(&mut dead_list, body.as_bytes()).unwrap();
        let (dir, result) = run(
            &fixture(),
            &[
                "--omniroute-fallback",
                "http://127.0.0.1:20128/v1",
                "--omniroute-key",
                "KEY_REF",
                "--exclude-models",
                dead_list.path().to_str().unwrap(),
            ],
        );
        assert!(!result.status.success(), "{body}");
        assert!(!dir.path().join("out.toml").exists(), "{body}");
    }
}

#[test]
fn non_chat_models_are_never_emitted_as_chat_routes() {
    let mut root = fixture();
    root["combos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"emb","name":"embed-only","models":["openai/mistral-embed"]}));
    root["combos"].as_array_mut().unwrap().push(
        json!({"id":"mix","name":"mixed","models":["openai/first","openai/codestral-embed","openai/span-01-lite"]}),
    );
    // OpenRouter-routed ids keep their gateway path in `upstream_model`
    // (`respan/...` legs resolve through the respan node to
    // `openrouter/respan/span-01-lite[:free]`); the leaf is still a reviewed
    // non-chat model, so those legs drop too.
    root["providerNodes"].as_array_mut().unwrap().push(
        json!({"id":"respan-node","prefix":"respan","type":"openai-compatible","apiType":"chat","baseUrl":"https://api.respan.ai/api/v1"}),
    );
    root["providerConnections"].as_array_mut().unwrap().push(
        json!({"id":"respan-conn","provider":"respan-node","authType":"apikey","apiKey":"synthetic-respan"}),
    );
    root["combos"].as_array_mut().unwrap().push(
        json!({"id":"routed","name":"routed","models":["respan/openrouter/respan/span-01-lite","respan/openrouter/respan/span-01-lite:free","respan/gpt-6-luna"]}),
    );
    root["combos"].as_array_mut().unwrap().push(
        json!({"id":"routed-only","name":"routed-only","models":["respan/openrouter/respan/span-01-lite","respan/openrouter/respan/span-01-lite:free"]}),
    );
    let (dir, result) = run(&root, &[]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("embed-only") && stderr.contains("non-chat"),
        "{stderr}"
    );
    // Routed non-chat ids report their full emitted id, not just the leaf.
    assert!(
        stderr.contains("dropped non-chat model openrouter/respan/span-01-lite")
            && stderr.contains("dropped non-chat model openrouter/respan/span-01-lite:free"),
        "{stderr}"
    );
    // A combo whose every leg is non-chat disappears from /v1/models; a mixed
    // combo keeps only its chat legs.
    let cfg =
        RuntimeConfig::parse(&fs::read_to_string(dir.path().join("out.toml")).unwrap()).unwrap();
    assert!(!cfg.model_names.contains_key("embed-only"));
    assert!(!cfg.model_names.contains_key("routed-only"));
    let upstreams: Vec<_> = cfg.models[cfg.model_names["mixed"]]
        .deployments
        .iter()
        .map(|idx| cfg.deployments[idx.0 as usize].upstream_model.as_ref())
        .collect();
    assert_eq!(upstreams, ["first"]);
    let routed: Vec<_> = cfg.models[cfg.model_names["routed"]]
        .deployments
        .iter()
        .map(|idx| cfg.deployments[idx.0 as usize].upstream_model.as_ref())
        .collect();
    assert_eq!(routed, ["gpt-6-luna"]);
}

#[test]
fn rejects_unrepresentable_codex_mapping_without_writing_config() {
    for pattern in ["private-?", "private-*-suffix", "private-**"] {
        let mut root = fixture();
        root["modelComboMappings"][0]["pattern"] = pattern.into();
        let (dir, result) = run(
            &root,
            &[
                "--omniroute-fallback",
                "https://example.com/v1",
                "--omniroute-key",
                "KEY_REF",
            ],
        );
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr)
            .contains("Codex exclusion pattern cannot be represented"));
        assert!(!dir.path().join("out.toml").exists());
    }
}

#[test]
fn validates_fallback_flags_without_exposing_key_values() {
    for args in [
        vec!["--omniroute-fallback", "http://127.0.0.1:20128/v1"],
        vec!["--omniroute-key", "KEY_REF"],
        vec![
            "--omniroute-fallback",
            "https://example.com/v1",
            "--omniroute-key",
            "sensitive-literal",
        ],
        vec![
            "--omniroute-fallback",
            "http://example.com/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
        vec![
            "--omniroute-fallback",
            "https://user:pass@example.com/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
        vec![
            "--omniroute-fallback",
            "https://example.com/v1?query=1",
            "--omniroute-key",
            "KEY_REF",
        ],
        vec![
            "--omniroute-fallback",
            "https://openrouter.ai/api/v1",
            "--omniroute-key",
            "KEY_REF",
        ],
        vec![
            "--omniroute-fallback",
            "https://example.com/v1",
            "--omniroute-key",
            "env:",
        ],
    ] {
        let (dir, result) = run(&fixture(), &args);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("sensitive-literal"));
        assert!(!dir.path().join("out.toml").exists());
    }
}

#[test]
fn no_flags_preserve_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("baseline.toml");
    let secrets = dir.path().join("secrets");
    llmux_import::import(&fixture().to_string(), &out, Some(&secrets)).unwrap();
    let before = fs::read(&out).unwrap();
    fs::remove_file(&out).unwrap();
    fs::remove_dir_all(&secrets).unwrap();
    fs::write(dir.path().join("input.json"), fixture().to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--input", "input.json", "--output", "baseline.toml"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(before, fs::read(&out).unwrap());
}

#[test]
fn fallback_only_import_preserves_env_reference() {
    let (dir, result) = run(
        &json!({}),
        &[
            "--omniroute-fallback",
            "https://example.com/v1",
            "--omniroute-key",
            "env:LLMUX_IMPORT_TEST_OMNI_KEY",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = fs::read_to_string(dir.path().join("out.toml")).unwrap();
    assert!(!text.contains("synthetic-omniroute"));
    let config: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        config["credentials"][0]["key"].as_str(),
        Some("env:LLMUX_IMPORT_TEST_OMNI_KEY")
    );
    assert_eq!(config["models"].as_array().unwrap().len(), 1);
    assert_eq!(config["models"][0]["name"].as_str(), Some("*"));
    assert_eq!(
        config["models"][0]["exclude"].as_array().unwrap(),
        &[
            toml::Value::String("cfp/moonshotai/kimi-k2.6".into()),
            toml::Value::String("cfpd/moonshotai/kimi-k2.6".into()),
            toml::Value::String("cloudflare-direct/moonshotai/kimi-k2.6".into()),
            toml::Value::String("cloudflare-playground/moonshotai/kimi-k2.6".into()),
            toml::Value::String("codex/*".into()),
            toml::Value::String("cx/*".into()),
            toml::Value::String("ddgw/gpt-5.4-mini".into()),
            toml::Value::String("duckduckgo-web/ddgw/gpt-5.4-mini".into()),
            toml::Value::String("duckduckgo-web/ddgw/gpt-5.6-luna".into()),
            toml::Value::String("gpt-5.6-luna".into()),
            toml::Value::String("kimi-k2.6".into()),
            toml::Value::String("moonshotai/kimi-k2.6".into()),
            toml::Value::String("openrouter/*".into()),
        ]
    );
}
