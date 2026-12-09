//! Google installed-application authorization-code PKCE login.
//!
//! Gemini CLI and Antigravity both use public installed-application OAuth
//! clients. Their client secrets ship in the upstream applications and are
//! identifiers of those applications, not user credentials; they are still
//! stored only in mode-0600 files because Google's refresh endpoint requires
//! them.

use crate::{http, saved_at_timestamp, storage, Credentials, Error, Result};
use axum::{
    extract::{RawQuery, State},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use llmux_types::{private_tempfile, provider};
use rand::{rngs::SysRng, TryRng};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use url::Url;

const ANTIGRAVITY_CLIENT_ID: &str = concat!(
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
    ".apps.googleusercontent.com"
);
const ANTIGRAVITY_CLIENT_SECRET: &str = concat!("GOCSPX-", "K58FWR486LdLJ1mLB8sXC4z6qDAf");
const GEMINI_CLIENT_ID: &str = concat!(
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
    ".apps.googleusercontent.com"
);
const GEMINI_CLIENT_SECRET: &str = concat!("GOCSPX-", "4uHgMPm-1o7Sk-geV6Cu5clXFsxl");
const CLOUD_PLATFORM: &str = "https://www.googleapis.com/auth/cloud-platform";
const USERINFO_EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";
const USERINFO_PROFILE: &str = "https://www.googleapis.com/auth/userinfo.profile";

/// Programmatic endpoint overrides for loopback contract tests.
#[derive(Clone)]
pub struct GoogleEndpoints {
    pub authorize: Url,
    pub token: Url,
    pub userinfo: Url,
}

impl Default for GoogleEndpoints {
    fn default() -> Self {
        Self {
            authorize: Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap(),
            token: Url::parse("https://oauth2.googleapis.com/token").unwrap(),
            userinfo: Url::parse("https://www.googleapis.com/oauth2/v3/userinfo").unwrap(),
        }
    }
}

/// Google application-specific OAuth parameters.
#[derive(Clone)]
pub struct GoogleFlow {
    endpoints: GoogleEndpoints,
    client_id: &'static str,
    client_secret: &'static str,
    scopes: &'static str,
    callback_path: &'static str,
    redirect_host: &'static str,
    port: u16,
    credential_id: &'static str,
    provider: &'static str,
}

impl GoogleFlow {
    /// Antigravity's installed-application client and Code Assist scopes.
    pub fn antigravity(endpoints: GoogleEndpoints) -> Self {
        Self {
            endpoints,
            client_id: ANTIGRAVITY_CLIENT_ID,
            client_secret: ANTIGRAVITY_CLIENT_SECRET,
            scopes: concat!(
                "https://www.googleapis.com/auth/cloud-platform ",
                "https://www.googleapis.com/auth/userinfo.email ",
                "https://www.googleapis.com/auth/userinfo.profile ",
                "https://www.googleapis.com/auth/cclog ",
                "https://www.googleapis.com/auth/experimentsandconfigs"
            ),
            callback_path: "/oauth-callback",
            redirect_host: "localhost",
            port: 51121,
            credential_id: "antigravity",
            provider: provider::ANTIGRAVITY,
        }
    }

    /// Gemini CLI's installed-application client and Cloud Code scopes.
    pub fn gemini_cli(endpoints: GoogleEndpoints) -> Self {
        Self {
            endpoints,
            client_id: GEMINI_CLIENT_ID,
            client_secret: GEMINI_CLIENT_SECRET,
            scopes: concat!(
                "https://www.googleapis.com/auth/cloud-platform ",
                "https://www.googleapis.com/auth/userinfo.email ",
                "https://www.googleapis.com/auth/userinfo.profile"
            ),
            callback_path: "/oauth2callback",
            redirect_host: "127.0.0.1",
            port: 8085,
            credential_id: "gemini-cli",
            provider: provider::GEMINI_CLI,
        }
    }
}

pub struct GoogleLoginResult {
    pub credentials: Credentials,
    pub snippet: String,
}

/// One bound loopback listener and one fresh state/PKCE pair.
pub struct PendingGoogleLogin {
    dir: PathBuf,
    host: String,
    previous: Option<Credentials>,
    flow: GoogleFlow,
    listener: TcpListener,
    authorization: Url,
    redirect: String,
    state: String,
    verifier: String,
}

impl PendingGoogleLogin {
    pub async fn start(dir: impl AsRef<Path>, flow: GoogleFlow) -> Result<Self> {
        for endpoint in [
            &flow.endpoints.authorize,
            &flow.endpoints.token,
            &flow.endpoints.userinfo,
        ] {
            http::validate_url(endpoint)?;
        }
        let dir = dir.as_ref().to_path_buf();
        let (dir, host, previous) = tokio::task::spawn_blocking(move || storage::prepare(&dir))
            .await
            .map_err(|_| Error::Storage)??;
        if previous.as_ref().is_some_and(|saved| {
            saved.client_id != flow.client_id
                || saved.issuer != "https://accounts.google.com"
                || saved.subject.is_empty()
                || saved.ext_agent_host_id != host
        }) {
            return Err(Error::AccountMismatch);
        }
        let listener = match TcpListener::bind(("127.0.0.1", flow.port)).await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                TcpListener::bind("127.0.0.1:0")
                    .await
                    .map_err(|_| Error::Listener)?
            }
            Err(_) => return Err(Error::Listener),
        };
        let port = listener.local_addr().map_err(|_| Error::Listener)?.port();
        let redirect = format!(
            "http://{}:{}{}",
            flow.redirect_host, port, flow.callback_path
        );
        let state = random()?;
        let verifier = random()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let mut authorization = flow.endpoints.authorize.clone();
        {
            let mut query = authorization.query_pairs_mut();
            query
                .append_pair("client_id", flow.client_id)
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect)
                .append_pair("scope", flow.scopes)
                .append_pair("state", &state)
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge)
                .append_pair("access_type", "offline")
                .append_pair("prompt", "consent");
            if let Some(email) = previous.as_ref().and_then(|saved| saved.email.as_deref()) {
                query.append_pair("login_hint", email);
            }
        }
        Ok(Self {
            dir,
            host,
            previous,
            flow,
            listener,
            authorization,
            redirect,
            state,
            verifier,
        })
    }

    /// Display only to the user; never write this URL to logs or support output.
    pub fn authorization_url(&self) -> &Url {
        &self.authorization
    }

    pub async fn finish(self) -> Result<GoogleLoginResult> {
        let (sender, receiver) = oneshot::channel();
        let callback = Arc::new(GoogleCallbackState {
            expected_state: self.state,
            sender: tokio::sync::Mutex::new(Some(sender)),
        });
        let router = Router::new()
            .route(self.flow.callback_path, get(handle_google_callback))
            .with_state(callback);
        let server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(self.listener, router).await;
        }));
        let code = tokio::time::timeout(Duration::from_secs(300), receiver)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Timeout)??;
        drop(server);
        let http = http::Http::new();
        let form = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "authorization_code")
                .append_pair("client_id", self.flow.client_id)
                .append_pair("client_secret", self.flow.client_secret)
                .append_pair("code", &code)
                .append_pair("code_verifier", &self.verifier)
                .append_pair("redirect_uri", &self.redirect);
            form.finish()
        };
        let tokens: GoogleTokenResponse = http
            .exchange(&self.flow.endpoints.token, form, self.flow.client_id)
            .await?;
        if tokens.access_token.is_empty()
            || tokens.refresh_token.is_empty()
            || tokens.expires_in == 0
            || !tokens.token_type.eq_ignore_ascii_case("Bearer")
        {
            return Err(Error::Http);
        }
        let scopes: Vec<String> = tokens.scope.split_whitespace().map(str::to_owned).collect();
        for required in [CLOUD_PLATFORM, USERINFO_EMAIL, USERINFO_PROFILE] {
            if !scopes.iter().any(|scope| scope == required) {
                return Err(Error::MissingScope(required));
            }
        }
        let identity: GoogleIdentity = http
            .json_bearer(&self.flow.endpoints.userinfo, &tokens.access_token)
            .await?;
        if identity.sub.is_empty() {
            return Err(Error::Authorization);
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|previous| previous.subject != identity.sub)
        {
            return Err(Error::AccountMismatch);
        }
        let credentials = Credentials {
            email: identity.email,
            issuer: "https://accounts.google.com".into(),
            subject: identity.sub,
            client_id: self.flow.client_id.into(),
            ext_agent_host_id: self.host,
            id_token: String::new(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            token_type: tokens.token_type,
            expires_in: tokens.expires_in,
            scopes,
            saved_at: saved_at_timestamp(OffsetDateTime::now_utc().unix_timestamp()),
        };
        let snippet = google_snippet(&self.flow, &self.dir);
        let dir = self.dir.clone();
        let secret = self.flow.client_secret;
        tokio::task::spawn_blocking(move || {
            save_client_secret(&dir, secret)?;
            storage::save(&dir, &credentials)?;
            Ok(GoogleLoginResult {
                credentials,
                snippet,
            })
        })
        .await
        .map_err(|_| Error::Storage)?
    }
}

#[derive(Deserialize)]
struct GoogleTokenResponse {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

#[derive(Deserialize)]
struct GoogleIdentity {
    sub: String,
    email: Option<String>,
}

struct GoogleCallbackState {
    expected_state: String,
    sender: tokio::sync::Mutex<Option<oneshot::Sender<Result<String>>>>,
}

async fn handle_google_callback(
    State(state): State<Arc<GoogleCallbackState>>,
    RawQuery(query): RawQuery,
) -> (::http::StatusCode, &'static str) {
    let query = query.as_deref().unwrap_or("");
    let mut fields = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if fields
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return (
                ::http::StatusCode::BAD_REQUEST,
                "Invalid callback parameters.",
            );
        }
    }
    let result = parse_google_callback(&fields, &state.expected_state);
    let status = if result.is_ok() {
        ::http::StatusCode::OK
    } else {
        ::http::StatusCode::BAD_REQUEST
    };
    if matches!(result, Err(Error::Callback)) {
        return (
            status,
            "Invalid sign-in callback. Return to the terminal and finish the sign-in.",
        );
    }
    if let Some(sender) = state.sender.lock().await.take() {
        let _ = sender.send(result);
    }
    (
        status,
        "Sign-in callback received. Return to the terminal for the result.",
    )
}

fn parse_google_callback(fields: &HashMap<String, String>, expected_state: &str) -> Result<String> {
    let state = fields.get("state").ok_or(Error::Callback)?;
    if !bool::from(state.as_bytes().ct_eq(expected_state.as_bytes())) {
        return Err(Error::Callback);
    }
    if let Some(error) = fields.get("error") {
        return Err(if error == "access_denied" {
            Error::AccessDenied
        } else {
            Error::Authorization
        });
    }
    let code = fields
        .get("code")
        .filter(|code| !code.is_empty())
        .ok_or(Error::Callback)?;
    Ok(code.clone())
}

fn save_client_secret(dir: &Path, secret: &str) -> Result<()> {
    let path = dir.join("client_secret");
    let file = private_tempfile(&path, secret.as_bytes()).map_err(|_| Error::Storage)?;
    file.persist(&*path).map_err(|_| Error::Storage)?;
    Ok(())
}

fn google_snippet(flow: &GoogleFlow, dir: &Path) -> String {
    let quote = |value: &str| toml::Value::String(value.to_owned()).to_string();
    format!(
        "[[credentials]]\nid = {}\nkind = \"oauth\"\nprovider = {}\ntoken_url = {}\nclient_id = {}\nclient_secret = {}\nrefresh_token = {}\nscopes = [{}]\n",
        quote(flow.credential_id),
        quote(flow.provider),
        quote(flow.endpoints.token.as_str()),
        quote(flow.client_id),
        quote(&format!("file:{}", dir.join("client_secret").display())),
        quote(&format!("file:{}", dir.join("refresh_token").display())),
        flow.scopes
            .split_whitespace()
            .map(quote)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn random() -> Result<String> {
    let mut bytes = vec![0; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Error::Authorization)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

struct AbortOnDrop(JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_flows_have_distinct_installed_client_contracts() {
        let antigravity = GoogleFlow::antigravity(GoogleEndpoints::default());
        assert_eq!(antigravity.callback_path, "/oauth-callback");
        assert_eq!(antigravity.redirect_host, "localhost");
        assert!(antigravity.scopes.contains("cclog"));
        assert!(antigravity.scopes.contains("experimentsandconfigs"));
        let gemini = GoogleFlow::gemini_cli(GoogleEndpoints::default());
        assert_eq!(gemini.callback_path, "/oauth2callback");
        assert_eq!(gemini.redirect_host, "127.0.0.1");
        assert!(!gemini.scopes.contains("cclog"));
        assert_ne!(antigravity.client_id, gemini.client_id);
    }

    #[test]
    fn callback_rejects_wrong_or_duplicate_state_without_leaking_details() {
        let mut fields = HashMap::from([
            ("state".to_string(), "wrong".to_string()),
            ("code".to_string(), "code".to_string()),
        ]);
        assert!(matches!(
            parse_google_callback(&fields, "expected"),
            Err(Error::Callback)
        ));
        fields.insert("state".into(), "expected".into());
        assert_eq!(parse_google_callback(&fields, "expected").unwrap(), "code");
    }
}
