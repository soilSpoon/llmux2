//! Gemini supply target and browser-session boundary contracts.

use llmux_config::RuntimeConfig;

const KEY_ENV: &str = "LLMUX_GEMINI_SUPPLY_TEST_KEY";

fn credentialed_config(provider: &str, base_url: &str, deployment_fields: &str) -> String {
    std::env::set_var(KEY_ENV, "synthetic-client-key");
    format!(
        r#"[server]
client_keys = ["env:{KEY_ENV}"]
[[credentials]]
id = "gemini-account"
kind = "api_key"
provider = "{provider}"
key = "env:{KEY_ENV}"
[[models]]
name = "gemini-4-carbon"
[[models.deployments]]
id = "gemini-account"
credential = "gemini-account"
base_url = "{base_url}"
upstream_model = "gemini-4-carbon"
{deployment_fields}
"#
    )
}

fn anonymous_config(provider: &str, base_url: &str, deployment_fields: &str) -> String {
    std::env::set_var(KEY_ENV, "synthetic-client-key");
    format!(
        r#"[server]
client_keys = ["env:{KEY_ENV}"]
[[models]]
name = "gemini-4-carbon"
[[models.deployments]]
id = "gemini-anonymous"
auth = "none"
provider = "{provider}"
base_url = "{base_url}"
upstream_model = "gemini-4-carbon"
{deployment_fields}
"#
    )
}

#[test]
fn gemini_web_hosts_are_rejected_before_a_deployment_can_load() {
    for host in [
        "https://gemini.google.com",
        "https://gemini.google.com/agent",
        "https://sub.gemini.google.com",
        "https://GEMINI.GOOGLE.COM.",
        "https://geminiweb-pa.clients6.google.com",
        "https://sub.geminiweb-pa.clients6.google.com",
        "https://geminiweb-pa.clients6.google.com.",
    ] {
        let error = RuntimeConfig::parse(&credentialed_config("openai_compat", host, ""))
            .err()
            .unwrap_or_else(|| panic!("{host} must not be a Gemini supply target"));
        assert!(error.to_string().contains("Gemini web"), "{host}: {error}");
    }
}

#[test]
fn browser_session_headers_are_rejected_in_gemini_contexts() {
    for header in [
        "cookie",
        "cookie2",
        "set-cookie",
        "x-framework-xsrf-token",
        "x-goog-ext-525001261-bin",
    ] {
        let fields = format!(r#"headers = {{ {header} = "synthetic-session" }}"#);
        for (provider, base_url) in [
            ("gemini-cli", "http://127.0.0.1:9"),
            (
                "openai_compat",
                "https://generativelanguage.googleapis.com/v1beta/openai",
            ),
        ] {
            let error = RuntimeConfig::parse(&credentialed_config(provider, base_url, &fields))
                .err()
                .unwrap_or_else(|| panic!("{provider} {base_url} {header} must be rejected"));
            assert!(
                error.to_string().contains("browser-session"),
                "{provider} {base_url} {header}: {error}"
            );
            assert!(
                !error.to_string().contains("synthetic-session"),
                "{header} error must not echo the session value: {error}"
            );
        }
    }
}

#[test]
fn non_gemini_custom_cookie_headers_keep_baseline_behavior() {
    for header in ["cookie", "Cookie", "x-auth-token", "x-session"] {
        let fields = format!(r#"headers = {{ {header} = "test-value" }}"#);
        assert!(
            RuntimeConfig::parse(&anonymous_config(
                "openai_compat",
                "http://127.0.0.1:9",
                &fields
            ))
            .is_ok(),
            "non-Gemini {header} header must keep loading like baseline"
        );
    }
}

#[test]
fn google_browser_session_authorization_schemes_are_rejected() {
    for scheme in [
        "SAPISIDHASH",
        "sapisidhash",
        "SAPISID1PHASH",
        "SAPISID3PHASH",
    ] {
        let fields = format!(r#"headers = {{ authorization = "{scheme} 1234567890_deadbeef" }}"#);
        let error = RuntimeConfig::parse(&anonymous_config(
            "openai_compat",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &fields,
        ))
        .err()
        .unwrap_or_else(|| panic!("{scheme} must not be a deployment authorization scheme"));
        assert!(
            error.to_string().contains("browser-session"),
            "{scheme}: {error}"
        );
        assert!(
            !error.to_string().contains("deadbeef"),
            "{scheme} error must not echo the signature: {error}"
        );
    }
}

#[test]
fn official_gemini_targets_still_load() {
    for (provider, base_url) in [
        (
            "openai_compat",
            "https://generativelanguage.googleapis.com/v1beta/openai",
        ),
        (
            "openai_compat",
            "https://generativelanguage.googleapis.com/v1beta/openai/",
        ),
        ("gemini-cli", "https://daily-cloudcode-pa.googleapis.com"),
        ("antigravity", "https://daily-cloudcode-pa.googleapis.com"),
        ("openai_compat", "http://127.0.0.1:9/v1beta/openai"),
        ("gemini-cli", "http://127.0.0.1:9"),
    ] {
        assert!(
            RuntimeConfig::parse(&credentialed_config(provider, base_url, "")).is_ok(),
            "{provider} {base_url} must stay loadable"
        );
    }
}

#[test]
fn generativelanguage_requires_the_openai_compatible_endpoint() {
    for path in ["/", "/v1", "/v1beta", "/v1beta/openai/models"] {
        let base_url = format!("https://generativelanguage.googleapis.com{path}");
        let error = RuntimeConfig::parse(&credentialed_config("openai_compat", &base_url, ""))
            .err()
            .unwrap_or_else(|| {
                panic!("{base_url} must not load as a Gemini OpenAI-compatible target")
            });
        assert!(
            error
                .to_string()
                .contains("official Gemini OpenAI-compatible endpoint"),
            "{base_url}: {error}"
        );
    }
}

#[test]
fn cloud_code_providers_require_the_official_google_host_outside_loopback() {
    for provider in ["gemini-cli", "antigravity"] {
        for base_url in [
            "https://example.com",
            "https://evil-daily-cloudcode-pa.googleapis.com",
            "https://daily-cloudcode-pa.googleapis.com.evil.example",
        ] {
            let error = RuntimeConfig::parse(&credentialed_config(provider, base_url, ""))
                .err()
                .unwrap_or_else(|| panic!("{provider} {base_url} must not load as Cloud Code"));
            assert!(
                error.to_string().contains("Cloud Code"),
                "{provider} {base_url}: {error}"
            );
        }
    }
}
