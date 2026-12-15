//! `cargo xtask supply-lint <config>...`: the two billing checks
//! WO-SUPPLY-REPAIR M asks CI to fail on.
//!
//! 1. A leg whose `billing` contradicts the class its provider's own
//!    metadata states for the model. A free marker on a model the provider
//!    calls paid or subscription-only advertises supply that can only
//!    answer a billing error.
//! 2. A model name a free-only key's list advertises that has no free leg
//!    for it, so the advertisement promises supply the configuration does
//!    not have.
//!
//! Both are computed by `llmux-config` from the config alone; the doctor
//! reports the same findings on a running deployment, where the config is
//! not in this repository. This lint runs on the configs that are.

use llmux_config::ConfigInventory;
use llmux_types::Billing;

/// What a config fails the lint for. Empty when it passes.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub config: String,
    pub kind: Kind,
    pub detail: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    /// M (1): a leg's billing contradicts the provider metadata.
    BillingDisagrees,
    /// M (2): an advertised name with no free leg.
    AdvertisedWithoutFreeLeg,
}

/// Lint one config. Errors when the file cannot be read or loaded: a config
/// CI cannot load is not a config that passes.
pub fn lint(config: &str, inventory: &ConfigInventory) -> Vec<Finding> {
    let mut findings = Vec::new();
    for row in inventory.billing_disagreements() {
        findings.push(Finding {
            config: config.to_owned(),
            kind: Kind::BillingDisagrees,
            detail: format!(
                "deployment {} ({} {}) is registered {} but the provider metadata says {}",
                row.deployment,
                row.provider,
                row.upstream_model,
                match row.billing {
                    Billing::Free => "free",
                    Billing::Billed => "billed",
                    Billing::Included => "included",
                    Billing::OwnedSubscription => "owned_subscription",
                },
                row.verdict
            ),
        });
    }
    for row in inventory.advertised_without_free_leg() {
        findings.push(Finding {
            config: config.to_owned(),
            kind: Kind::AdvertisedWithoutFreeLeg,
            detail: format!(
                "model {} is advertised to a free-only key and has no free leg",
                row.name
            ),
        });
    }
    findings
}

/// The command's entry point: lint every config and print each finding.
/// Ok(true) when no config has a finding.
pub fn run(configs: &[String]) -> Result<bool, String> {
    let mut findings = Vec::new();
    for config in configs {
        let inventory = ConfigInventory::load(config)
            .map_err(|err| format!("{config}: could not load the config: {err}"))?;
        findings.extend(lint(config, &inventory));
    }
    for finding in &findings {
        eprintln!("{}: {:?}", finding.config, finding.kind);
        eprintln!("  {}", finding.detail);
    }
    Ok(findings.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory(config: &str) -> ConfigInventory {
        ConfigInventory::parse(config).expect("the config loads")
    }

    const FREE_ONLY_KEY: &str = r#"[server]
client_keys = ["env:LLMUX_LINT_TEST_KEY"]

[[server.key_policies]]
key = "env:LLMUX_LINT_TEST_KEY"
free_only = true
"#;

    #[test]
    fn a_leg_registered_free_that_the_provider_calls_subscription_only_fails() {
        let config = format!(
            r#"{FREE_ONLY_KEY}
[[models]]
name = "gemini"
[[models.deployments]]
id = "apinex-gemini"
auth = "none"
provider = "openai_compat"
base_url = "https://apinex.bond/api/public/models"
upstream_model = "free/gemini-3.1-pro"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
        );
        let findings = lint("llmux.toml", &inventory(&config));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, Kind::BillingDisagrees);
        assert!(
            findings[0].detail.contains("apinex-gemini"),
            "{}",
            findings[0].detail
        );
        assert!(
            findings[0].detail.contains("subscription_only"),
            "{}",
            findings[0].detail
        );
    }

    #[test]
    fn an_advertised_name_with_no_free_leg_fails() {
        let config = format!(
            r#"{FREE_ONLY_KEY}
[[models]]
name = "deepseek-v4-flash"
[[models.deployments]]
id = "omniroute-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "deepseek-v4-flash"
billing = "billed"
"#
        );
        // The key's list is empty, so the name is advertised only if a free
        // leg exists; it has none and is not advertised. Name it to make
        // the advertisement explicit.
        let config = config.replace(
            "free_only = true\n",
            "free_only = true\nmodels = [\"deepseek-v4-flash\"]\n",
        );
        let findings = lint("llmux.toml", &inventory(&config));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, Kind::AdvertisedWithoutFreeLeg);
        assert!(
            findings[0].detail.contains("deepseek-v4-flash"),
            "{}",
            findings[0].detail
        );
    }

    #[test]
    fn a_config_with_neither_finding_passes() {
        let config = format!(
            r#"{FREE_ONLY_KEY}
[[models]]
name = "has-free"
[[models.deployments]]
id = "has-free-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "has-free-upstream"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
"#
        );
        assert!(lint("llmux.toml", &inventory(&config)).is_empty());
    }
}
