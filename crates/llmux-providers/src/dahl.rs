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
    http_client, is_https_or_loopback_http, AccountIdentity, AuthError, AuthMaterial,
    CredentialSource, HttpClient,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct DahlConfig {
    pub base_url: String,
    pub fingerprint: Arc<str>,
    pub state_path: PathBuf,
    pub allocation_tokens: Option<u64>,
    pub allocate_entire_pool: bool,
    pub request_timeout: Duration,
}

impl DahlConfig {
    /// The state file and the device fingerprint name the Dahl account; the
    /// key recorded inside the file rotates. Both are known before any
    /// sign-in, so a source that loads degraded still carries the account's
    /// spend.
    pub fn account_identity(&self) -> AccountIdentity {
        AccountIdentity::from_coordinates([
            "dahl".to_owned(),
            self.state_path.display().to_string(),
            self.fingerprint.to_string(),
        ])
    }
}

/// The local state file. `key_id`/`token`/`owned` describe the current key
/// (absent, written as 0/""/false, before the first key exists).
/// `pending_key_id` is a write-ahead record of a replacement that may already
/// hold allocated tokens but is not current yet; the next rotation revokes it,
/// returning those tokens to the pool after a crash or shutdown.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct DahlState {
    #[serde(default)]
    key_id: u64,
    #[serde(default)]
    token: String,
    #[serde(default)]
    owned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_key_id: Option<u64>,
}

impl DahlState {
    fn load(path: &Path) -> io::Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let state: Self = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Dahl state file"))?;
        let no_key = state.key_id == 0 && state.token.is_empty();
        let usable = state.key_id != 0 && !state.token.is_empty();
        if !usable && !(no_key && state.pending_key_id.is_some()) {
            // Fail closed: a damaged record may name an owned, funded key, and
            // replacing it automatically would strand that allocation.
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Dahl state file has no usable key",
            ));
        }
        Ok(Some(state))
    }

    fn current(&self) -> Option<(u64, bool)> {
        (self.key_id != 0).then_some((self.key_id, self.owned))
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
    /// When this source installed the key by rotation or adoption; `None` for
    /// a key loaded at startup.
    installed_at: Option<Instant>,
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
        // Local validation is `Unavailable`: no retry can fix these.
        if config.request_timeout.is_zero() {
            return Err(AuthError::Unavailable);
        }
        let uri: Uri = config
            .base_url
            .parse()
            .map_err(|_| AuthError::Unavailable)?;
        if uri.authority().is_none()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || !is_https_or_loopback_http(&uri)
        {
            return Err(AuthError::Unavailable);
        }
        let state = DahlState::load(&config.state_path).map_err(|_| AuthError::Unavailable)?;
        let initial = state
            .filter(|state| state.current().is_some())
            .map(|state| make_token(state.key_id, state.owned, &state.token, None))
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

    fn account_identity(&self) -> Option<AccountIdentity> {
        Some(self.inner.config.account_identity())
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
            // Another gateway (slot canary, hot reload) may share this state
            // file. The file lock serializes rotations across processes, and
            // the state is re-read under it.
            let lock = lock_state(&inner.config.state_path).await?;
            let path = inner.config.state_path.clone();
            let disk = tokio::task::spawn_blocking(move || DahlState::load(&path))
                .await
                .map_err(|_| AuthError::RefreshFailed)?
                .map_err(|_| AuthError::Unavailable)?
                .unwrap_or_default();
            if disk.current().is_some() && disk.current() != before {
                let token = make_token(disk.key_id, disk.owned, &disk.token, Some(Instant::now()))?;
                inner.token.store(Some(Arc::new(token)));
                return Ok(());
            }
            // The executor cannot say which key a 401 rejected. For a key this
            // source just installed, the rejection may belong to a request
            // sent with the previous key, so rotation first checks the account
            // key list and keeps the fresh key if Dahl still lists it active.
            let fresh = inner.token.load().as_ref().and_then(|token| {
                token
                    .installed_at
                    .is_some_and(|at| at.elapsed() < inner.config.request_timeout)
                    .then_some(token.key_id)
            });
            let rotated = rotate(&inner, before, disk, fresh).await;
            drop(lock);
            rotated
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

async fn lock_state(state_path: &Path) -> Result<fs::File, AuthError> {
    let mut path = state_path.as_os_str().to_owned();
    path.push(".lock");
    tokio::task::spawn_blocking(move || {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(PathBuf::from(path))?;
        file.lock()?;
        Ok::<_, io::Error>(file)
    })
    .await
    .map_err(|_| AuthError::RefreshFailed)?
    .map_err(|_| AuthError::RefreshFailed)
}

/// Saves `state`; a failure after the file was already replaced (for example
/// a failed directory fsync) still counts, so a key the file names is never
/// revoked.
async fn persist(inner: &Inner, state: DahlState) -> bool {
    let path = inner.config.state_path.clone();
    tokio::task::spawn_blocking(move || {
        state.save(&path).is_ok()
            || DahlState::load(&path).is_ok_and(|saved| saved.as_ref() == Some(&state))
    })
    .await
    .unwrap_or(false)
}

fn make_token(
    key_id: u64,
    owned: bool,
    key: &str,
    installed_at: Option<Instant>,
) -> Result<Token, AuthError> {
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
        installed_at,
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
    #[serde(default)]
    status: Option<String>,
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

async fn rotate(
    inner: &Arc<Inner>,
    previous_key: Option<(u64, bool)>,
    disk: DahlState,
    fresh_key: Option<u64>,
) -> Result<(), AuthError> {
    // Until the account API shows that a fresh key is gone, a failure is
    // inconclusive: keep the fresh key rather than report a failed refresh,
    // which would disable a credential whose current key may work.
    let stop = |error| {
        if fresh_key.is_some() {
            Ok(())
        } else {
            Err(error)
        }
    };
    let cookie = match signin(inner).await {
        Ok(cookie) => cookie,
        Err(error) => return stop(error),
    };
    if let Some(pending) = disk.pending_key_id {
        // A replacement an earlier process created but never made current;
        // revoking it returns whatever was allocated to it. If that fails,
        // stop: funding another key would overwrite this recovery record.
        if !revoke(inner, pending, &cookie).await {
            return stop(AuthError::RefreshFailed);
        }
    }
    let keys = match request(inner, Method::GET, "/v1/account/keys", None, Some(&cookie)).await {
        Ok((StatusCode::OK, body, _)) => serde_json::from_slice::<KeysResponse>(&body).ok(),
        _ => None,
    };
    let Some(keys) = keys else {
        return stop(AuthError::RefreshFailed);
    };
    if fresh_key.is_some_and(|id| {
        keys.keys.iter().any(|key| {
            key.id == id
                && key.available_tokens > 0
                && key
                    .status
                    .as_deref()
                    .is_none_or(|status| status == "active")
        })
    }) {
        return Ok(());
    }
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

    // Record the replacement before funding it, so a crash or shutdown from
    // here on leaves a state file that names it for the next rotation.
    let write_ahead = DahlState {
        pending_key_id: Some(created.key.id),
        ..disk
    };
    if !persist(inner, write_ahead).await {
        revoke(inner, created.key.id, &cookie).await;
        return Err(AuthError::RefreshFailed);
    }

    // From here on the replacement may hold allocated tokens. Any failure
    // before it is persisted and current revokes it, which returns its
    // allocation to the shared pool instead of stranding it.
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
    let Ok(token) = make_token(
        created.key.id,
        true,
        &created.key.token,
        Some(Instant::now()),
    ) else {
        revoke(inner, created.key.id, &cookie).await;
        return Err(AuthError::RefreshFailed);
    };

    let state = DahlState {
        key_id: created.key.id,
        token: created.key.token,
        owned: true,
        pending_key_id: None,
    };
    if !persist(inner, state).await {
        // The file still names the replacement as pending, so a repeat
        // revoke at the next rotation is harmless.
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

/// Revokes a key; true when Dahl confirms it or it is already gone.
async fn revoke(inner: &Inner, key_id: u64, cookie: &str) -> bool {
    let path = format!("/v1/account/keys/{key_id}");
    matches!(
        request(inner, Method::DELETE, &path, None, Some(cookie)).await,
        Ok((
            StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND,
            _,
            _
        ))
    )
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
        /// The account key list omits the replacement, as for a key Dahl
        /// itself rejects.
        hide_replacement: bool,
        fail_delete: Option<u64>,
        account_down: Arc<std::sync::atomic::AtomicBool>,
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
                hide_replacement: false,
                fail_delete: None,
                account_down: Arc::default(),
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
                        if fake.account_down.load(std::sync::atomic::Ordering::Relaxed) {
                            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                        }
                        let calls = fake.calls();
                        let mut keys = Vec::new();
                        if !calls.iter().any(|call| call == "delete:7") {
                            keys.push(json!({"id": 7, "status": "active", "available_tokens": fake.old_available}));
                        }
                        if !fake.hide_replacement
                            && calls.iter().any(|call| call.starts_with("allocate:"))
                            && !calls.iter().any(|call| call == "delete:42")
                        {
                            keys.push(json!({"id": 42, "status": "active", "available_tokens": 500_000}));
                        }
                        (StatusCode::OK, Json(json!({"keys": keys})))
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
                            if fake.fail_delete == Some(id) {
                                StatusCode::INTERNAL_SERVER_ERROR
                            } else {
                                StatusCode::OK
                            }
                        },
                    ),
                )
                .with_state(fake),
        )
        .await
        .unwrap()
    }

    async fn server_with(fake: Fake) -> TestServer {
        server(fake).await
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

    async fn wait_for_call(fake: &Fake, call: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !fake.calls().iter().any(|seen| seen == call) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {call}: {:?}", fake.calls()));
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
    async fn unwritable_state_location_fails_before_any_allocation() {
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
            Vec::<String>::new(),
            "nothing is created or funded when the state cannot be locked"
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
                Err(AuthError::Unavailable)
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

    #[tokio::test]
    async fn late_rejection_of_previous_key_does_not_rotate_fresh_replacement() {
        let fake = Fake::default();
        let (first, source, _dir, _server) = refresh_old_owned_key(fake.clone(), false).await;
        assert!(first.is_ok());
        wait_for_call(&fake, "delete:7").await;
        let calls = fake.calls().len();

        // A request sent with the old key gets its 401 after the switch.
        let late = source.refresh().await;

        assert!(late.is_ok());
        assert_eq!(bearer(&source), format!("Bearer {NEW_KEY}"));
        assert_eq!(
            fake.calls()[calls..],
            ["signin".to_string(), "keys".to_string()],
            "the fresh key is listed active with tokens, so it is kept"
        );
    }

    #[tokio::test]
    async fn second_source_adopts_key_rotated_by_another_gateway() {
        let fake = Fake::default();
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        write_old_state(&state);
        let live =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();
        let candidate =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();
        live.refresh().await.unwrap();
        wait_for_call(&fake, "delete:7").await;
        let calls = fake.calls().len();

        let adopted = candidate.refresh().await;

        assert!(adopted.is_ok());
        assert_eq!(bearer(&candidate), format!("Bearer {NEW_KEY}"));
        assert_eq!(
            fake.calls().len(),
            calls,
            "the second gateway must not fund another replacement: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn replacement_is_recorded_before_allocation_and_recovered_after_a_crash() {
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
        let refresh = tokio::spawn(async move { source.refresh().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !fake
                .calls()
                .iter()
                .any(|call| call.starts_with("allocate:"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // While Dahl may be funding the replacement, the state file already
        // names it, so a process that dies here can return its tokens later.
        let during: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        assert_eq!(during["key_id"], 7);
        assert_eq!(during["pending_key_id"], 42);

        // Simulate that crash: a new gateway starts from this exact file.
        let crashed = dir.path().join("crashed-state.json");
        fs::copy(&state, &crashed).unwrap();
        let recovered_fake = Fake::default();
        let recovered_server = server_with(recovered_fake.clone()).await;
        let recovered = DahlCredentialSource::start(config(
            &recovered_server,
            crashed.clone(),
            Duration::from_secs(5),
        ))
        .await
        .unwrap();
        recovered.refresh().await.unwrap();

        assert_eq!(
            recovered_fake.calls()[..2],
            ["signin".to_string(), "delete:42".to_string()],
            "the stranded pending replacement is revoked first"
        );
        let after: Value = serde_json::from_slice(&fs::read(&crashed).unwrap()).unwrap();
        assert!(after.get("pending_key_id").is_none(), "{after}");
        gate.add_permits(1);
        refresh.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_state_file_is_kept_when_only_directory_sync_fails() {
        use std::os::unix::fs::PermissionsExt;
        let fake = Fake::default();
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state = state_dir.join("dahl-state.json");
        write_old_state(&state);
        let source =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();
        // Write and search but no read: rename succeeds, directory fsync fails.
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o300)).unwrap();

        let refreshed = source.refresh().await;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(refreshed.is_ok());
        assert_eq!(bearer(&source), format!("Bearer {NEW_KEY}"));
        assert!(
            !fake.calls().contains(&"delete:42".to_string()),
            "{:?}",
            fake.calls()
        );
        assert!(fs::read_to_string(&state).unwrap().contains(NEW_KEY));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn final_save_failure_revokes_replacement_and_keeps_old_key() {
        use std::os::unix::fs::PermissionsExt;
        let gate = Arc::new(Semaphore::new(0));
        let fake = Fake {
            allocate_gate: Some(gate.clone()),
            ..Fake::default()
        };
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state = state_dir.join("dahl-state.json");
        write_old_state(&state);
        let source = Arc::new(
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap(),
        );
        let refreshing = source.clone();
        let refresh = tokio::spawn(async move { refreshing.refresh().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !fake
                .calls()
                .iter()
                .any(|call| call.starts_with("allocate:"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o500)).unwrap();
        gate.add_permits(1);

        let refreshed = refresh.await.unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(refreshed.is_err());
        assert_eq!(bearer(&source), format!("Bearer {OLD_KEY}"));
        assert_eq!(fake.calls().last().map(String::as_str), Some("delete:42"));
    }

    #[tokio::test]
    async fn rejected_fresh_key_is_rotated_again() {
        let fake = Fake {
            hide_replacement: true,
            ..Fake::default()
        };
        let (first, source, _dir, _server) = refresh_old_owned_key(fake.clone(), false).await;
        assert!(first.is_ok());
        wait_for_call(&fake, "delete:7").await;
        let calls = fake.calls().len();

        // Dahl rejects the replacement itself; its key list no longer shows it.
        let again = source.refresh().await;

        assert!(again.is_ok());
        assert!(
            fake.calls()[calls..].iter().any(|call| call == "create"),
            "{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn failed_recovery_revoke_keeps_pending_record_and_funds_nothing() {
        let fake = Fake {
            fail_delete: Some(42),
            ..Fake::default()
        };
        let server = server(fake.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("dahl-state.json");
        fs::write(
            &state,
            format!(r#"{{"key_id":7,"token":"{OLD_KEY}","owned":true,"pending_key_id":42}}"#),
        )
        .unwrap();
        let source =
            DahlCredentialSource::start(config(&server, state.clone(), Duration::from_secs(5)))
                .await
                .unwrap();

        let refreshed = source.refresh().await;

        assert!(refreshed.is_err());
        assert_eq!(fake.calls(), ["signin", "delete:42"].map(str::to_string));
        let after: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        assert_eq!(
            after["pending_key_id"], 42,
            "the recovery record must survive"
        );
        assert_eq!(bearer(&source), format!("Bearer {OLD_KEY}"));
    }

    #[tokio::test]
    async fn unavailable_account_check_keeps_fresh_replacement() {
        let fake = Fake::default();
        let (first, source, _dir, _server) = refresh_old_owned_key(fake.clone(), false).await;
        assert!(first.is_ok());
        wait_for_call(&fake, "delete:7").await;
        fake.account_down
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let calls = fake.calls().len();

        // A late 401 for the old key arrives while Dahl's account API is down.
        let late = source.refresh().await;

        assert!(
            late.is_ok(),
            "an inconclusive check must not disable the fresh key"
        );
        assert_eq!(bearer(&source), format!("Bearer {NEW_KEY}"));
        assert!(!fake.calls()[calls..].iter().any(|call| call == "create"));
    }
}
