use llmux_config::RuntimeConfig;

const REQUIRED: &str = r#"token_url = "https://example.com/token"
refresh_lead_secs = 60

[server]
client_keys = ["synthetic-client-key"]

[[credentials]]
id = "upstream"
kind = "api_key"
provider = "openai_compat"
key = "synthetic-upstream-key"

[[models]]
name = "canonical"

[[models.deployments]]
id = "leg"
credential = "upstream"
provider = "openai_compat"
base_url = "http://127.0.0.1:9/v1"
upstream_model = "upstream"
"#;

fn config(fields: &str) -> String {
    REQUIRED.replace(
        "upstream_model = \"upstream\"",
        &format!("upstream_model = \"upstream\"\n{fields}"),
    )
}

/// A provider-announced free end date and the field that announced it are
/// accepted together as deployment metadata.
#[test]
fn free_until_with_its_source_is_accepted() {
    RuntimeConfig::parse(&config(
        "free_until = 2030-01-01T00:00:00Z\nfree_until_source = \"kilo:expiration_date\"",
    ))
    .expect("free_until with a named source must parse");
}

/// A date with no source cannot be traced, a source with no date describes
/// nothing, and a malformed date is never guessed.
#[test]
fn free_until_halves_and_malformed_dates_are_rejected() {
    for fields in [
        "free_until = 2030-01-01T00:00:00Z",
        "free_until_source = \"kilo:expiration_date\"",
        "free_until = 2030-01-01T00:00:00Z\nfree_until_source = \" \"",
        "free_until = \"soon\"\nfree_until_source = \"kilo:expiration_date\"",
    ] {
        assert!(
            RuntimeConfig::parse(&config(fields)).is_err(),
            "must be rejected: {fields:?}"
        );
    }
}
