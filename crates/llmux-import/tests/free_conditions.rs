use llmux_config::RuntimeConfig;
use llmux_import::ImportOptions;
use llmux_types::Billing;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::time::{Duration, SystemTime};

/// `2026-12-16T00:00:00Z` — conservative start-of-day cutoff because packet.ai
/// does not state the exact promo end time or timezone.
const PACKET_PROMO_END_S: u64 = 1_797_379_200;

fn fixture() -> Value {
    json!({
        "provider_nodes": [
            {"id":"node-freemodel","type":"openai-compatible","prefix":"fm","api_type":"chat","base_url":"https://freemodel.in/v1","chat_path":"","custom_headers_json":"{}"},
            {"id":"node-cohere","type":"openai-compatible","prefix":"coh","api_type":"chat","base_url":"https://api.cohere.ai/compatibility/v1","chat_path":"","custom_headers_json":"{}"},
            {"id":"node-packet","type":"openai-compatible","prefix":"pk","api_type":"chat","base_url":"https://api.packet.ai/v1","chat_path":"","custom_headers_json":"{}"},
            {"id":"node-samba","type":"openai-compatible","prefix":"sb","api_type":"chat","base_url":"https://api.sambanova.ai/v1","chat_path":"","custom_headers_json":"{}"},
            {"id":"node-evil","type":"openai-compatible","prefix":"ev","api_type":"chat","base_url":"https://openrouter.ai.evil.com/v1","chat_path":"","custom_headers_json":"{}"}
        ],
        "provider_connections": [
            {"id":"or","provider":"openrouter","auth_type":"apikey","is_active":1,"api_key":"test-or-secret","priority":0},
            {"id":"kiloanon","provider":"kilo","auth_type":"none","is_active":1,"priority":0},
            {"id":"fmc","provider":"node-freemodel","auth_type":"apikey","is_active":1,"api_key":"test-fm-secret","priority":0},
            {"id":"cohc","provider":"node-cohere","auth_type":"apikey","is_active":1,"api_key":"test-coh-secret","priority":0},
            {"id":"pkc","provider":"node-packet","auth_type":"apikey","is_active":1,"api_key":"test-pk-secret","priority":0},
            {"id":"sbc","provider":"node-samba","auth_type":"apikey","is_active":1,"api_key":"test-sb-secret","priority":0},
            {"id":"evc","provider":"node-evil","auth_type":"apikey","is_active":1,"api_key":"test-ev-secret","priority":0}
        ],
        "combos": [
            {"id":"c1","name":"free-mix","data":{"name":"free-mix","strategy":"priority","models":[
                {"kind":"model","providerId":"openrouter","model":"google/test-model:free","connectionId":"or"},
                {"kind":"model","providerId":"openrouter","model":"openai/paid-model","connectionId":"or"},
                {"kind":"model","providerId":"kilo","model":"minimax/minimax-m2.1","connectionId":"kiloanon"},
                {"kind":"model","providerId":"node-freemodel","model":"claude-fable-5","connectionId":"fmc"},
                {"kind":"model","providerId":"node-cohere","model":"command-a","connectionId":"cohc"},
                {"kind":"model","providerId":"node-cohere","model":"command-r","connectionId":"cohc"},
                {"kind":"model","providerId":"node-packet","model":"nvidia/DeepSeek-V4.1-Flash-NVFP4","connectionId":"pkc"},
                {"kind":"model","providerId":"node-samba","model":"gpt-oss-120b","connectionId":"sbc"},
                {"kind":"model","providerId":"node-evil","model":"x/evil-model:free","connectionId":"evc"}
            ]}}
        ],
        "api_keys": [{"id":"client","key":"test-db-client-secret","is_active":1,"allowed_models":[]}],
        "model_combo_mappings": [],
        "key_value": []
    })
}

fn import(free_providers: &[(&str, &str)]) -> RuntimeConfig {
    import_fixture(&fixture(), free_providers)
}

fn import_fixture(dump: &Value, free_providers: &[(&str, &str)]) -> RuntimeConfig {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("llmux.toml");
    let free = dir.path().join("free-providers.json");
    let entries: Vec<Value> = free_providers
        .iter()
        .map(|(provider, evidence)| json!({"provider":provider,"evidence":evidence}))
        .collect();
    fs::write(&free, serde_json::to_string(&entries).unwrap()).unwrap();
    llmux_import::import_with_options(
        &dump.to_string(),
        &output,
        None,
        &ImportOptions {
            free_providers: Some(&free),
            ..ImportOptions::default()
        },
    )
    .unwrap();
    RuntimeConfig::load(&output).unwrap()
}

fn by_model(config: &RuntimeConfig) -> HashMap<String, &llmux_types::Deployment> {
    config
        .deployments
        .iter()
        .map(|dep| (dep.upstream_model.to_string(), dep))
        .collect()
}

#[test]
fn openrouter_free_and_paid_variants_are_not_imported() {
    let config = import(&[]);
    let deps = by_model(&config);
    assert!(!deps.contains_key("google/test-model:free"));
    assert!(!deps.contains_key("openai/paid-model"));
    assert!(!config.shared_quotas.contains_key("openrouter-free"));
}

#[test]
fn kilo_anonymous_legs_get_the_documented_hourly_bound() {
    let config = import(&[]);
    let deps = by_model(&config);
    let anon = deps["minimax/minimax-m2.1"];
    assert_eq!(anon.billing, Billing::Free);
    // Documented 200 requests/hour/IP is approximated as rpm=3 until hourly
    // windows exist; the allowance is per IP, so anonymous legs bind a shared
    // family scoped by provider + base URL.
    assert_eq!(anon.shared_quota.as_deref(), Some("kilo-anonymous"));
    assert_eq!(config.shared_quotas["kilo-anonymous"].rpm, Some(3));
}

#[test]
fn key_gated_free_legs_get_caps_only_with_evidence() {
    // Without --free-providers evidence a key-gated host stays billed and gets
    // no free-tier cap — the same key could be on a paid plan.
    let config = import(&[]);
    let deps = by_model(&config);
    assert_eq!(deps["claude-fable-5"].billing, Billing::Billed);
    assert_eq!(deps["claude-fable-5"].quota.rpm, None);
    assert_eq!(deps["claude-fable-5"].shared_quota, None);

    let config = import(&[
        (
            "freemodel.in",
            "Free plan 1M tok/30d + 30 RPM / 400K TPM, per account docs",
        ),
        (
            "api.cohere.ai",
            "trial 1,000 calls/month, Command A family 20 RPM per docs",
        ),
        (
            "api.packet.ai",
            "$0 promo until 2026-12-16 per tokenfactory page",
        ),
        (
            "api.sambanova.ai",
            "free tier 20 RPM / 20 RPD / 200K TPD per docs",
        ),
    ]);
    let deps = by_model(&config);
    // Each provider's documented tier cap is per account, so the legs bind
    // one named family per row instead of carrying per-leg quota fields.
    let fm = deps["claude-fable-5"];
    assert_eq!(fm.billing, Billing::Free);
    assert_eq!(fm.shared_quota.as_deref(), Some("freemodel-free"));
    assert_eq!(config.shared_quotas["freemodel-free"].rpm, Some(30));
    assert_eq!(config.shared_quotas["freemodel-free"].tpm, Some(400_000));
    assert_eq!(config.shared_quotas["freemodel-free"].tpd, Some(33_333));
    let cohere = deps["command-a"];
    assert_eq!(cohere.shared_quota.as_deref(), Some("cohere-trial"));
    assert_eq!(config.shared_quotas["cohere-trial"].rpm, Some(20));
    // [C1] covers the Command A family only — a `command-r` leg on the same
    // host keeps no free-tier cap.
    assert_eq!(deps["command-r"].shared_quota, None);
    assert_eq!(deps["command-r"].quota.rpm, None);
    let samba = deps["gpt-oss-120b"];
    assert_eq!(samba.shared_quota.as_deref(), Some("sambanova-free"));
    assert_eq!(config.shared_quotas["sambanova-free"].rpm, Some(20));
    assert_eq!(config.shared_quotas["sambanova-free"].rpd, Some(20));
    assert_eq!(config.shared_quotas["sambanova-free"].tpd, Some(200_000));
}

#[test]
fn hosts_containing_a_table_row_as_substring_do_not_match() {
    // `openrouter.ai.evil.com` contains `openrouter.ai` but is a different
    // host: no `:free` free-by-definition, no documented caps.
    let config = import(&[]);
    let deps = by_model(&config);
    let evil = deps["x/evil-model:free"];
    assert_eq!(evil.billing, Billing::Billed);
    assert_eq!(evil.quota.rpm, None);
}

#[test]
fn header_authenticated_connections_are_not_anonymous() {
    // A custom node with `authType = "none"` but an `Authorization` custom
    // header is authenticated upstream, not per-IP anonymous — neither
    // free-by-definition billing nor the anonymous cap applies.
    let mut dump = fixture();
    dump["provider_nodes"].as_array_mut().unwrap().push(json!(
        {"id":"node-kilokeyed","type":"openai-compatible","prefix":"kk","api_type":"chat","base_url":"https://ai-gateway.kilo.ai/v1","chat_path":"","custom_headers_json":"{\"Authorization\":\"Bearer test-kilo-header\"}"}
    ));
    dump["provider_connections"]
        .as_array_mut()
        .unwrap()
        .push(json!(
            {"id":"kkc","provider":"node-kilokeyed","auth_type":"none","is_active":1,"priority":0}
        ));
    dump["combos"][0]["data"]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!(
            {"kind":"model","providerId":"node-kilokeyed","model":"minimax/keyed-model","connectionId":"kkc"}
        ));
    let config = import_fixture(&dump, &[]);
    let deps = by_model(&config);
    let keyed = deps["minimax/keyed-model"];
    assert_eq!(keyed.billing, Billing::Billed);
    assert_eq!(keyed.quota.rpm, None);
}

#[test]
fn any_custom_header_makes_a_credentialess_connection_authenticated() {
    // Non-standard auth headers (cookie, session, auth-token) authenticate
    // upstream just like Authorization — a per-IP anonymous offer never
    // applies to a leg carrying custom headers at all.
    for (index, header) in ["X-Auth-Token", "Cookie", "X-Session"].iter().enumerate() {
        let mut dump = fixture();
        dump["provider_nodes"].as_array_mut().unwrap().push(json!(
            {"id":format!("node-h{index}"),"type":"openai-compatible","prefix":format!("h{index}"),"api_type":"chat","base_url":"https://ai-gateway.kilo.ai/v1","chat_path":"","custom_headers_json":format!("{{\"{header}\":\"test-value\"}}")}
        ));
        dump["provider_connections"]
            .as_array_mut()
            .unwrap()
            .push(json!(
                {"id":format!("h{index}c"),"provider":format!("node-h{index}"),"auth_type":"none","is_active":1,"priority":0}
            ));
        dump["combos"][0]["data"]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!(
                {"kind":"model","providerId":format!("node-h{index}"),"model":format!("minimax/h{index}-model"),"connectionId":format!("h{index}c")}
            ));
        let config = import_fixture(&dump, &[]);
        let deps = by_model(&config);
        let leg = deps[&format!("minimax/h{index}-model")];
        assert_eq!(leg.billing, Billing::Billed, "{header}");
        assert_eq!(leg.quota.rpm, None, "{header}");
    }
}

#[test]
fn free_legs_on_two_credentials_share_one_account_cap() {
    // Two Cohere credentials bind the same family name, but the quota is
    // scoped to the credential, so each account keeps its own window.
    let mut dump = fixture();
    dump["provider_connections"]
        .as_array_mut()
        .unwrap()
        .push(json!(
            {"id":"cohc2","provider":"node-cohere","auth_type":"apikey","is_active":1,"api_key":"test-coh2-secret","priority":0}
        ));
    dump["combos"][0]["data"]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!(
            {"kind":"model","providerId":"node-cohere","model":"command-a-second","connectionId":"cohc2"}
        ));
    let config = import_fixture(&dump, &[("api.cohere.ai", "Cohere trial plan")]);
    // One family row for every bound leg, never one per deployment —
    // cohere-trial + kilo-anonymous (the fixture's anonymous leg).
    assert_eq!(config.shared_quotas.len(), 2);
    assert_eq!(config.shared_quotas["cohere-trial"].rpm, Some(20));
    let deps = by_model(&config);
    assert_eq!(
        deps["command-a"].shared_quota.as_deref(),
        Some("cohere-trial")
    );
    assert_eq!(
        deps["command-a-second"].shared_quota.as_deref(),
        Some("cohere-trial")
    );
}

#[test]
fn time_boxed_free_legs_get_expires_at() {
    let config = import(&[(
        "api.packet.ai",
        "$0 promo until 2026-12-16 per tokenfactory page",
    )]);
    let deps = by_model(&config);
    let packet = deps["nvidia/DeepSeek-V4.1-Flash-NVFP4"];
    assert_eq!(packet.billing, Billing::Free);
    let end = SystemTime::UNIX_EPOCH + Duration::from_secs(PACKET_PROMO_END_S);
    assert_eq!(packet.expires_at, Some(end));
    // A billed leg on the same host keeps working after the promo — no stamp.
    let config = import(&[]);
    let deps = by_model(&config);
    let billed = deps["nvidia/DeepSeek-V4.1-Flash-NVFP4"];
    assert_eq!(billed.billing, Billing::Billed);
    assert_eq!(billed.expires_at, None);
}

/// Groq's Free plan publishes per-model organization limits; for
/// `qwen/qwen3.8-27b` they are 10 RPM, 100 RPD, 8K TPM and 200K TPD [R1].
/// A Groq key the evidence names as free carries that cap, so its free leg
/// states an allowance and keeps its free-only rank.
#[test]
fn free_groq_leg_states_the_documented_free_plan_cap() {
    let dump = json!({
        "provider_connections": [
            {"id":"groqc","provider":"groq","auth_type":"apikey","is_active":1,"api_key":"test-groq-secret","priority":0}
        ],
        "combos": [
            {"id":"c1","name":"groq-free","data":{"name":"groq-free","strategy":"priority","models":[
                {"kind":"model","providerId":"groq","model":"qwen/qwen3.8-27b","connectionId":"groqc"},
                {"kind":"model","providerId":"groq","model":"qwen/qwen3.8-27b-preview","connectionId":"groqc"}
            ]}}
        ],
        "api_keys": [{"id":"client","key":"test-db-client-secret","is_active":1,"allowed_models":[]}],
        "model_combo_mappings": [],
        "key_value": []
    });
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("llmux.toml");
    let free = dir.path().join("free-providers.json");
    fs::write(
        &free,
        json!([{"provider":"groqc","kind":"connection","evidence":"Groq Free plan"}]).to_string(),
    )
    .unwrap();
    llmux_import::import_with_options(
        &dump.to_string(),
        &output,
        None,
        &ImportOptions {
            free_providers: Some(&free),
            ..ImportOptions::default()
        },
    )
    .unwrap();
    let config = RuntimeConfig::load(&output).unwrap();
    let deps = by_model(&config);
    let groq = deps["qwen/qwen3.8-27b"];
    assert_eq!(groq.billing, Billing::Free);
    assert_eq!(
        (
            groq.quota.rpm,
            groq.quota.rpd,
            groq.quota.tpm,
            groq.quota.tpd
        ),
        (Some(10), Some(100), Some(8_000), Some(200_000))
    );
    // The Free Plan row is per model: a lookalike id gets no borrowed cap.
    let lookalike = deps["qwen/qwen3.8-27b-preview"];
    assert_eq!(
        (
            lookalike.quota.rpm,
            lookalike.quota.tpm,
            lookalike.quota.tpd
        ),
        (None, None, None)
    );
}
