//! `[[free_catalogs]]`: runtime free-model discovery config. The loader reads
//! the discovery cache beside the config file and registers each cached free
//! model as an ordinary free leg; the fetcher (llmux-server) is the only
//! writer of the cache.

use llmux_config::{is_restricted_opencode_free_route, RuntimeConfig};
use llmux_types::{Billing, ProviderKind};

fn base_config(extra: &str) -> String {
    std::env::set_var("LLMUX_FREE_CATALOG_TEST_KEY", "test-secret");
    format!(
        r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_TEST_KEY"]
[[shared_quotas]]
name = "catalog-free"
rpm = 5
[[models]]
name = "static-free"
[[models.deployments]]
id = "static-free"
auth = "none"
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "static-free"
billing = "free"
shared_quota = "catalog-free"
{extra}
"#
    )
}

#[test]
fn opencode_free_routes_are_restricted_across_default_and_compat_paths() {
    let opencode = ProviderKind("opencode".into());
    let compatible = ProviderKind("openai_compat".into());
    for path in ["/inference/openai/v1", "/inference/v1"] {
        let base_url = format!("https://custom.example{path}").parse().unwrap();
        assert!(is_restricted_opencode_free_route(
            &opencode,
            Billing::Free,
            &base_url
        ));
    }

    let hosted = "https://opencode.ai./v1".parse().unwrap();
    assert!(is_restricted_opencode_free_route(
        &compatible,
        Billing::Free,
        &hosted
    ));
    assert!(!is_restricted_opencode_free_route(
        &opencode,
        Billing::Billed,
        &hosted
    ));
    let other = "https://example.invalid/v1".parse().unwrap();
    assert!(!is_restricted_opencode_free_route(
        &compatible,
        Billing::Free,
        &other
    ));
}

fn catalog_block(url: &str) -> String {
    catalog_block_for("zen", "opencode_zen", url)
}

fn kilo_catalog_block(url: &str) -> String {
    catalog_block_for("kilo", "kilo", url)
}

fn catalog_block_for(id: &str, kind: &str, url: &str) -> String {
    format!(
        r#"[[free_catalogs]]
id = "{id}"
kind = "{kind}"
catalog_url = "{url}"
shared_quota = "catalog-free"
"#
    )
}

#[test]
fn a_valid_free_catalog_spec_loads_with_defaults() {
    let config = RuntimeConfig::parse(&base_config(&catalog_block(
        "https://opencode.ai/inference/v1/models",
    )))
    .unwrap();
    let spec = config
        .free_catalogs
        .iter()
        .find(|spec| spec.id.as_ref() == "zen")
        .expect("free catalog spec");
    assert_eq!(spec.kind, llmux_config::FreeCatalogKind::OpenCodeZen);
    assert_eq!(spec.prefix.as_ref(), "opencode");
    assert_eq!(spec.poll_interval.as_secs(), 3600);
}

#[test]
fn kilo_defaults_resolve_the_public_catalog_and_gateway() {
    let config = RuntimeConfig::parse(&base_config(
        r#"[[free_catalogs]]
id = "kilo"
kind = "kilo"
shared_quota = "catalog-free"
"#,
    ))
    .unwrap();
    let spec = config
        .free_catalogs
        .iter()
        .find(|spec| spec.id.as_ref() == "kilo")
        .expect("free catalog spec");
    assert_eq!(
        spec.catalog_url.as_str(),
        "https://ai-gateway.kilo.ai/api/v1/models"
    );
}

#[test]
fn an_unknown_kind_is_rejected() {
    let input = base_config(
        r#"[[free_catalogs]]
id = "bad"
kind = "freemodel"
shared_quota = "catalog-free"
"#,
    );
    let err = RuntimeConfig::parse(&input).err().expect("must reject");
    assert!(err.to_string().contains("kind"), "{err}");
}

#[test]
fn openrouter_catalog_urls_are_rejected() {
    for url in [
        "https://openrouter.ai/api/v1/models",
        "https://www.openrouter.ai/api/v1/models",
    ] {
        let input = base_config(&catalog_block(url));
        let err = RuntimeConfig::parse(&input)
            .err()
            .unwrap_or_else(|| panic!("{url} must be rejected"));
        assert!(err.to_string().contains("openrouter"), "{err}");
    }
}

#[test]
fn a_non_https_non_loopback_catalog_url_is_rejected() {
    let input = base_config(&catalog_block("http://192.0.2.1/models"));
    let err = RuntimeConfig::parse(&input).err().expect("must reject");
    assert!(err.to_string().contains("catalog_url"), "{err}");
}

fn write_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn write_config(dir: &tempfile::TempDir, extra: &str) -> std::path::PathBuf {
    let path = dir.path().join("llmux.toml");
    std::fs::write(&path, base_config(extra)).unwrap();
    path
}

fn write_cache(dir: &tempfile::TempDir, cache: serde_json::Value) {
    std::fs::write(
        dir.path().join("llmux-free-catalogs.json"),
        serde_json::to_vec(&cache).unwrap(),
    )
    .unwrap();
}

fn cache_with_catalog(id: &str, models: serde_json::Value) -> serde_json::Value {
    let mut catalogs = serde_json::Map::new();
    catalogs.insert(
        id.to_owned(),
        serde_json::json!({
            "fetched_at": "2000-01-01T00:00:00Z",
            "models": models,
        }),
    );
    serde_json::json!({
        "catalogs": catalogs
    })
}

#[test]
fn cached_opencode_entries_are_ignored_while_kilo_entries_load() {
    let dir = write_dir();
    let extra = format!(
        "{}{}",
        catalog_block("https://opencode.ai/inference/v1/models"),
        kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models")
    );
    let path = write_config(&dir, &extra);
    let mut catalogs = serde_json::Map::new();
    catalogs.insert(
        "zen".to_owned(),
        cache_with_catalog(
            "zen",
            serde_json::json!([
                {"upstream_id": "restricted-synthetic", "max_context": 200000, "expires_at": null}
            ]),
        )["catalogs"]["zen"]
            .clone(),
    );
    catalogs.insert(
        "kilo".to_owned(),
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "eligible-synthetic", "max_context": 200000, "expires_at": null}
            ]),
        )["catalogs"]["kilo"]
            .clone(),
    );
    write_cache(&dir, serde_json::json!({"catalogs": catalogs}));
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(!config
        .model_names
        .contains_key("opencode-restricted-synthetic"));
    let index = *config.model_names.get("kilo-eligible-synthetic").unwrap();
    let deployments = &config.models[index].deployments;
    assert_eq!(deployments.len(), 1);
    let deployment = &config.deployments[deployments[0].0 as usize];
    assert_eq!(deployment.upstream_model.as_ref(), "eligible-synthetic");
    assert_eq!(deployment.billing, llmux_types::Billing::Free);
    assert_eq!(
        deployment.shared_quota.as_ref().map(AsRef::as_ref),
        Some("catalog-free")
    );
    assert!(!deployment.balance_consuming);
}

#[test]
fn a_static_model_with_the_generated_name_wins() {
    let dir = write_dir();
    let extra = format!(
        r#"[[models]]
name = "kilo-synthetic-chat"
[[models.deployments]]
id = "kilo-synthetic-chat"
auth = "none"
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "synthetic-chat"
billing = "free"
shared_quota = "catalog-free"
{}"#,
        kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models")
    );
    let path = write_config(&dir, &extra);
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "synthetic-chat", "max_context": 200000, "expires_at": null}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("kilo-synthetic-chat").unwrap();
    // One leg only: the static one, not a duplicate generated leg.
    assert_eq!(config.models[index].deployments.len(), 1);
}

#[test]
fn an_expired_cache_entry_is_not_registered() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "expired-synthetic", "max_context": 200000, "expires_at": "2000-01-01T00:00:00Z"}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(!config.model_names.contains_key("kilo-expired-synthetic"));
}

#[test]
fn a_malformed_cache_registers_nothing_and_never_breaks_the_load() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    std::fs::write(dir.path().join("llmux-free-catalogs.json"), b"{not json").unwrap();
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(config.model_names.contains_key("static-free"));
    assert!(!config.model_names.contains_key("kilo-synthetic-chat"));
}

#[test]
fn cached_caps_land_on_the_generated_leg_quota() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null,
                 "minute_limit": 10, "daily_limit": 500}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("kilo-big-pickle").unwrap();
    let deployment = &config.deployments[config.models[index].deployments[0].0 as usize];
    assert_eq!(
        deployment.quota.rpm,
        Some(10),
        "the catalog's minute cap must become the leg's sliding rpm window"
    );
    assert_eq!(
        deployment.quota.fixed.len(),
        1,
        "the daily cap is one fixed window, not a second mechanism"
    );
    let window = deployment.quota.fixed[0];
    assert_eq!(window.unit, llmux_types::FixedUnit::Requests);
    assert_eq!(window.max, 500);
    assert_eq!(window.span_secs, 86_400);
    assert_eq!(
        window.anchor,
        std::time::SystemTime::UNIX_EPOCH,
        "an epoch anchor puts every boundary on UTC midnight"
    );
    assert_eq!(window.price, None);
    assert_eq!(
        deployment.quota.park_at_percent, 100,
        "a discovered cap keeps the default parking level"
    );
}

#[test]
fn an_uncapped_cache_entry_keeps_the_default_quota() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    // The cache a 2026-12-17 catalog writes: no cap fields at all.
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("kilo-big-pickle").unwrap();
    let deployment = &config.deployments[config.models[index].deployments[0].0 as usize];
    assert_eq!(deployment.quota, llmux_types::QuotaSpec::default());
}

#[test]
fn a_zero_cap_in_the_cache_never_becomes_a_zero_budget() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    // A hand-edited or old cache can carry a stated zero; zero means "no cap
    // stated", and a zero budget would park the leg on its first request.
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null,
                 "minute_limit": 0, "daily_limit": 0}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("kilo-big-pickle").unwrap();
    let deployment = &config.deployments[config.models[index].deployments[0].0 as usize];
    assert_eq!(deployment.quota, llmux_types::QuotaSpec::default());
}

fn write_cache_raw(dir: &tempfile::TempDir, cache: serde_json::Value) {
    std::fs::write(
        dir.path().join("llmux-free-catalogs.json"),
        serde_json::to_vec(&cache).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_future_expiry_rides_on_the_generated_deployment() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "synthetic-chat", "max_context": 200000, "expires_at": "2999-01-01T00:00:00Z"}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("kilo-synthetic-chat").unwrap();
    let deployment = &config.deployments[config.models[index].deployments[0].0 as usize];
    assert!(
        deployment.expires_at.is_some(),
        "the offer expiry must ride on the leg so it goes ineligible at its instant"
    );
}

#[test]
fn a_credential_backed_catalog_generates_a_valid_deployment() {
    std::env::set_var("LLMUX_FREE_CATALOG_PROVIDER_KEY", "provider-secret");
    let dir = write_dir();
    let extra = r#"[[credentials]]
id = "provider-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FREE_CATALOG_PROVIDER_KEY"
[[free_catalogs]]
id = "kilo"
kind = "kilo"
catalog_url = "https://ai-gateway.kilo.ai/api/v1/models"
credential = "provider-key"
shared_quota = "catalog-free"
"#;
    let path = write_config(&dir, extra);
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "credentialed-synthetic", "max_context": 200000, "expires_at": null}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path)
        .unwrap_or_else(|err| panic!("a credentialed catalog must load: {err}"));
    assert!(config
        .model_names
        .contains_key("kilo-credentialed-synthetic"));
}

#[test]
fn a_generated_name_colliding_with_a_static_alias_is_skipped() {
    let dir = write_dir();
    let extra = format!(
        r#"[[models]]
name = "static-aliased"
aliases = ["kilo-synthetic-chat"]
[[models.deployments]]
id = "static-aliased"
auth = "none"
provider = "openai_compat"
base_url = "https://example.invalid/v1"
upstream_model = "static-aliased"
billing = "free"
shared_quota = "catalog-free"
{}"#,
        kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models")
    );
    let path = write_config(&dir, &extra);
    write_cache(
        &dir,
        cache_with_catalog(
            "kilo",
            serde_json::json!([
                {"upstream_id": "synthetic-chat", "max_context": 200000, "expires_at": null}
            ]),
        ),
    );
    let config = RuntimeConfig::load(&path)
        .unwrap_or_else(|err| panic!("an alias collision must be skipped, not fatal: {err}"));
    assert!(config.model_names.contains_key("static-aliased"));
    assert_eq!(
        config.models[*config.model_names.get("kilo-synthetic-chat").unwrap()]
            .deployments
            .len(),
        1
    );
}

#[test]
fn a_cache_written_for_another_source_registers_nothing() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &kilo_catalog_block("https://ai-gateway.kilo.ai/api/v1/models"),
    );
    write_cache_raw(
        &dir,
        serde_json::json!({
            "catalogs": {
                "kilo": {
                    "fetched_at": "2000-01-01T00:00:00Z",
                    "source": "opencode:https://opencode.ai/inference/v1/models",
                    "models": [
                        {"upstream_id": "synthetic-chat", "max_context": 200000, "expires_at": null}
                    ]
                }
            }
        }),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(
        !config.model_names.contains_key("kilo-synthetic-chat"),
        "another source's cache must never register"
    );
}

#[test]
fn openrouter_is_rejected_through_case_trailing_dot_and_base_url() {
    for url in [
        "https://WWW.OPENROUTER.AI/api/v1/models",
        "https://openrouter.ai./api/v1/models",
        "https://OpenRouter.AI/api/v1/models",
    ] {
        let dir = write_dir();
        let path = write_config(&dir, &catalog_block(url));
        let err = RuntimeConfig::load(&path).err().unwrap_or_else(|| {
            panic!("{url} must be rejected as openrouter");
        });
        assert!(
            format!("{err:?}").contains("openrouter"),
            "{url}: unexpected error {err:?}"
        );
    }
}

#[test]
fn orcarouter_public_package_resolves_its_own_defaults_for_a_keyed_catalog() {
    // Each test process resolves the credential reference on its own.
    std::env::set_var("LLMUX_FREE_CATALOG_TEST_KEY", "orca-test-key");
    let dir = write_dir();
    let path = write_config(
        &dir,
        r#"[[credentials]]
id = "orca-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_FREE_CATALOG_TEST_KEY"
[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
credential = "orca-key"
shared_quota = "catalog-free"
"#,
    );
    write_cache(
        &dir,
        serde_json::json!({
            "catalogs": {
                "orca": {
                    "fetched_at": "2026-12-17T00:00:00Z",
                    "models": [
                        {"upstream_id": "deepseek/deepseek-v4.1-flash-1214-free",
                         "max_context": null, "expires_at": null}
                    ],
                }
            }
        }),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let spec = config
        .free_catalogs
        .iter()
        .find(|spec| spec.id.as_ref() == "orca")
        .expect("free catalog spec");
    assert_eq!(spec.kind.as_str(), "orcarouter_free");
    assert_eq!(
        spec.catalog_url.as_str(),
        "https://api.orcarouter.ai/api/free-package/public"
    );
    assert_eq!(spec.prefix.as_ref(), "orcarouter");
    assert_eq!(spec.provider.0.as_ref(), "openai_compat");
    assert_eq!(spec.credential.as_deref(), Some("orca-key"));
    // The kind's own gateway is what the discovered leg dials, so an
    // operator declares the kind, the credential and the shared quota.
    let index = *config
        .model_names
        .get("orcarouter-deepseek-deepseek-v4.1-flash-1214-free")
        .expect("discovered model registered");
    let deployment = &config.deployments[config.models[index].deployments[0].0 as usize];
    assert_eq!(
        deployment.base_url.to_string(),
        "https://api.orcarouter.ai/v1"
    );
    assert_eq!(deployment.billing, llmux_types::Billing::Free);
    // A keyed leg keeps the provider alias the catalog published, slashes
    // and all: the rewritten model is the upstream's own id.
    assert_eq!(deployment.credential.as_ref(), "orca-key");
    assert_eq!(
        deployment.upstream_model.as_ref(),
        "deepseek/deepseek-v4.1-flash-1214-free"
    );
}

#[test]
fn orcarouter_free_catalog_needs_a_credential_on_the_default_gateway() {
    // The free package is readable anonymously, but every inference call on
    // api.orcarouter.ai needs a bearer key. Registering anonymous legs there
    // would list model names buyers can see and never call. A trailing dot or
    // an upper-case host names the same DNS host, so neither may slip past.
    let variants = [
        ("", "the default gateway"),
        (
            "base_url = \"https://api.orcarouter.ai/v1\"\n",
            "an explicit default gateway",
        ),
        (
            "base_url = \"https://API.ORCAROUTER.AI/v1\"\n",
            "an upper-case default gateway host",
        ),
        (
            "base_url = \"https://api.orcarouter.ai.:443/v1\"\n",
            "a trailing-dot default gateway host",
        ),
    ];
    for (line, what) in variants {
        let input = base_config(&format!(
            r#"[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
{line}shared_quota = "catalog-free"
"#
        ));
        let err = RuntimeConfig::parse(&input).err().unwrap_or_else(|| {
            panic!("a credential-less orcarouter_free catalog aimed at {what} must be rejected")
        });
        assert!(err.to_string().contains("credential"), "{what}: {err}");
    }
}

#[test]
fn an_unkeyed_orcarouter_catalog_may_point_legs_at_another_gateway() {
    // A gateway an operator runs owns its own auth policy, so only the
    // default OrcaRouter gateway is known to require a bearer key.
    let input = base_config(
        r#"[[free_catalogs]]
id = "orca"
kind = "orcarouter_free"
base_url = "http://127.0.0.1:8080/v1"
shared_quota = "catalog-free"
"#,
    );
    RuntimeConfig::parse(&input).expect("a loopback gateway may accept anonymous calls");
}

#[test]
fn a_free_catalog_base_url_on_openrouter_is_rejected() {
    let dir = write_dir();
    let extra = r#"[[free_catalogs]]
id = "zen"
kind = "opencode_zen"
catalog_url = "https://opencode.ai/inference/v1/models"
base_url = "https://openrouter.ai/api/v1"
shared_quota = "catalog-free"
"#;
    let path = write_config(&dir, extra);
    let err = RuntimeConfig::load(&path).err().unwrap_or_else(|| {
        panic!("an openrouter base_url must be rejected");
    });
    assert!(
        format!("{err:?}").contains("openrouter"),
        "unexpected error {err:?}"
    );
}
