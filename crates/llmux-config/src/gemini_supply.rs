use http::{HeaderName, Uri};
use llmux_types::{host_is_loopback, provider};

const GENERATIVE_LANGUAGE_HOST: &str = "generativelanguage.googleapis.com";
const GEMINI_OPENAI_PATH: &str = "/v1beta/openai";
const CLOUD_CODE_HOST: &str = "daily-cloudcode-pa.googleapis.com";
const GEMINI_WEB_HOSTS: [&str; 2] = ["gemini.google.com", "geminiweb-pa.clients6.google.com"];
const BROWSER_SESSION_HEADERS: [&str; 4] =
    ["cookie", "cookie2", "set-cookie", "x-framework-xsrf-token"];
const SAPISID_SCHEMES: [&str; 3] = ["SAPISIDHASH", "SAPISID1PHASH", "SAPISID3PHASH"];

fn host_is_or_under(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn is_gemini_context(provider_kind: &str, base_url: &Uri) -> bool {
    matches!(provider_kind, provider::GEMINI_CLI | provider::ANTIGRAVITY)
        || base_url.host().is_some_and(|host| {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            host_is_or_under(&host, "google.com") || host_is_or_under(&host, "googleapis.com")
        })
}

pub(crate) fn browser_session_header_error(
    provider_kind: &str,
    base_url: &Uri,
    name: &HeaderName,
    value: &str,
) -> Option<&'static str> {
    if !is_gemini_context(provider_kind, base_url) {
        return None;
    }
    let name = name.as_str();
    if BROWSER_SESSION_HEADERS.contains(&name) || name.starts_with("x-goog-ext-") {
        return Some("browser-session headers are forbidden in deployment headers");
    }
    if name == "authorization" {
        let scheme = value.split_whitespace().next().unwrap_or("");
        if SAPISID_SCHEMES
            .iter()
            .any(|forbidden| scheme.eq_ignore_ascii_case(forbidden))
        {
            return Some(
                "browser-session SAPISID authorization is forbidden in deployment headers",
            );
        }
    }
    None
}

pub(crate) fn target_error(provider_kind: &str, base_url: &Uri) -> Option<&'static str> {
    let host = base_url.host()?.trim_end_matches('.').to_ascii_lowercase();
    if GEMINI_WEB_HOSTS
        .iter()
        .any(|domain| host_is_or_under(&host, domain))
    {
        return Some("Gemini web browser-session endpoints are not valid upstream targets; use official Gemini API or Cloud Code endpoints");
    }
    if host == GENERATIVE_LANGUAGE_HOST
        && base_url.path().trim_end_matches('/') != GEMINI_OPENAI_PATH
    {
        return Some("generativelanguage.googleapis.com deployments must use the official Gemini OpenAI-compatible endpoint /v1beta/openai");
    }
    if matches!(provider_kind, provider::GEMINI_CLI | provider::ANTIGRAVITY)
        && !host_is_loopback(&host)
        && host != CLOUD_CODE_HOST
    {
        return Some("gemini-cli and antigravity deployments must use the official Cloud Code host daily-cloudcode-pa.googleapis.com outside loopback");
    }
    None
}
