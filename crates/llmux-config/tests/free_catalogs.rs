//! `[[free_catalogs]]`: runtime free-model discovery config. The loader reads
//! the discovery cache beside the config file and registers each cached free
//! model as an ordinary free leg; the fetcher (llmux-server) is the only
//! writer of the cache.

use llmux_config::RuntimeConfig;

fn base_config(extra: &str) -> String {
    std::env::set_var("LLMUX_FREE_CATALOG_TEST_KEY", "test-secret");
    format!(
        r#"[server]
client_keys = ["env:LLMUX_FREE_CATALOG_TEST_KEY"]
[[shared_quotas]]
name = "opencode-free"
rpm = 5
[[models]]
name = "static-free"
[[models.deployments]]
id = "static-free"
auth = "none"
provider = "opencode"
upstream_model = "static-free"
billing = "free"
shared_quota = "opencode-free"
{extra}
"#
    )
}

fn catalog_block(url: &str) -> String {
    format!(
        r#"[[free_catalogs]]
id = "zen"
kind = "opencode_zen"
catalog_url = "{url}"
shared_quota = "opencode-free"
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
shared_quota = "opencode-free"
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
shared_quota = "opencode-free"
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

fn cache_with(models: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "catalogs": {
            "zen": {
                "fetched_at": "2026-12-16T00:00:00Z",
                "models": models,
            }
        }
    })
}

#[test]
fn cached_free_models_load_as_free_legs() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &catalog_block("https://opencode.ai/inference/v1/models"),
    );
    write_cache(
        &dir,
        cache_with(serde_json::json!([
            {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null}
        ])),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config
        .model_names
        .get("opencode-big-pickle")
        .expect("discovered model registered");
    let deployments = &config.models[index].deployments;
    assert_eq!(deployments.len(), 1);
    let deployment = &config.deployments[deployments[0].0 as usize];
    assert_eq!(deployment.upstream_model.as_ref(), "big-pickle");
    assert_eq!(deployment.billing, llmux_types::Billing::Free);
    assert_eq!(
        deployment.shared_quota.as_ref().map(AsRef::as_ref),
        Some("opencode-free")
    );
}

#[test]
fn a_static_model_with_the_generated_name_wins() {
    let dir = write_dir();
    let extra = format!(
        r#"[[models]]
name = "opencode-big-pickle"
[[models.deployments]]
id = "opencode-big-pickle"
auth = "none"
provider = "opencode"
upstream_model = "big-pickle"
billing = "free"
shared_quota = "opencode-free"
{}"#,
        catalog_block("https://opencode.ai/inference/v1/models")
    );
    let path = write_config(&dir, &extra);
    write_cache(
        &dir,
        cache_with(serde_json::json!([
            {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": null}
        ])),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    let index = *config.model_names.get("opencode-big-pickle").unwrap();
    // One leg only: the static one, not a duplicate generated leg.
    assert_eq!(config.models[index].deployments.len(), 1);
}

#[test]
fn an_expired_cache_entry_is_not_registered() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &catalog_block("https://opencode.ai/inference/v1/models"),
    );
    write_cache(
        &dir,
        cache_with(serde_json::json!([
            {"upstream_id": "big-pickle", "max_context": 200000, "expires_at": "2000-01-01T00:00:00Z"}
        ])),
    );
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(!config.model_names.contains_key("opencode-big-pickle"));
}

#[test]
fn a_malformed_cache_registers_nothing_and_never_breaks_the_load() {
    let dir = write_dir();
    let path = write_config(
        &dir,
        &catalog_block("https://opencode.ai/inference/v1/models"),
    );
    std::fs::write(dir.path().join("llmux-free-catalogs.json"), b"{not json").unwrap();
    let config = RuntimeConfig::load(&path).unwrap();
    assert!(config.model_names.contains_key("static-free"));
    assert!(!config.model_names.contains_key("opencode-big-pickle"));
}
