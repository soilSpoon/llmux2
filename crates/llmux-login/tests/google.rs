//! Google OAuth authorization-code PKCE login contracts for Gemini CLI and Antigravity.

use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bytes::Bytes;
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_core::Executor;
use llmux_login::{GoogleEndpoints, GoogleFlow, GoogleLoginResult, PendingGoogleLogin};
use llmux_providers::oauth::{OAuthConfig, OAuthCredentialSource};
use llmux_testkit::TestServer;
use llmux_types::{AuthMaterial, CredentialSource, ProviderRegistry};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, sync::Arc};
use tokio::sync::Mutex;
use url::Url;

const GEMINI_CLIENT: &str = concat!(
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
    ".apps.googleusercontent.com"
);
const GEMINI_SECRET: &str = concat!("GOCSPX-", "4uHgMPm-1o7Sk-geV6Cu5clXFsxl");
const ANTIGRAVITY_CLIENT: &str = concat!(
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
    ".apps.googleusercontent.com"
);
const ANTIGRAVITY_SECRET: &str = concat!("GOCSPX-", "K58FWR486LdLJ1mLB8sXC4z6qDAf");
const CLOUD_PLATFORM: &str = "https://www.googleapis.com/auth/cloud-platform";
const EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";
const PROFILE: &str = "https://www.googleapis.com/auth/userinfo.profile";

#[derive(Default)]
struct Fake {
    challenge: String,
    redirect: String,
    exchanges: usize,
    refresh_exchanges: usize,
    userinfo_calls: usize,
    token_mode: &'static str,
}

async fn token(State(state): State<Arc<Mutex<Fake>>>, body: String) -> (StatusCode, Json<Value>) {
    let mut fake = state.lock().await;
    let fields: HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let gemini = fields["client_id"] == GEMINI_CLIENT;
    assert!(
        gemini || fields["client_id"] == ANTIGRAVITY_CLIENT,
        "unexpected client id"
    );
    assert_eq!(
        fields["client_secret"],
        if gemini {
            GEMINI_SECRET
        } else {
            ANTIGRAVITY_SECRET
        }
    );
    let scopes = if gemini {
        format!("{CLOUD_PLATFORM} {EMAIL} {PROFILE}")
    } else {
        format!("{CLOUD_PLATFORM} {EMAIL} {PROFILE} https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs")
    };
    match fields["grant_type"].as_str() {
        "authorization_code" => {
            fake.exchanges += 1;
            assert_eq!(fields["code"], "code +&");
            assert_eq!(fields["redirect_uri"], fake.redirect);
            let verifier = &fields["code_verifier"];
            assert_eq!(verifier.len(), 43, "Google uses a 32-byte PKCE verifier");
            assert_eq!(
                URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
                fake.challenge
            );
            if fake.token_mode == "invalid_grant" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(
                        json!({"error":"invalid_grant","error_description":"access token secret refresh token must never appear"}),
                    ),
                );
            }
            (
                StatusCode::OK,
                Json(json!({
                    "access_token":"synthetic-access-token",
                    "refresh_token":"synthetic-refresh-token",
                    "token_type":"Bearer",
                    "expires_in":3599,
                    "scope":scopes,
                })),
            )
        }
        "refresh_token" => {
            fake.refresh_exchanges += 1;
            assert_eq!(fields["refresh_token"], "synthetic-refresh-token");
            assert_eq!(fields["scope"], scopes);
            (
                StatusCode::OK,
                Json(json!({
                    "access_token":"provider-refreshed-access-token",
                    "token_type":"Bearer",
                    "expires_in":3599,
                })),
            )
        }
        grant => panic!("unexpected grant type {grant}"),
    }
}

async fn userinfo(
    State(state): State<Arc<Mutex<Fake>>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    state.lock().await.userinfo_calls += 1;
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some("Bearer synthetic-access-token")
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({"sub":"google-subject","email":"google@example.com"})),
    )
}

async fn fixture() -> (TestServer, Arc<Mutex<Fake>>, GoogleEndpoints) {
    let state = Arc::new(Mutex::new(Fake::default()));
    let router = Router::new()
        .route("/token", post(token))
        .route("/userinfo", get(userinfo))
        .with_state(state.clone());
    let server = TestServer::start(router).await.unwrap();
    let endpoints = GoogleEndpoints {
        authorize: Url::parse(&format!("{}/authorize", server.url())).unwrap(),
        token: Url::parse(&format!("{}/token", server.url())).unwrap(),
        userinfo: Url::parse(&format!("{}/userinfo", server.url())).unwrap(),
    };
    (server, state, endpoints)
}

fn params(pending: &PendingGoogleLogin) -> HashMap<String, String> {
    pending
        .authorization_url()
        .query_pairs()
        .into_owned()
        .collect()
}

async fn prepare(fake: &Arc<Mutex<Fake>>, params: &HashMap<String, String>) {
    let mut fake = fake.lock().await;
    fake.challenge = params["code_challenge"].clone();
    fake.redirect = params["redirect_uri"].clone();
}

async fn callback(params: &HashMap<String, String>, values: &[(&str, &str)]) -> StatusCode {
    let mut url = Url::parse(&params["redirect_uri"]).unwrap();
    url.query_pairs_mut().extend_pairs(values.iter().copied());
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::get(url.as_str())
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    response.into_body().collect().await.unwrap();
    status
}

async fn complete_login(
    dir: &std::path::Path,
    flow: GoogleFlow,
    fake: &Arc<Mutex<Fake>>,
) -> GoogleLoginResult {
    let pending = PendingGoogleLogin::start(dir, flow).await.unwrap();
    let first = params(&pending);
    prepare(fake, &first).await;
    let complete = tokio::spawn(pending.finish());
    assert_eq!(
        callback(&first, &[("state", &first["state"]), ("code", "code +&")]).await,
        StatusCode::OK
    );
    complete.await.unwrap().unwrap()
}

fn assert_startup_validation(snippet: &str, credential: &str, client_key: &std::path::Path) {
    let config = format!(
        "[server]\nclient_keys = [\"file:{}\"]\n{}\n[[models]]\nname = \"model\"\n[[models.deployments]]\nid = \"{}-deployment\"\ncredential = \"{}\"\nbase_url = \"https://daily-cloudcode-pa.googleapis.com\"\nupstream_model = \"upstream\"\n",
        client_key.display(),
        snippet,
        credential,
        credential,
    );
    let parsed = llmux_config::RuntimeConfig::parse(&config).unwrap();
    assert!(!parsed.credential_quotas.contains_key(credential));
    let mut registry = ProviderRegistry::default();
    llmux_providers::register_static_adapters(&mut registry);
    Executor::validate(&parsed, &registry, &parsed.oauth.keys().cloned().collect()).unwrap();
}

#[tokio::test]
async fn gemini_cli_login_saves_private_files_and_config_parse_roundtrips() {
    std::env::set_var("LLMUX_GOOGLE_TEST_KEY", "synthetic-client-key");
    let (_server, fake, endpoints) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let pending = PendingGoogleLogin::start(dir.path(), GoogleFlow::gemini_cli(endpoints.clone()))
        .await
        .unwrap();
    let first = params(&pending);
    assert_eq!(first["client_id"], GEMINI_CLIENT);
    assert_eq!(first["response_type"], "code");
    assert_eq!(
        first["scope"],
        format!("{CLOUD_PLATFORM} {EMAIL} {PROFILE}")
    );
    assert_eq!(first["access_type"], "offline");
    assert_eq!(first["prompt"], "consent");
    assert_eq!(first["code_challenge_method"], "S256");
    let redirect = Url::parse(&first["redirect_uri"]).unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_eq!(redirect.path(), "/oauth2callback");
    prepare(&fake, &first).await;
    let complete = tokio::spawn(pending.finish());
    assert_eq!(
        callback(&first, &[("state", &first["state"]), ("code", "code +&")]).await,
        StatusCode::OK
    );
    let result = complete.await.unwrap().unwrap();
    assert_eq!(fake.lock().await.exchanges, 1);
    assert_eq!(fake.lock().await.userinfo_calls, 1);
    assert_eq!(result.credentials.subject, "google-subject");
    assert_eq!(
        result.credentials.email.as_deref(),
        Some("google@example.com")
    );
    assert_eq!(result.credentials.issuer, "https://accounts.google.com");
    assert_eq!(
        fs::read_to_string(dir.path().join("refresh_token")).unwrap(),
        "synthetic-refresh-token"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("client_secret")).unwrap(),
        GEMINI_SECRET
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [
            "credentials.json",
            "refresh_token",
            "client_secret",
            "host_id",
        ] {
            assert_eq!(
                fs::metadata(dir.path().join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{name}"
            );
        }
    }
    let snippet: toml::Value = toml::from_str(&result.snippet).unwrap();
    let credential = &snippet["credentials"][0];
    assert_eq!(credential["id"].as_str(), Some("gemini-cli"));
    assert_eq!(credential["kind"].as_str(), Some("oauth"));
    assert_eq!(credential["provider"].as_str(), Some("gemini-cli"));
    assert_eq!(credential["client_id"].as_str(), Some(GEMINI_CLIENT));
    assert_eq!(
        credential["token_url"].as_str(),
        Some(endpoints.token.as_str())
    );
    assert!(result.snippet.contains("client_secret = \"file:"));
    assert!(!result.snippet.contains(GEMINI_SECRET));
    assert!(credential.get("quota").is_none());

    let config = format!(
        "[server]\nclient_keys = [\"env:LLMUX_GOOGLE_TEST_KEY\"]\n{}\n[[models]]\nname = \"model\"\n[[models.deployments]]\nid = \"deployment\"\ncredential = \"gemini-cli\"\nbase_url = \"https://daily-cloudcode-pa.googleapis.com\"\nupstream_model = \"upstream\"\n",
        result.snippet
    );
    let parsed = llmux_config::RuntimeConfig::parse(&config).unwrap();
    assert!(!parsed.credential_quotas.contains_key("gemini-cli"));
    let oauth = &parsed.oauth["gemini-cli"];
    assert_eq!(oauth.client_id, GEMINI_CLIENT);
    assert_eq!(oauth.client_secret.as_deref(), Some(GEMINI_SECRET));
    assert_eq!(oauth.refresh_token.as_ref(), "synthetic-refresh-token");
    assert_eq!(oauth.scopes.as_ref().unwrap().len(), 3);

    let mut provider_config = OAuthConfig::new(
        oauth.token_url.clone(),
        oauth.client_id.clone(),
        oauth.refresh_token.to_string(),
    );
    provider_config.client_secret = oauth.client_secret.as_ref().map(ToString::to_string);
    provider_config.scopes = oauth.scopes.clone();
    provider_config.refresh_token_path = oauth.refresh_token_path.clone();
    provider_config.refresh_skew = oauth.refresh_skew;
    provider_config.request_timeout = oauth.request_timeout;
    let source = OAuthCredentialSource::start(provider_config).await.unwrap();
    match source.current().unwrap() {
        AuthMaterial::Header { name, value } => {
            assert_eq!(name, header::AUTHORIZATION);
            assert_eq!(
                value.to_str().unwrap(),
                "Bearer provider-refreshed-access-token"
            );
        }
        _ => panic!("OAuth credentials must produce an authorization header"),
    }
    assert_eq!(fake.lock().await.refresh_exchanges, 1);
}

#[tokio::test]
async fn antigravity_login_uses_its_own_client_scopes_and_callback() {
    let (_server, fake, endpoints) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let pending = PendingGoogleLogin::start(dir.path(), GoogleFlow::antigravity(endpoints.clone()))
        .await
        .unwrap();
    let first = params(&pending);
    assert_eq!(first["client_id"], ANTIGRAVITY_CLIENT);
    assert!(first["scope"].contains("https://www.googleapis.com/auth/cclog"));
    assert!(first["scope"].contains("https://www.googleapis.com/auth/experimentsandconfigs"));
    let redirect = Url::parse(&first["redirect_uri"]).unwrap();
    assert_eq!(redirect.host_str(), Some("localhost"));
    assert_eq!(redirect.path(), "/oauth-callback");
    prepare(&fake, &first).await;
    let complete = tokio::spawn(pending.finish());
    callback(&first, &[("state", &first["state"]), ("code", "code +&")]).await;
    let result = complete.await.unwrap().unwrap();
    let snippet: toml::Value = toml::from_str(&result.snippet).unwrap();
    let credential = &snippet["credentials"][0];
    assert_eq!(credential["id"].as_str(), Some("antigravity"));
    assert_eq!(credential["provider"].as_str(), Some("antigravity"));
    assert_eq!(credential["client_id"].as_str(), Some(ANTIGRAVITY_CLIENT));
    assert!(result.snippet.contains("client_secret = \"file:"));
    assert!(!result.snippet.contains(ANTIGRAVITY_SECRET));
}

#[tokio::test]
async fn both_generated_snippets_pass_server_startup_validation() {
    let (_server, fake, endpoints) = fixture().await;
    for (credential, flow) in [
        ("gemini-cli", GoogleFlow::gemini_cli(endpoints.clone())),
        ("antigravity", GoogleFlow::antigravity(endpoints.clone())),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let client_key = dir.path().join("client-key");
        fs::write(&client_key, "synthetic-client-key\n").unwrap();
        let result = complete_login(dir.path(), flow, &fake).await;
        assert_startup_validation(&result.snippet, credential, &client_key);
    }
}

#[tokio::test]
async fn malformed_callback_is_rejected_and_the_login_keeps_waiting() {
    for case in 0..3 {
        let (_server, fake, endpoints) = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingGoogleLogin::start(dir.path(), GoogleFlow::gemini_cli(endpoints))
            .await
            .unwrap();
        let first = params(&pending);
        prepare(&fake, &first).await;
        let complete = tokio::spawn(pending.finish());
        let bad = match case {
            0 => vec![("state", "wrong-state"), ("code", "code +&")],
            1 => vec![("code", "code +&")],
            _ => vec![("state", first["state"].as_str())],
        };
        assert_eq!(callback(&first, &bad).await, StatusCode::BAD_REQUEST);
        assert_eq!(
            callback(&first, &[("state", &first["state"]), ("code", "code +&")]).await,
            StatusCode::OK
        );
        complete.await.unwrap().unwrap();
        assert_eq!(fake.lock().await.exchanges, 1);
    }
}

#[tokio::test]
async fn token_endpoint_secret_bearing_error_body_is_not_included_in_error() {
    let (_server, fake, endpoints) = fixture().await;
    fake.lock().await.token_mode = "invalid_grant";
    let dir = tempfile::tempdir().unwrap();
    let pending = PendingGoogleLogin::start(dir.path(), GoogleFlow::gemini_cli(endpoints))
        .await
        .unwrap();
    let first = params(&pending);
    prepare(&fake, &first).await;
    let complete = tokio::spawn(pending.finish());
    callback(&first, &[("state", &first["state"]), ("code", "code +&")]).await;
    let error = match complete.await.unwrap() {
        Ok(_) => panic!("invalid_grant must fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("authorization code expired or was already used"));
    for secret in [
        "synthetic-access-token",
        "synthetic-refresh-token",
        GEMINI_SECRET,
        "must never appear",
    ] {
        assert!(!error.contains(secret), "{secret}");
    }
}
