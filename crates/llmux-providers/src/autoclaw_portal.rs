//! AutoClaw managed-gateway credentials (desktop-app sign-in, rotating tokens).
//!
//! AutoClaw 2.6.1 signs every request: `X-Authorization: Bearer <access>` plus
//! `X-Auth-TimeStamp` (unix seconds) and `X-Auth-Sign`, the MD5 of
//! `<appId>&<timestamp>&<appKey>`. The access token is a JWT whose `exp` says
//! when it lapses; a refresh trades the refresh token for a new pair and the
//! response's refresh token replaces the old one before the new pair is used.

use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use bytes::Bytes;
use http::{header, HeaderName, HeaderValue, Request, Uri};
use http_body_util::{BodyExt, Full, Limited};
use llmux_types::{
    http_client, is_https_or_loopback_http, jwt_exp, AccountIdentity, AuthError, AuthMaterial,
    AutoClawState, CredentialSource, HttpClient, AUTOCLAW_AGENT_REFRESH_PATH,
    AUTOCLAW_REFRESH_PATH,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
    time::{timeout, Instant},
};

pub const X_AUTHORIZATION: HeaderName = HeaderName::from_static("x-authorization");

#[derive(Clone)]
pub struct AutoClawPortalConfig {
    pub state_path: PathBuf,
    /// The app identifier and key the desktop client signs with; resolved
    /// from config references, never a literal in this crate.
    pub app_id: String,
    pub app_key: String,
    pub refresh_skew: Duration,
    pub request_timeout: Duration,
}

impl AutoClawPortalConfig {
    pub fn new(state_path: PathBuf, app_id: String, app_key: String) -> Self {
        Self {
            state_path,
            app_id,
            app_key,
            refresh_skew: Duration::from_millis(300_000),
            request_timeout: Duration::from_secs(30),
        }
    }

    /// The state file and the app id name the AutoClaw account; the access and
    /// refresh tokens inside the file rotate. Both are known before any
    /// sign-in, so a source that loads degraded still carries the account's
    /// spend.
    pub fn account_identity(&self) -> AccountIdentity {
        AccountIdentity::from_coordinates([
            "autoclaw".to_owned(),
            self.state_path.display().to_string(),
            self.app_id.clone(),
        ])
    }
}

struct Token {
    access: String,
    expires: Instant,
    refresh_at: Instant,
}

/// The signature for a request at `ts`: `md5("<appId>&<ts>&<appKey>")`, lowercase hex.
fn sign(app_id: &str, app_key: &str, ts: u64) -> String {
    let digest = md5::compute(format!("{app_id}&{ts}&{app_key}").as_bytes());
    format!("{digest:x}")
}

#[derive(Deserialize)]
struct RefreshEnvelope {
    code: i64,
    #[serde(default)]
    data: Option<TokenData>,
}

#[derive(Deserialize)]
struct TokenData {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

struct RefreshState {
    state: AutoClawState,
    succeeded: bool,
}

struct Inner {
    config: AutoClawPortalConfig,
    http: HttpClient,
    base: Uri,
    token: ArcSwapOption<Token>,
    generation: AtomicU64,
    state: Mutex<RefreshState>,
    changed: Notify,
}

/// Dropping the source aborts its background refresh task.
pub struct AutoClawPortalSource {
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `X-Auth-TimeStamp` and `X-Auth-Sign` for now.
pub fn signed_headers(app_id: &str, app_key: &str) -> (HeaderValue, HeaderValue) {
    let ts = unix_now();
    let timestamp = HeaderValue::from_str(&ts.to_string()).expect("digits are a valid header");
    let sign = HeaderValue::from_str(&sign(app_id, app_key, ts)).expect("hex is a valid header");
    (timestamp, sign)
}

impl AutoClawPortalSource {
    pub async fn start(config: AutoClawPortalConfig) -> Result<Self, AuthError> {
        // Local validation is `Unavailable`: an empty app id/key or a zero
        // timeout cannot be fixed by retrying, so the load stays fail-closed.
        if config.request_timeout.is_zero() || config.app_id.is_empty() || config.app_key.is_empty()
        {
            return Err(AuthError::Unavailable);
        }
        let state = AutoClawState::load(&config.state_path).map_err(|_| AuthError::Unavailable)?;
        let base = api_base(&state.api_base_url)?;
        let lifetime = state
            .access_expires_at()
            .map(|exp| exp.saturating_sub(unix_now()))
            .unwrap_or(0);
        let initial = (!state.access_token.is_empty() && lifetime > 0)
            .then(|| make_token(&state.access_token, lifetime, config.refresh_skew))
            .transpose()?;
        // The saved token is reused only when more than the skew remains. A
        // shorter one would be refreshed right after start anyway, and the
        // `lifetime / 2` cap on the skew would otherwise keep a token that
        // already sits inside the refresh window.
        let usable = initial.as_ref().is_some_and(|t| {
            let remaining = t.expires.saturating_duration_since(Instant::now());
            remaining > config.refresh_skew
        });
        let inner = Arc::new(Inner {
            http: http_client(),
            base,
            token: ArcSwapOption::from(initial.map(Arc::new)),
            generation: AtomicU64::new(0),
            changed: Notify::new(),
            state: Mutex::new(RefreshState {
                state,
                succeeded: false,
            }),
            config,
        });
        if !usable {
            inner.refresh().await?;
        }
        let task = tokio::spawn(background(Arc::downgrade(&inner)));
        Ok(Self { inner, task })
    }
}

impl Drop for AutoClawPortalSource {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait]
impl CredentialSource for AutoClawPortalSource {
    /// The token plus a signature over the current second; a signature is
    /// only valid for the timestamp it was computed with, so it is made here
    /// rather than stored.
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        let token = self.inner.token.load();
        let Some(token) = token.as_ref().filter(|t| Instant::now() < t.expires) else {
            return Err(AuthError::Unavailable);
        };
        let mut access = HeaderValue::from_str(&format!("Bearer {}", token.access))
            .map_err(|_| AuthError::RefreshFailed)?;
        access.set_sensitive(true);
        let (timestamp, sign) =
            signed_headers(&self.inner.config.app_id, &self.inner.config.app_key);
        Ok(AuthMaterial::Headers(vec![
            (X_AUTHORIZATION, access),
            (HeaderName::from_static("x-auth-timestamp"), timestamp),
            (HeaderName::from_static("x-auth-sign"), sign),
        ]))
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        self.inner.refresh().await
    }

    fn account_identity(&self) -> Option<AccountIdentity> {
        Some(self.inner.config.account_identity())
    }
}

fn make_token(access: &str, lifetime_secs: u64, skew: Duration) -> Result<Token, AuthError> {
    if access.is_empty() {
        return Err(AuthError::RefreshFailed);
    }
    let lifetime = Duration::from_secs(lifetime_secs);
    let expires = Instant::now()
        .checked_add(lifetime)
        .ok_or(AuthError::RefreshFailed)?;
    // The skew never exceeds half the lifetime, so a short token is never
    // refreshed the moment it is issued.
    let skew = skew.min(lifetime / 2);
    Ok(Token {
        access: access.into(),
        expires,
        refresh_at: expires - skew,
    })
}

/// The state's `api_base_url` as a URI, restricted to HTTPS or loopback like
/// every other upstream. A value the state file holds but no request can use
/// is `Unavailable`: it is local and unfixable, not an upstream refusal.
fn api_base(base: &str) -> Result<Uri, AuthError> {
    let uri: Uri = base
        .trim_end_matches('/')
        .parse()
        .map_err(|_| AuthError::Unavailable)?;
    if uri.authority().is_none()
        || uri.authority().is_some_and(|a| a.as_str().contains('@'))
        || !is_https_or_loopback_http(&uri)
    {
        return Err(AuthError::Unavailable);
    }
    Ok(uri)
}

impl Inner {
    async fn refresh(self: &Arc<Self>) -> Result<(), AuthError> {
        let generation = self.generation.load(Ordering::Acquire);
        let inner = self.clone();
        tokio::spawn(async move { inner.refresh_generation(generation).await })
            .await
            .map_err(|_| AuthError::RefreshFailed)?
    }

    async fn refresh_generation(&self, generation: u64) -> Result<(), AuthError> {
        let mut guard = self.state.lock().await;
        if self.generation.load(Ordering::Acquire) != generation {
            return if guard.succeeded {
                Ok(())
            } else {
                Err(AuthError::RefreshFailed)
            };
        }
        guard.succeeded = false;
        let result = timeout(
            self.config.request_timeout,
            fetch(
                &self.http,
                &self.base,
                &self.config.app_id,
                &self.config.app_key,
                &guard.state,
            ),
        )
        .await;
        if let Ok(Ok(data)) = result {
            if let Some(token) = self.adopt(&mut guard, data).await {
                self.token.store(Some(Arc::new(token)));
                self.changed.notify_one();
                guard.succeeded = true;
            }
        }
        self.generation.fetch_add(1, Ordering::Release);
        if guard.succeeded {
            Ok(())
        } else {
            Err(AuthError::RefreshFailed)
        }
    }

    /// Stores the rotated pair, persisting before use. `None` when the
    /// response carries no usable access token.
    async fn adopt(&self, guard: &mut RefreshState, data: TokenData) -> Option<Token> {
        let access = data.access_token.filter(|t| !t.is_empty())?;
        let lifetime = jwt_exp(&access)
            .map(|exp| exp.saturating_sub(unix_now()))
            .unwrap_or(0);
        // The rotated refresh token is persisted even when the access token is
        // rejected below: the old one is already spent.
        if let Some(rotated) = data.refresh_token.filter(|t| !t.is_empty()) {
            guard.state.refresh_token = rotated;
        }
        guard.state.access_token = access.clone();
        let snapshot = guard.state.clone();
        let path = self.config.state_path.clone();
        // A save failure is not fatal: the in-memory state already carries the
        // rotated token, so this process keeps working. It only costs a refresh
        // on the next start, because the state file still holds the spent token.
        match tokio::task::spawn_blocking(move || snapshot.save(&path)).await {
            Ok(Ok(())) => {}
            _ => eprintln!("llmux: could not persist rotated AutoClaw refresh token"),
        }
        if lifetime == 0 {
            return None;
        }
        make_token(&access, lifetime, self.config.refresh_skew).ok()
    }
}

/// One refresh attempt against `path`, with a 256 KiB body cap and no retry.
async fn post_refresh(
    http: &HttpClient,
    uri: Uri,
    app_id: &str,
    app_key: &str,
    state: &AutoClawState,
) -> Result<RefreshEnvelope, AuthError> {
    let (timestamp, sign) = signed_headers(app_id, app_key);
    let body = serde_json::to_vec(&json!({
        "refresh_token": state.refresh_token,
        "source_id": "autoclaw",
        "device_id": state.device_id,
    }))
    .map_err(|_| AuthError::RefreshFailed)?;
    let request = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, llmux_types::USER_AGENT)
        .header("x-auth-timestamp", timestamp)
        .header("x-auth-sign", sign)
        .header("x-auth-appid", app_id)
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| AuthError::RefreshFailed)?;
    let response = http
        .request(request)
        .await
        .map_err(|_| AuthError::RefreshFailed)?;
    let success = response.status().is_success();
    let bytes = Limited::new(response.into_body(), 256 * 1024)
        .collect()
        .await
        .map_err(|_| AuthError::RefreshFailed)?
        .to_bytes();
    if !success {
        return Err(AuthError::RefreshFailed);
    }
    serde_json::from_slice(&bytes).map_err(|_| AuthError::RefreshFailed)
}

async fn fetch(
    http: &HttpClient,
    base: &Uri,
    app_id: &str,
    app_key: &str,
    state: &AutoClawState,
) -> Result<TokenData, AuthError> {
    let first = post_refresh(
        http,
        endpoint(base, AUTOCLAW_REFRESH_PATH)?,
        app_id,
        app_key,
        state,
    )
    .await?;
    // The desktop app falls back to the agent endpoint for 400002 only.
    let data = if first.code == 400_002 {
        let second = post_refresh(
            http,
            endpoint(base, AUTOCLAW_AGENT_REFRESH_PATH)?,
            app_id,
            app_key,
            state,
        )
        .await?;
        (second.code == 0).then_some(second.data).flatten()
    } else {
        (first.code == 0).then_some(first.data).flatten()
    };
    data.ok_or(AuthError::RefreshFailed)
}

/// `base` joined with an endpoint suffix like `/userapi/v1/refresh`.
fn endpoint(base: &Uri, suffix: &str) -> Result<Uri, AuthError> {
    let mut parts = base.clone().into_parts();
    let path = format!("{}{}", base.path().trim_end_matches('/'), suffix);
    parts.path_and_query = Some(path.parse().map_err(|_| AuthError::RefreshFailed)?);
    Uri::from_parts(parts).map_err(|_| AuthError::RefreshFailed)
}

async fn background(weak: Weak<Inner>) {
    let mut retry = Duration::from_secs(1);
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let due = inner
            .token
            .load()
            .as_ref()
            .map(|t| t.refresh_at)
            .unwrap_or_else(Instant::now);
        tokio::select! {
            _ = tokio::time::sleep_until(due) => {},
            _ = inner.changed.notified() => { continue },
        }
        drop(inner);
        let Some(inner) = weak.upgrade() else {
            return;
        };
        if inner
            .token
            .load()
            .as_ref()
            .is_some_and(|t| t.refresh_at > Instant::now())
        {
            continue;
        }
        if inner.refresh().await.is_err() {
            drop(inner);
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(Duration::from_secs(60));
        } else {
            retry = Duration::from_secs(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use llmux_testkit::TestServer;
    use serde_json::Value;

    const APP_ID: &str = "synthetic-app-id";
    const APP_KEY: &str = "synthetic-app-key";

    #[derive(Default)]
    struct Portal {
        /// (path, body, timestamp header, sign header) per refresh request.
        requests: Mutex<Vec<(String, Value, String, String)>>,
        counter: AtomicU64,
        /// Service code the refresh answers with instead of `0`.
        code: Mutex<Option<i64>>,
        /// Lifetime in seconds of the JWT the portal issues.
        lifetime: AtomicU64,
    }

    /// `header.payload.sig` with a base64url payload of `{"exp":<exp>}`.
    fn jwt(exp: u64) -> String {
        let payload = format!("{{\"exp\":{exp}}}");
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = payload.into_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [Some(chunk[0]), chunk.get(1).copied(), chunk.get(2).copied()];
            let n = (b[0].map_or(0, u32::from) << 16)
                | (b[1].map_or(0, |v| u32::from(v) << 8))
                | b[2].map_or(0, u32::from);
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            out.push(if b[1].is_some() {
                T[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if b[2].is_some() {
                T[n as usize & 63] as char
            } else {
                '='
            });
        }
        format!("h.{out}.s")
    }

    async fn refresh(
        State(portal): State<Arc<Portal>>,
        uri: http::Uri,
        headers: http::HeaderMap,
        Json(body): Json<Value>,
    ) -> (http::StatusCode, Json<Value>) {
        assert_eq!(
            headers[header::USER_AGENT],
            concat!("llmux/", env!("CARGO_PKG_VERSION"))
        );
        portal.requests.lock().await.push((
            uri.path().to_owned(),
            body,
            headers["x-auth-timestamp"].to_str().unwrap().into(),
            headers["x-auth-sign"].to_str().unwrap().into(),
        ));
        let code = portal.code.lock().await;
        let n = portal.counter.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(code) = *code {
            // 400002 is the one code the agent endpoint answers for: the
            // first endpoint refuses with it, the agent one succeeds.
            let code = if code == 400_002 && uri.path() == AUTOCLAW_AGENT_REFRESH_PATH {
                0
            } else {
                code
            };
            if code != 0 {
                return (
                    http::StatusCode::OK,
                    Json(json!({"code": code, "msg": "synthetic"})),
                );
            }
        }
        let lifetime = portal.lifetime.load(Ordering::Relaxed);
        (
            http::StatusCode::OK,
            Json(json!({"code": 0, "data": {
                "access_token": jwt(unix_now() + lifetime),
                "refresh_token": format!("refresh-{n}"),
            }})),
        )
    }

    async fn fixture(
        exp_offset: i64,
    ) -> (
        TestServer,
        Arc<Portal>,
        AutoClawPortalConfig,
        tempfile::TempDir,
    ) {
        let portal = Arc::new(Portal::default());
        portal.lifetime.store(3600, Ordering::Relaxed);
        let server = TestServer::start(
            Router::new()
                .route(AUTOCLAW_REFRESH_PATH, post(refresh))
                .route(AUTOCLAW_AGENT_REFRESH_PATH, post(refresh))
                .with_state(portal.clone()),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        AutoClawState {
            api_base_url: server.url(),
            access_token: jwt((unix_now() as i64 + exp_offset).max(0) as u64),
            refresh_token: "refresh-0".into(),
            device_id: "device-0".into(),
        }
        .save(&path)
        .unwrap();
        let config = AutoClawPortalConfig::new(path, APP_ID.into(), APP_KEY.into());
        (server, portal, config, dir)
    }

    /// Headers the source sends, as lowercase name → string value.
    fn headers(source: &AutoClawPortalSource) -> Vec<(String, String, bool)> {
        let AuthMaterial::Headers(list) = source.current().unwrap() else {
            panic!("expected signed headers")
        };
        list.into_iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    value.to_str().unwrap().to_owned(),
                    value.is_sensitive(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn valid_saved_token_is_used_with_a_fresh_signature_and_no_portal_call() {
        let (_server, portal, config, _dir) = fixture(3600).await;
        let saved = AutoClawState::load(&config.state_path).unwrap();
        let source = AutoClawPortalSource::start(config).await.unwrap();
        let headers = headers(&source);
        assert_eq!(
            headers[0],
            (
                "x-authorization".into(),
                format!("Bearer {}", saved.access_token),
                true
            )
        );
        let ts: u64 = headers[1].1.parse().unwrap();
        assert_eq!(headers[1].0, "x-auth-timestamp");
        assert!(ts.abs_diff(unix_now()) <= 2, "unix seconds");
        let expected = sign(APP_ID, APP_KEY, ts);
        assert_eq!(headers[2], ("x-auth-sign".into(), expected, false));
        assert!(portal.requests.lock().await.is_empty());
    }

    #[tokio::test]
    async fn refresh_posts_the_refresh_token_device_and_a_signature_then_persists_the_rotation() {
        let (_server, portal, config, dir) = fixture(3600).await;
        let path = config.state_path.clone();
        let source = AutoClawPortalSource::start(config).await.unwrap();
        source.refresh().await.unwrap();
        source.refresh().await.unwrap();
        let requests = portal.requests.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "/userapi/v1/refresh");
        assert_eq!(
            requests[0].1,
            json!({"refresh_token": "refresh-0", "source_id": "autoclaw", "device_id": "device-0"})
        );
        assert_eq!(
            requests[1].1["refresh_token"], "refresh-1",
            "the rotated token is presented next"
        );
        for (_, _, ts, signature) in requests.iter() {
            let ts: u64 = ts.parse().unwrap();
            assert_eq!(*signature, sign(APP_ID, APP_KEY, ts));
        }
        let saved = AutoClawState::load(&path).unwrap();
        assert_eq!(saved.refresh_token, "refresh-2");
        assert!(saved.access_expires_at().unwrap() > unix_now());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            headers(&source)[0].1,
            format!("Bearer {}", saved.access_token)
        );
    }

    #[tokio::test]
    async fn code_400002_falls_back_to_agent_refresh_once() {
        let (_server, portal, config, _dir) = fixture(-10).await;
        *portal.code.lock().await = Some(400_002);
        let source = AutoClawPortalSource::start(config).await.unwrap();
        let requests = portal.requests.lock().await;
        assert_eq!(
            requests.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            [AUTOCLAW_REFRESH_PATH, AUTOCLAW_AGENT_REFRESH_PATH],
            "400002 retries once on the agent endpoint"
        );
        assert!(
            headers(&source)[0].1.starts_with("Bearer h."),
            "the agent refresh issued a token"
        );
    }

    #[tokio::test]
    async fn code_400000_is_a_failed_refresh() {
        let (_server, portal, config, _dir) = fixture(-10).await;
        *portal.code.lock().await = Some(400_000);
        assert!(matches!(
            AutoClawPortalSource::start(config).await,
            Err(AuthError::RefreshFailed)
        ));
        assert_eq!(
            portal.requests.lock().await.len(),
            1,
            "no fallback for other codes"
        );
    }

    #[tokio::test]
    async fn token_is_refreshed_five_minutes_before_its_exp_claim() {
        let (_server, portal, config, _dir) = fixture(3600).await;
        portal.lifetime.store(600, Ordering::Relaxed);
        let source = AutoClawPortalSource::start(config).await.unwrap();
        assert!(portal.requests.lock().await.is_empty());
        source.refresh().await.unwrap();
        // 600s token, 300s skew → due in ~300s, not at 600s.
        let due = source.inner.token.load().as_ref().unwrap().refresh_at;
        let now = Instant::now();
        assert!(
            due > now + Duration::from_secs(290) && due < now + Duration::from_secs(310),
            "refresh_at is exp minus the 5 minute skew"
        );
        // An exp inside the skew window refreshes at start.
        let (_server, portal, config, _dir) = fixture(120).await;
        let _source = AutoClawPortalSource::start(config).await.unwrap();
        assert_eq!(portal.requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn missing_or_insecure_state_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let missing =
            AutoClawPortalConfig::new(dir.path().join("none.json"), APP_ID.into(), APP_KEY.into());
        assert!(matches!(
            AutoClawPortalSource::start(missing).await,
            Err(AuthError::Unavailable)
        ));
        let path = dir.path().join("state.json");
        AutoClawState {
            api_base_url: "http://example.com".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
            device_id: "d".into(),
        }
        .save(&path)
        .unwrap();
        assert!(matches!(
            AutoClawPortalSource::start(AutoClawPortalConfig::new(
                path,
                APP_ID.into(),
                APP_KEY.into(),
            ))
            .await,
            Err(AuthError::Unavailable)
        ));
    }
}
