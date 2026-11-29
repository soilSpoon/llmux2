//! Dahl Inference account-key credential source.
//!
//! Dahl account keys are backed by one shared account pool. Rotating a key does
//! not create quota; it allocates part of the existing pool to the replacement
//! key. The state file records only keys this source created, so rotation never
//! revokes a user-managed key.

use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use bytes::Bytes;
use http::{header, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use llmux_types::{
    http_client, is_https_or_loopback_http, AuthError, AuthMaterial, CredentialSource, HttpClient,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

pub struct DahlConfig {
    pub base_url: String,
    pub fingerprint: Arc<str>,
    pub state_path: PathBuf,
    pub allocation_tokens: Option<u64>,
    pub allocate_entire_pool: bool,
    pub request_timeout: Duration,
}

#[derive(Clone, Serialize, Deserialize)]
struct DahlState {
    key_id: u64,
    token: String,
    owned: bool,
}

impl DahlState {
    fn load(path: &PathBuf) -> io::Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let state: Self = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Dahl state file"))?;
        if state.key_id == 0 || state.token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Dahl state file has no usable key",
            ));
        }
        Ok(Some(state))
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "could not encode state"))?;
        llmux_types::atomic_write(path, &bytes)
    }
}

struct Token {
    key_id: u64,
    owned: bool,
    auth: AuthMaterial,
}

struct Inner {
    config: DahlConfig,
    http: HttpClient,
    token: ArcSwapOption<Token>,
    refresh_lock: Mutex<()>,
}

pub struct DahlCredentialSource {
    inner: Arc<Inner>,
}

impl DahlCredentialSource {
    pub async fn start(config: DahlConfig) -> Result<Self, AuthError> {
        if config.request_timeout.is_zero() {
            return Err(AuthError::RefreshFailed);
        }
        let uri: Uri = config
            .base_url
            .parse()
            .map_err(|_| AuthError::RefreshFailed)?;
        if uri.authority().is_none()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || !is_https_or_loopback_http(&uri)
        {
            return Err(AuthError::RefreshFailed);
        }
        let state = DahlState::load(&config.state_path).map_err(|_| AuthError::Unavailable)?;
        let initial = state
            .map(|state| make_token(state.key_id, state.owned, &state.token))
            .transpose()?;
        let inner = Arc::new(Inner {
            config,
            http: http_client(),
            token: ArcSwapOption::from(initial.map(Arc::new)),
            refresh_lock: Mutex::new(()),
        });
        let source = Self { inner };
        if source.inner.token.load().is_none() {
            source.refresh().await?;
        }
        Ok(source)
    }
}

#[async_trait]
impl CredentialSource for DahlCredentialSource {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        self.inner
            .token
            .load()
            .as_ref()
            .map(|token| token.auth.clone())
            .ok_or(AuthError::Unavailable)
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        let before = current_key(&self.inner);
        // Rotation mutates the shared Dahl account (allocations move between
        // keys), so it runs in its own task: a caller whose request deadline
        // expires drops only this await, never a half-finished rotation. Each
        // account API call is bounded by request_timeout instead.
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let _guard = inner.refresh_lock.lock().await;
            if current_key(&inner) != before {
                return Ok(());
            }
            rotate(&inner, before).await
        })
        .await
        .map_err(|_| AuthError::RefreshFailed)?
    }
}

fn current_key(inner: &Inner) -> Option<(u64, bool)> {
    inner
        .token
        .load()
        .as_ref()
        .map(|token| (token.key_id, token.owned))
}

fn make_token(key_id: u64, owned: bool, key: &str) -> Result<Token, AuthError> {
    let mut value =
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| AuthError::RefreshFailed)?;
    value.set_sensitive(true);
    Ok(Token {
        key_id,
        owned,
        auth: AuthMaterial::Header {
            name: header::AUTHORIZATION,
            value,
        },
    })
}

#[derive(Deserialize)]
struct AccountResponse {
    token_balance: u64,
}

#[derive(Deserialize)]
struct KeysResponse {
    #[serde(default)]
    keys: Vec<KeySummary>,
}

#[derive(Deserialize)]
struct KeySummary {
    id: u64,
    #[serde(default)]
    available_tokens: u64,
}

#[derive(Deserialize)]
struct CreateKeyResponse {
    key: CreatedKey,
}

#[derive(Deserialize)]
struct CreatedKey {
    id: u64,
    token: String,
}

async fn rotate(inner: &Arc<Inner>, previous_key: Option<(u64, bool)>) -> Result<(), AuthError> {
    let cookie = signin(inner).await?;
    let (status, body, _) =
        request(inner, Method::GET, "/v1/account/keys", None, Some(&cookie)).await?;
    if status != StatusCode::OK {
        return Err(AuthError::RefreshFailed);
    }
    let keys: KeysResponse = serde_json::from_slice(&body).map_err(|_| AuthError::RefreshFailed)?;
    let previous_allocated = previous_key
        .filter(|(id, owned)| *owned && keys.keys.iter().any(|key| key.id == *id))
        .and_then(|(id, _)| {
            keys.keys
                .iter()
                .find(|key| key.id == id)
                .map(|key| key.available_tokens)
        })
        .unwrap_or(0);
    let (status, body, _) = request(inner, Method::GET, "/v1/account", None, Some(&cookie)).await?;
    if status != StatusCode::OK {
        return Err(AuthError::RefreshFailed);
    }
    let account: AccountResponse =
        serde_json::from_slice(&body).map_err(|_| AuthError::RefreshFailed)?;
    let configured = inner.config.allocation_tokens.unwrap_or(u64::MAX);
    let budget = account.token_balance.saturating_add(previous_allocated);
    let amount = if inner.config.allocate_entire_pool {
        budget
    } else {
        configured.min(budget)
    };
    if amount == 0 {
        return Err(AuthError::RefreshFailed);
    }

    // Dahl keeps already allocated tokens on the old key rather than in the
    // account pool. Free those tokens first when they are needed; the key that
    // triggered refresh is already unusable, while a user-managed key is never
    // touched because previous_allocated is zero for it.
    let mut revoked_before_create = false;
    if amount > account.token_balance && previous_allocated > 0 {
        let (id, _) = previous_key.unwrap_or_default();
        let path = format!("/v1/account/keys/{id}");
        let (status, _, _) = request(inner, Method::DELETE, &path, None, Some(&cookie)).await?;
        if status != StatusCode::OK && status != StatusCode::NO_CONTENT {
            return Err(AuthError::RefreshFailed);
        }
        revoked_before_create = true;
    }

    let (status, body, _) = request(
        inner,
        Method::POST,
        "/v1/account/keys",
        Some(json!({})),
        Some(&cookie),
    )
    .await?;
    if status != StatusCode::OK && status != StatusCode::CREATED {
        return Err(AuthError::RefreshFailed);
    }
    let created: CreateKeyResponse =
        serde_json::from_slice(&body).map_err(|_| AuthError::RefreshFailed)?;
    if created.key.id == 0 || created.key.token.is_empty() {
        return Err(AuthError::RefreshFailed);
    }

    // From here on the replacement may hold allocated tokens. Any failure
    // before it is persisted and current revokes it, which returns its
    // allocation to the shared pool instead of stranding it on a key no state
    // file remembers.
    let allocate_body = json!({"key_id": created.key.id, "amount": amount});
    let allocated = request(
        inner,
        Method::POST,
        "/v1/account/allocate",
        Some(allocate_body),
        Some(&cookie),
    )
    .await;
    if !matches!(allocated, Ok((status, _, _)) if status == StatusCode::OK || status == StatusCode::NO_CONTENT)
    {
        revoke(inner, created.key.id, &cookie).await;
        return Err(AuthError::RefreshFailed);
    }
    let Ok(token) = make_token(created.key.id, true, &created.key.token) else {
        revoke(inner, created.key.id, &cookie).await;
        return Err(AuthError::RefreshFailed);
    };

    let state = DahlState {
        key_id: created.key.id,
        token: created.key.token,
        owned: true,
    };
    let path = inner.config.state_path.clone();
    let saved = tokio::task::spawn_blocking(move || state.save(&path)).await;
    if !matches!(saved, Ok(Ok(()))) {
        revoke(inner, created.key.id, &cookie).await;
        return Err(AuthError::RefreshFailed);
    }
    inner.token.store(Some(Arc::new(token)));

    if !revoked_before_create
        && previous_key.is_some_and(|(id, owned)| owned && id != created.key.id)
    {
        // Revoking returns the remainder to the shared pool. Only keys marked
        // owned in llmux's state file are revoked; user-managed keys are left
        // alone. The switch is already complete, so this best-effort cleanup
        // runs on its own and cannot turn a successful rotation into a failure.
        let (id, _) = previous_key.unwrap_or_default();
        let inner = inner.clone();
        tokio::spawn(async move { revoke(&inner, id, &cookie).await });
    }
    Ok(())
}

async fn revoke(inner: &Inner, key_id: u64, cookie: &str) {
    let path = format!("/v1/account/keys/{key_id}");
    let _ = request(inner, Method::DELETE, &path, None, Some(cookie)).await;
}

async fn signin(inner: &Inner) -> Result<String, AuthError> {
    let body = json!({"fingerprint": inner.config.fingerprint.as_ref()});
    let (status, _, cookie) =
        request(inner, Method::POST, "/v1/auth/signin", Some(body), None).await?;
    if status != StatusCode::OK {
        return Err(AuthError::RefreshFailed);
    }
    cookie
        .filter(|cookie| !cookie.is_empty())
        .ok_or(AuthError::RefreshFailed)
}

async fn request(
    inner: &Inner,
    method: Method,
    path: &str,
    body: Option<Value>,
    cookie: Option<&str>,
) -> Result<(StatusCode, Bytes, Option<String>), AuthError> {
    let uri: Uri = format!("{}{}", inner.config.base_url.trim_end_matches('/'), path)
        .parse()
        .map_err(|_| AuthError::RefreshFailed)?;
    let payload = body
        .map(|body| serde_json::to_vec(&body).unwrap_or_default())
        .unwrap_or_default();
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, llmux_types::USER_AGENT);
    if !payload.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder
        .body(Full::new(Bytes::from(payload)))
        .map_err(|_| AuthError::RefreshFailed)?;
    tokio::time::timeout(inner.config.request_timeout, async {
        let response = inner
            .http
            .request(request)
            .await
            .map_err(|_| AuthError::RefreshFailed)?;
        let status = response.status();
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::to_owned);
        let body = Limited::new(response.into_body(), 1024 * 1024)
            .collect()
            .await
            .map_err(|_| AuthError::RefreshFailed)?
            .to_bytes();
        Ok((status, body, cookie))
    })
    .await
    .map_err(|_| AuthError::RefreshFailed)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as UrlPath, State},
        routing::{delete, get, post},
        Json, Router,
    };
    use llmux_testkit::TestServer;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Semaphore;

    const NEW_KEY: &str = "synthetic-new-dahl-key";
    const OLD_KEY: &str = "synthetic-old-dahl-key";

    #[derive(Clone)]
    struct Fake {
        calls: Arc<StdMutex<Vec<String>>>,
        allocate_gate: Option<Arc<Semaphore>>,
        delete_stalls: bool,
        balance: u64,
        old_available: u64,
        reject_allocate: bool,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                calls: Arc::default(),
                allocate_gate: None,
                delete_stalls: false,
                balance: 900_000,
                old_available: 0,
                reject_allocate: false,
            }
        }
    }

    impl Fake {
        fn push(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    async fn server(fake: Fake) -> TestServer {
        TestServer::start(
            Router::new()
                .route(
                    "/v1/auth/signin",
                    post(|State(fake): State<Fake>| async move {
                        fake.push("signin");
                        (
                            StatusCode::OK,
                            [(header::SET_COOKIE, "dahl_session=synthetic; Path=/")],
                            Json(json!({})),
                        )
                    }),
                )
                .route(
                    "/v1/account",
                    get(|State(fake): State<Fake>| async move {
                        fake.push("account");
                        Json(json!({"token_balance": fake.balance}))
                    }),
                )
                .route(
                    "/v1/account/keys",
                    get(|State(fake): State<Fake>| async move {
                        fake.push("keys");
                        Json(json!({"keys": [{"id": 7, "available_tokens": fake.old_available}]}))
                    })
                    .post(|State(fake): State<Fake>| async move {
                        fake.push("create");
                        Json(json!({"key": {"id": 42, "token": NEW_KEY}}))
                    }),
                )
                .route(
                    "/v1/account/allocate",
                    post(
                        |State(fake): State<Fake>, Json(body): Json<Value>| async move {
                            fake.push(format!("allocate:{}", body["amount"]));
                            if let Some(gate) = &fake.allocate_gate {
                                gate.acquire().await.unwrap().forget();
                            }
                            if fake.reject_allocate {
                                StatusCode::PAYMENT_REQUIRED
                            } else {
                                StatusCode::OK
                            }
                        },
                    ),
                )
                .route(
                    "/v1/account/keys/{id}",
                    delete(
                        |State(fake): State<Fake>, UrlPath(id): UrlPath<u64>| async move {
                            fake.push(format!("delete:{id}"));
                            if fake.delete_stalls {
                                std::future::pending::<()>().await;
                            }
                            StatusCode::OK
                        },
                    ),
                )
                .with_state(fake),
        )
        .await
        .unwrap()
    }

    fn config(server: &TestServer, state_path: PathBuf, timeout: Duration) -> DahlConfig {
        DahlConfig {
            base_url: server.url().to_string(),
            fingerprint: Arc::from("synthetic-fingerprint"),
            state_path,
            allocation_tokens: Some(500_000),
            allocate_entire_pool: false,
            request_timeout: timeout,
        }
    }

    fn write_old_state(path: &Path) {
        fs::write(
            path,
            format!(r#"{{"key_id":7,"token":"{OLD_KEY}","owned":true}}"#),
        )
        .unwrap();
    }

    fn bearer(source: &DahlCredentialSource) -> String {
        match source.current().unwrap() {
            AuthMaterial::Header { value, .. } => value.to_str().unwrap().to_string(),
            _ => panic!("Dahl uses an authorization header"),
        }
    }

    #[tokio::test]
    async fn cancelled_refresh_still_installs_replacement() {
        let gate = Arc::new(Semaphore::new(0));
        let fake = Fake {
            allocate_gate: Some(gate.clone()),
            ..Fake::default()
        };
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        write_old_state(&state);
        let source =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();

        // Drop the caller's refresh after Dahl has started allocating tokens to
        // the replacement, as the gateway request deadline does.
        let mut refresh = Box::pin(source.refresh());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = &mut refresh => panic!("allocation is gated"),
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {
                        if fake.calls().iter().any(|call| call.starts_with("allocate:")) {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .unwrap();
        drop(refresh);
        gate.add_permits(1);

        tokio::time::timeout(Duration::from_secs(5), async {
            while bearer(&source) != format!("Bearer {NEW_KEY}") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled caller must not abandon the allocated replacement");
        assert!(fs::read_to_string(&state).unwrap().contains(NEW_KEY));
    }

    #[tokio::test]
    async fn persist_failure_revokes_allocated_replacement() {
        let fake = Fake::default();
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        // First start with a state directory that does not exist yet: the
        // reviewer's example, where the whole pool would otherwise be stranded.
        let state = dir.path().join("missing").join("dahl-state.json");

        let started =
            DahlCredentialSource::start(config(&server, state, Duration::from_secs(5))).await;

        assert!(started.is_err());
        assert_eq!(
            fake.calls(),
            [
                "signin",
                "keys",
                "account",
                "create",
                "allocate:500000",
                "delete:42"
            ]
            .map(str::to_string),
            "an unpersisted replacement must be revoked to return its allocation"
        );
    }

    #[tokio::test]
    async fn stalled_old_key_cleanup_does_not_fail_rotation() {
        let fake = Fake {
            delete_stalls: true,
            ..Fake::default()
        };
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        write_old_state(&state);
        let source =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();

        let refreshed = tokio::time::timeout(Duration::from_secs(2), source.refresh()).await;

        assert!(
            matches!(refreshed, Ok(Ok(()))),
            "cleanup must not hold the switch"
        );
        assert_eq!(bearer(&source), format!("Bearer {NEW_KEY}"));
        assert!(fs::read_to_string(&state).unwrap().contains(NEW_KEY));
    }

    async fn refresh_old_owned_key(
        fake: Fake,
        entire_pool: bool,
    ) -> (
        Result<(), AuthError>,
        DahlCredentialSource,
        tempfile::TempDir,
        TestServer,
    ) {
        let server = server(fake).await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        write_old_state(&state);
        let mut config = config(&server, state, Duration::from_secs(5));
        if entire_pool {
            config.allocation_tokens = None;
            config.allocate_entire_pool = true;
        }
        let source = DahlCredentialSource::start(config).await.unwrap();
        let refreshed = source.refresh().await;
        (refreshed, source, dir, server)
    }

    #[tokio::test]
    async fn entire_pool_frees_old_allocation_before_creating_replacement() {
        let fake = Fake {
            balance: 100,
            old_available: 50,
            ..Fake::default()
        };
        let (refreshed, source, _dir, _server) = refresh_old_owned_key(fake.clone(), true).await;

        assert!(refreshed.is_ok());
        assert_eq!(bearer(&source), format!("Bearer {NEW_KEY}"));
        assert_eq!(
            fake.calls(),
            [
                "signin",
                "keys",
                "account",
                "delete:7",
                "create",
                "allocate:150"
            ]
            .map(str::to_string),
            "old allocation returns to the pool first and is revoked only once"
        );
    }

    #[tokio::test]
    async fn empty_pool_fails_without_creating_or_switching() {
        let fake = Fake {
            balance: 0,
            ..Fake::default()
        };
        let (refreshed, source, _dir, _server) = refresh_old_owned_key(fake.clone(), false).await;

        assert!(refreshed.is_err());
        assert_eq!(bearer(&source), format!("Bearer {OLD_KEY}"));
        assert_eq!(
            fake.calls(),
            ["signin", "keys", "account"].map(str::to_string)
        );
    }

    #[tokio::test]
    async fn rejected_allocation_revokes_replacement_and_keeps_old_key() {
        let fake = Fake {
            reject_allocate: true,
            ..Fake::default()
        };
        let (refreshed, source, dir, _server) = refresh_old_owned_key(fake.clone(), false).await;

        assert!(refreshed.is_err());
        assert_eq!(bearer(&source), format!("Bearer {OLD_KEY}"));
        assert_eq!(
            fake.calls(),
            [
                "signin",
                "keys",
                "account",
                "create",
                "allocate:500000",
                "delete:42"
            ]
            .map(str::to_string)
        );
        let persisted = fs::read_to_string(dir.path().join("dahl-state.json")).unwrap();
        assert!(persisted.contains(OLD_KEY) && !persisted.contains(NEW_KEY));
    }

    #[tokio::test]
    async fn start_rejects_unsafe_config_and_unusable_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        let base = |base_url: &str, timeout: Duration| DahlConfig {
            base_url: base_url.to_string(),
            fingerprint: Arc::from("synthetic-fingerprint"),
            state_path: state.clone(),
            allocation_tokens: Some(1),
            allocate_entire_pool: false,
            request_timeout: timeout,
        };
        for (url, timeout) in [
            ("https://dahl.invalid", Duration::ZERO),
            ("http://dahl.invalid", Duration::from_secs(1)),
            ("https://user@dahl.invalid", Duration::from_secs(1)),
            ("not a uri", Duration::from_secs(1)),
        ] {
            assert!(matches!(
                DahlCredentialSource::start(base(url, timeout)).await,
                Err(AuthError::RefreshFailed)
            ));
        }
        for contents in ["not json", r#"{"key_id":0,"token":"x","owned":true}"#] {
            fs::write(&state, contents).unwrap();
            assert!(matches!(
                DahlCredentialSource::start(base("https://dahl.invalid", Duration::from_secs(1)))
                    .await,
                Err(AuthError::Unavailable)
            ));
        }
    }
}
