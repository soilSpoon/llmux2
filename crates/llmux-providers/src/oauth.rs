//! OAuth 2.0 refresh-token grant credentials (RFC 6749 section 6).

use arc_swap::{ArcSwap, ArcSwapOption};
use async_trait::async_trait;
use bytes::Bytes;
use http::{header, HeaderValue, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use llmux_types::{
    http_client, is_https_or_loopback_http, AccountIdentity, AuthError, AuthMaterial,
    CredentialSource, HttpClient,
};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time::Instant,
};

const MAX_TOKEN_FILE_BYTES: u64 = 64 * 1024;
/// How many rotation edges the provenance sidecar keeps and how many hops an
/// attribution walk may take. Older edges fall off, so a gateway that has not
/// touched the file for a long time starts fresh rather than guessing.
const MAX_PROVENANCE_EDGES: usize = 32;

/// Secrets are intentionally not Debug. No endpoint response is included in errors.
#[derive(Clone)]
pub struct OAuthConfig {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub refresh_token: String,
    pub scopes: Option<Vec<String>>,
    /// Additional form fields; standard OAuth refresh fields cannot be overridden.
    pub extra_params: Vec<(String, String)>,
    /// Token response field used as the bearer credential. Defaults to `access_token`;
    /// OIDC issuers may require `id_token` instead.
    pub token_field: String,
    /// Shared source and best-effort atomic storage for rotated refresh tokens.
    pub refresh_token_path: Option<PathBuf>,
    pub refresh_skew: Duration,
    pub request_timeout: Duration,
}

impl OAuthConfig {
    pub fn new(token_url: String, client_id: String, refresh_token: String) -> Self {
        Self {
            token_url,
            client_id,
            refresh_token,
            client_secret: None,
            scopes: None,
            extra_params: Vec::new(),
            token_field: "access_token".into(),
            refresh_token_path: None,
            refresh_skew: Duration::from_secs(60),
            request_timeout: Duration::from_secs(30),
        }
    }

    /// The account a rebuild compares, named without signing in: the token
    /// endpoint, the client, the field the bearer is read from, the refresh
    /// token's home and the fingerprint of the token this config read. The
    /// access token is deliberately absent because it changes on every
    /// exchange. A sidecar file is named by its path, since the operator
    /// replaces the login there; the token it holds joins as a fingerprint,
    /// because a rotation stays the same login while another login dropped
    /// into the same file is a new one. Only fingerprints are kept.
    pub fn account_identity(&self) -> AccountIdentity {
        AccountIdentity::from_coordinates(identity_coordinates(self))
            .with_lineage(recorded_lineage(self))
    }
}

/// The tokens this login provably owned when the config was read: the token it
/// holds and every rotation the gateway recorded on the way to it. A reload
/// whose exchange rotated the file and was then refused the bearer leaves no
/// live source behind, so this chain is what still names the login it rotated;
/// without it the next build would read the rotated token as a fresh account
/// and hand it a new daily window. The walk follows only edges this gateway
/// wrote under the token file's lock, so a login the operator dropped into the
/// file starts at its own fingerprint with nothing behind it.
fn recorded_lineage(config: &OAuthConfig) -> Vec<String> {
    let fingerprint = token_fingerprint(&config.refresh_token);
    let edges = match config.refresh_token_path {
        Some(ref path) => read_provenance(path),
        None => Vec::new(),
    };
    let mut lineage = proven_chain(&fingerprint, &edges);
    lineage.push(fingerprint);
    lineage
}

/// The recorded predecessors of `token`, oldest first and bounded by the edge
/// window, so a chain that lost its root stops instead of running forever.
fn proven_chain(token: &str, edges: &[(String, String)]) -> Vec<String> {
    let mut chain = Vec::new();
    let mut probe = token;
    for _ in 0..edges.len() {
        let Some((previous, _)) = edges.iter().rev().find(|(_, next)| next == probe) else {
            break;
        };
        chain.push(previous.clone());
        probe = previous;
    }
    chain.reverse();
    chain
}

/// The coordinates `OAuthConfig::account_identity` compares.
fn identity_coordinates(config: &OAuthConfig) -> Vec<String> {
    vec![
        "oauth".to_owned(),
        config.token_url.clone(),
        config.client_id.clone(),
        config.token_field.clone(),
        match &config.refresh_token_path {
            Some(path) => format!("refresh-file:{}", path.display()),
            None => format!("refresh-token:{}", token_fingerprint(&config.refresh_token)),
        },
    ]
}

struct Token {
    auth: AuthMaterial,
    expires: Instant,
    refresh_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
    error: Option<String>,
    /// Non-standard fields (for example OIDC `id_token`); the configured
    /// `token_field` is looked up here when it is not `access_token`.
    #[serde(flatten)]
    extra: std::collections::HashMap<String, serde_json::Value>,
}

struct RefreshState {
    refresh_token: String,
    last_disk_token: Option<String>,
    peer_token_pending: bool,
    result: Result<(), AuthError>,
}

enum RefreshError {
    Rejected,
    TimedOut,
    Failed,
}

struct Inner {
    config: OAuthConfig,
    uri: Uri,
    http: HttpClient,
    token: ArcSwapOption<Token>,
    generation: AtomicU64,
    state: Mutex<RefreshState>,
    sidecar_open: Arc<Semaphore>,
    token_read: Arc<Semaphore>,
    changed: Notify,
    /// The coordinates a rebuild compares, captured before the refresh token
    /// moved into the rotating state: the token endpoint, the client, the
    /// bearer field and the refresh token's home.
    identity_parts: Vec<String>,
    /// Fingerprints of every refresh token this source has owned. A rebuild
    /// compares them so its own rotation carries while a login the operator
    /// dropped into the same file starts fresh.
    lineage: ArcSwap<Vec<String>>,
}

/// A cached credential source. `start` fetches the initial token; subsequent
/// automatic refreshes run only in a background task. Dropping it aborts that task.
pub struct OAuthCredentialSource {
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

impl OAuthCredentialSource {
    pub async fn start(mut config: OAuthConfig) -> Result<Self, AuthError> {
        // Local validation, never a remote refusal: a token URL the config
        // cannot use is `Unavailable`, which keeps a failed load fail-closed
        // instead of scheduling retries for an answer no attempt can change.
        let uri: Uri = config
            .token_url
            .parse()
            .map_err(|_| AuthError::Unavailable)?;
        if uri.authority().is_none()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || !is_https_or_loopback_http(&uri)
            || config.request_timeout.is_zero()
            || config.extra_params.iter().any(|(key, _)| {
                matches!(
                    key.as_str(),
                    "grant_type" | "client_id" | "client_secret" | "refresh_token" | "scope"
                )
            })
        {
            return Err(AuthError::Unavailable);
        }
        let identity_parts = identity_coordinates(&config);
        // A source owns the token its config named and the rotations the
        // gateway recorded on the way to it: for a file-backed login that is
        // the account's starting point, including a rotation a refused
        // exchange already wrote before it gave up. The chain is what names the
        // login to the build that does recover, so its spent window carries
        // instead of refilling. Every later token joins the lineage only when
        // the endpoint issued it for a token this source already owned (see
        // `refresh_once`), so a login another sign-in dropped into the same file
        // is never claimed, however many times a running build reads it.
        let lineage = ArcSwap::from_pointee(recorded_lineage(&config));
        let refresh_token = std::mem::take(&mut config.refresh_token);
        let last_disk_token = config
            .refresh_token_path
            .as_ref()
            .map(|_| refresh_token.clone());
        let inner = Arc::new(Inner {
            config,
            uri,
            http: http_client(),
            token: ArcSwapOption::empty(),
            generation: AtomicU64::new(0),
            changed: Notify::new(),
            state: Mutex::new(RefreshState {
                refresh_token,
                last_disk_token,
                peer_token_pending: false,
                result: Err(AuthError::RefreshFailed),
            }),
            sidecar_open: Arc::new(Semaphore::new(1)),
            token_read: Arc::new(Semaphore::new(1)),
            identity_parts,
            lineage,
        });
        inner.refresh().await?;
        let task = tokio::spawn(background(Arc::downgrade(&inner)));
        Ok(Self { inner, task })
    }
}

impl Drop for OAuthCredentialSource {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait]
impl CredentialSource for OAuthCredentialSource {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        self.inner
            .token
            .load()
            .as_ref()
            .filter(|t| Instant::now() < t.expires)
            .map(|t| t.auth.clone())
            .ok_or(AuthError::Unavailable)
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        self.inner.refresh().await
    }

    fn account_identity(&self) -> Option<AccountIdentity> {
        Some(
            AccountIdentity::from_coordinates(self.inner.identity_parts.iter().cloned())
                .with_lineage(self.inner.lineage.load().iter().cloned()),
        )
    }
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
        let mut state = self.state.lock().await;
        if self.generation.load(Ordering::Acquire) != generation {
            return state.result;
        }
        let result = self.refresh_shared(&mut state).await;
        state.result = result;
        self.generation.fetch_add(1, Ordering::Release);
        result
    }

    /// Whether `token` is one this source owns: the token its config named, or
    /// a rotation the endpoint issued for a token it already owned. A rebuild
    /// compares these lineages, so the token this build wrote for the same
    /// login matches the one the next build reads, while a token another
    /// sign-in dropped into the file shares none.
    fn owns(&self, token: &str) -> bool {
        self.owns_fingerprint(&token_fingerprint(token))
    }

    fn owns_fingerprint(&self, fingerprint: &str) -> bool {
        self.lineage.load().iter().any(|owned| owned == fingerprint)
    }

    /// Record that this source owns `token`. Only the token the config named
    /// and rotations the endpoint issued to an already-owned token qualify; a
    /// token a reload merely read from the file may be another sign-in's and
    /// must never be claimed. A rebuild compares the lineages, so the token
    /// this build writes for the same login matches the one the next build
    /// reads, while a token the operator dropped in from another login shares
    /// none. Only fingerprints are kept.
    fn note_token(&self, token: &str) {
        if self.owns(token) {
            return;
        }
        let fingerprint = token_fingerprint(token);
        let current = self.lineage.load();
        let mut next = Vec::with_capacity(current.len() + 1);
        next.extend(current.iter().cloned());
        next.push(fingerprint);
        // A rebuild compares against the token the previous build wrote last;
        // older fingerprints only lengthen the list.
        const KEEP: usize = 8;
        if next.len() > KEEP {
            let excess = next.len() - KEEP;
            next.drain(..excess);
        }
        self.lineage.store(Arc::new(next));
    }

    async fn refresh_shared(&self, state: &mut RefreshState) -> Result<(), AuthError> {
        let timeout = self.config.request_timeout;
        let preflight = Instant::now() + timeout;
        let _file_lock = match self.config.refresh_token_path.clone() {
            Some(path) => {
                let permit = self
                    .sidecar_open
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| AuthError::RefreshTimedOut)?;
                tokio::time::timeout_at(preflight, lock_token_file(path, permit))
                    .await
                    .map_err(|_| AuthError::RefreshTimedOut)?
            }
            None => None,
        };
        self.reload_refresh_token(state, preflight).await?;
        let deadline = Instant::now() + timeout;
        let mut result = self.refresh_once(state, timeout).await;
        if matches!(result, Err(RefreshError::Rejected))
            && self.reload_refresh_token(state, deadline).await?
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            result = if remaining.is_zero() {
                Err(RefreshError::TimedOut)
            } else {
                self.refresh_once(state, remaining).await
            };
        }
        result.map_err(|err| match err {
            RefreshError::TimedOut if state.peer_token_pending => AuthError::RefreshTimedOut,
            _ => AuthError::RefreshFailed,
        })
    }

    async fn reload_refresh_token(
        &self,
        state: &mut RefreshState,
        deadline: Instant,
    ) -> Result<bool, AuthError> {
        let Some(path) = self.config.refresh_token_path.clone() else {
            return Ok(false);
        };
        let permit = self
            .token_read
            .clone()
            .try_acquire_owned()
            .map_err(|_| AuthError::RefreshTimedOut)?;
        // The token and the proof that may explain it are read in one blocking
        // task under the same permit and deadline: a sidecar on a shared
        // filesystem must not outlive the refresh that is holding the token
        // file's lock. A timeout leaves the token unclaimed, so the next
        // refresh reads and attributes it again.
        let read =
            tokio::task::spawn_blocking(move || -> io::Result<(String, Vec<(String, String)>)> {
                let _permit = permit;
                let mut raw = String::new();
                fs::File::open(&path)?
                    .take(MAX_TOKEN_FILE_BYTES + 1)
                    .read_to_string(&mut raw)?;
                Ok((raw, read_provenance(&path)))
            });
        let Ok(Ok((raw, edges))) = tokio::time::timeout_at(deadline, read)
            .await
            .map_err(|_| AuthError::RefreshTimedOut)?
        else {
            return Ok(false);
        };
        let token = raw.trim_end_matches(['\r', '\n']);
        if raw.len() as u64 > MAX_TOKEN_FILE_BYTES
            || token.is_empty()
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Ok(false);
        }
        // Reading the file only detects a change: the token there may come
        // from another sign-in, so it joins the lineage only with the sidecar
        // proof that it is a rotation of a token this source owns. A peer
        // gateway that rotated the shared login wrote that edge under the same
        // lock; a login the operator dropped in has no edge.
        //
        // An unchanged file can be behind memory after a failed write.
        if state.last_disk_token.as_deref() == Some(token) {
            return Ok(false);
        }
        state.last_disk_token = Some(token.to_owned());
        // Gateways that share one refresh-token file rotate the login in turn:
        // each writes the edge it accepted under the same lock, so a peer's
        // token is attributable when walking the recorded edges backwards
        // reaches a token this source already owned. Arbitrary contents are
        // not proof: a sign-in that dropped a token into the file leaves no
        // edge, and a chain that ends outside the lineage proves nothing.
        if proven_owner(&self.lineage.load(), &token_fingerprint(token), &edges) {
            self.note_token(token);
        }
        if state.refresh_token == token {
            return Ok(false);
        }
        state.refresh_token = token.to_owned();
        state.peer_token_pending = true;
        Ok(true)
    }

    async fn refresh_once(
        &self,
        state: &mut RefreshState,
        timeout: Duration,
    ) -> Result<(), RefreshError> {
        // Only a rotation the endpoint issues for a token this source owns may
        // join the lineage. A token read from the file can be another sign-in's,
        // and claiming its rotation would hand that account this one's spent
        // windows after the next reload.
        let presented = state.refresh_token.clone();
        let presented_owned = self.owns(&presented);
        let (mut response, started, success) =
            match tokio::time::timeout(timeout, self.fetch(&presented))
                .await
                .map_err(|_| RefreshError::TimedOut)?
            {
                Err(RefreshError::Rejected) => {
                    state.peer_token_pending = false;
                    return Err(RefreshError::Rejected);
                }
                other => other?,
            };
        if let Some(rotated) = response.refresh_token.take().filter(|t| !t.is_empty()) {
            state.refresh_token = rotated;
            state.peer_token_pending = false;
            if let Some(path) = self.config.refresh_token_path.clone() {
                let token = state.refresh_token.clone();
                let previous = presented.clone();
                if matches!(
                    tokio::task::spawn_blocking(move || {
                        // Record which token this rotation replaced before the
                        // new one is visible, so a peer sharing the file can
                        // link it without trusting the file's bare contents.
                        // The proof is best effort: the issuer may already
                        // have invalidated the presented token, so a sidecar
                        // failure must never cost the rotation itself.
                        let _proof = append_provenance(
                            &path,
                            &token_fingerprint(&previous),
                            &token_fingerprint(&token),
                        );
                        persist_token(&path, &token)
                    })
                    .await,
                    Ok(Ok(()))
                ) {
                    state.last_disk_token = Some(state.refresh_token.clone());
                }
            }
            // The rotation counts as this source's only when the exchange was
            // made with a token it owned; otherwise it belongs to whoever
            // signed in at the file, and the file still receives it.
            if presented_owned {
                self.note_token(&state.refresh_token);
            }
        }
        let token = self
            .validate_response(response, started, success)
            .map_err(|_| RefreshError::Failed)?;
        state.peer_token_pending = false;
        self.token.store(Some(Arc::new(token)));
        self.changed.notify_one();
        Ok(())
    }

    async fn fetch(
        &self,
        refresh_token: &str,
    ) -> Result<(TokenResponse, Instant, bool), RefreshError> {
        let mut fields = vec![
            ("grant_type", "refresh_token"),
            ("client_id", &self.config.client_id),
            ("refresh_token", refresh_token),
        ];
        if let Some(secret) = &self.config.client_secret {
            fields.push(("client_secret", secret));
        }
        let scope = self.config.scopes.as_ref().map(|s| s.join(" "));
        if let Some(scope) = &scope {
            fields.push(("scope", scope));
        }
        fields.extend(
            self.config
                .extra_params
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let request = Request::post(self.uri.clone())
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::USER_AGENT, llmux_types::USER_AGENT)
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| RefreshError::Failed)?;
        let started = Instant::now();
        let response = self
            .http
            .request(request)
            .await
            .map_err(|_| RefreshError::Failed)?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(RefreshError::Rejected);
        }
        let success = response.status().is_success();
        let bytes = Limited::new(response.into_body(), 64 * 1024)
            .collect()
            .await
            .map_err(|_| RefreshError::Failed)?
            .to_bytes();
        let response: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| RefreshError::Failed)?;
        if response.error.as_deref() == Some("invalid_grant") {
            return Err(RefreshError::Rejected);
        }
        Ok((response, started, success))
    }

    fn validate_response(
        &self,
        response: TokenResponse,
        started: Instant,
        success: bool,
    ) -> Result<Token, AuthError> {
        if !success
            || response.error.is_some()
            || !response
                .token_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("Bearer"))
        {
            return Err(AuthError::RefreshFailed);
        }
        let access = if self.config.token_field == "access_token" {
            response.access_token
        } else {
            response
                .extra
                .get(&self.config.token_field)
                .and_then(|value| value.as_str().map(str::to_owned))
        }
        .filter(|t| !t.is_empty())
        .ok_or(AuthError::RefreshFailed)?;
        let mut value = HeaderValue::from_str(&format!("Bearer {access}"))
            .map_err(|_| AuthError::RefreshFailed)?;
        value.set_sensitive(true);
        let lifetime = Duration::from_secs(response.expires_in.unwrap_or(3600));
        let expires = started
            .checked_add(lifetime)
            .filter(|t| *t > Instant::now())
            .ok_or(AuthError::RefreshFailed)?;
        // For short-lived tokens, avoid an immediate successful-refresh loop.
        let skew = self.config.refresh_skew.min(lifetime / 2);
        Ok(Token {
            auth: AuthMaterial::Header {
                name: header::AUTHORIZATION,
                value,
            },
            expires,
            refresh_at: expires - skew,
        })
    }
}

fn persist_token(path: &Path, token: &str) -> std::io::Result<()> {
    llmux_types::atomic_write(path, token.as_bytes())
}

/// The sidecar beside the refresh-token file that records which token each
/// rotation replaced. It holds fingerprints only, never a token.
fn provenance_path(path: &Path) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(".lineage");
    PathBuf::from(side)
}

/// What sits at the lineage path: nothing (safe to create), this gateway's own
/// bounded edge list, or a file that must not be touched. A credential may
/// name any file as its secret, so "beside the token" is not proof that the
/// file is ours.
enum Provenance {
    Absent,
    Ours(Vec<(String, String)>),
    Foreign,
}

fn inspect_provenance(path: &Path) -> Provenance {
    let sidecar = provenance_path(path);
    // The sidecar is optional proof, and any file may sit at its path: a
    // credential can point a secret beside the token. Only a regular file is
    // proof. A fifo or a socket has no writer here, and a plain open waits for
    // one with no deadline to rescue the build that reads the lineage on its
    // own thread, so the type is checked before the open and the open itself is
    // non-blocking: a path swapped for a fifo after the check still returns at
    // once, and the handle's own type is checked before a byte is read. The
    // open is read-only because a peer may leave the sidecar readable but not
    // writable, and that proof still has to carry the login's spent window.
    match fs::metadata(&sidecar) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Provenance::Absent,
        Err(_) => return Provenance::Foreign,
        Ok(metadata) if !metadata.is_file() => return Provenance::Foreign,
        Ok(_) => {}
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(&sidecar) else {
        return Provenance::Foreign;
    };
    if !file
        .metadata()
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Provenance::Foreign;
    }
    let mut raw = String::new();
    if file
        .take((MAX_PROVENANCE_EDGES * 160 + 1) as u64)
        .read_to_string(&mut raw)
        .is_err()
        || raw.len() > MAX_PROVENANCE_EDGES * 160
    {
        return Provenance::Foreign;
    }
    let mut edges = Vec::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((previous, next)) = line.split_once(' ') else {
            return Provenance::Foreign;
        };
        if !previous.starts_with("sha256:") || !next.starts_with("sha256:") || next.contains(' ') {
            return Provenance::Foreign;
        }
        edges.push((previous.to_owned(), next.to_owned()));
    }
    if edges.is_empty() {
        // An empty file could be another credential's secret or a half-written
        // sidecar. Either way it is not proof and must not be replaced.
        return Provenance::Foreign;
    }
    Provenance::Ours(edges)
}

/// The recorded rotation edges, or none when the file is absent or is not this
/// gateway's lineage.
fn read_provenance(path: &Path) -> Vec<(String, String)> {
    match inspect_provenance(path) {
        Provenance::Ours(edges) => edges,
        _ => Vec::new(),
    }
}

/// Append one rotation edge and keep the newest bounded window. Callers hold
/// the token file's advisory lock, so peers never interleave a read.
fn append_provenance(path: &Path, previous: &str, next: &str) -> std::io::Result<()> {
    if previous == next {
        // The issuer echoed the token it was given: no rotation happened, and
        // a self-edge would hide the real predecessor from the walk.
        return Ok(());
    }
    let mut edges = match inspect_provenance(path) {
        Provenance::Absent => Vec::new(),
        Provenance::Ours(edges) => edges,
        // Another credential can name this path as its secret. Leave it intact
        // and continue without proof rather than replacing a secret.
        Provenance::Foreign => return Ok(()),
    };
    edges.push((previous.to_owned(), next.to_owned()));
    if edges.len() > MAX_PROVENANCE_EDGES {
        let excess = edges.len() - MAX_PROVENANCE_EDGES;
        edges.drain(..excess);
    }
    let mut body = String::new();
    for (previous, next) in edges {
        body.push_str(&previous);
        body.push(' ');
        body.push_str(&next);
        body.push('\n');
    }
    llmux_types::atomic_write(&provenance_path(path), body.as_bytes())
}

/// Whether the recorded edges walk back from `token` to a token the source
/// owns. The walk is bounded by the edge window, so a chain that lost its
/// root proves nothing.
fn proven_owner(owned: &[String], token: &str, edges: &[(String, String)]) -> bool {
    let mut probe = token;
    for _ in 0..=edges.len() {
        if owned.iter().any(|fingerprint| fingerprint == probe) {
            return true;
        }
        let Some((previous, _)) = edges.iter().rev().find(|(_, next)| next == probe) else {
            return false;
        };
        probe = previous;
    }
    false
}

/// A stable, non-reversible name for a refresh token. An account identity may
/// be compared but never shown, and the token itself is a secret.
fn token_fingerprint(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

async fn lock_token_file(path: PathBuf, permit: OwnedSemaphorePermit) -> Option<fs::File> {
    let lock = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        open_token_lock(&path)
    })
    .await
    .ok()?
    .ok()?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Some(lock),
            Err(fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(fs::TryLockError::Error(_)) => return None,
        }
    }
}

fn open_token_lock(path: &Path) -> io::Result<fs::File> {
    // The token file's inode changes on every atomic replacement.
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(lock_path)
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
            _ = inner.changed.notified() => { continue; },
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
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct Endpoint {
        bodies: Mutex<Vec<String>>,
        fail: AtomicBool,
        lifetime: AtomicU64,
        mode: AtomicU64,
        release: Notify,
    }

    async fn endpoint(
        State(state): State<Arc<Endpoint>>,
        headers: http::HeaderMap,
        body: String,
    ) -> (http::StatusCode, String) {
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
        let presented = body
            .split('&')
            .find_map(|field| field.strip_prefix("refresh_token="))
            .unwrap_or("")
            .to_owned();
        state.bodies.lock().await.push(body);
        let mode = state.mode.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
        if state.fail.load(Ordering::Relaxed) {
            return (
                http::StatusCode::BAD_REQUEST,
                r#"{"error":"invalid_grant","error_description":"secret"}"#.into(),
            );
        }
        let body = match mode {
            1 => "x".repeat(65537),
            2 => "{}".into(),
            3 => r#"{"access_token":"access","token_type":"Bearer"}"#.into(),
            4 => {
                state.release.notified().await;
                r#"{"access_token":"access","token_type":"Bearer","refresh_token":"cancel-rotated"}"#.into()
            }
            5 => r#"{"access_token":"access","token_type":"Bearer","expires_in":0,"refresh_token":"rejected-rotated"}"#.into(),
            6 => r#"{"access_token":"","token_type":"Bearer","refresh_token":"rejected-rotated"}"#.into(),
            7 => r#"{"access_token":"access","token_type":"unsupported","refresh_token":"rejected-rotated"}"#.into(),
            8 => {
                serde_json::json!({
                    "access_token": "access",
                    "token_type": "Bearer",
                    "expires_in": state.lifetime.load(Ordering::Relaxed),
                    "refresh_token": presented
                })
                .to_string()
            }
            _ => serde_json::json!({"access_token":"access", "token_type":"Bearer", "expires_in":state.lifetime.load(Ordering::Relaxed), "refresh_token":"rotated"}).to_string(),
        };
        (http::StatusCode::OK, body)
    }

    async fn fixture(lifetime: u64) -> (TestServer, Arc<Endpoint>, OAuthConfig) {
        let state = Arc::new(Endpoint::default());
        state.lifetime.store(lifetime, Ordering::Relaxed);
        let server = TestServer::start(
            Router::new()
                .route("/token", post(endpoint))
                .with_state(state.clone()),
        )
        .await
        .unwrap();
        let mut config = OAuthConfig::new(
            format!("{}/token", server.url()),
            "id +&".into(),
            "refresh/secret".into(),
        );
        config.client_secret = Some("secret=&".into());
        config.scopes = Some(vec!["one".into(), "two".into()]);
        (server, state, config)
    }

    #[tokio::test]
    async fn accepts_case_insensitive_localhost_endpoint() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        config.token_url = config.token_url.replace("127.0.0.1", "LOCALHOST");
        let source = OAuthCredentialSource::start(config).await.unwrap();
        assert!(source.current().is_ok());
        assert_eq!(endpoint.bodies.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn extra_form_parameters_and_collisions() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        config.scopes = None;
        config.extra_params = vec![("resource".into(), "https://api.openai.com/v1".into())];
        let source = OAuthCredentialSource::start(config).await.unwrap();
        source.refresh().await.unwrap();
        for body in endpoint.bodies.lock().await.iter() {
            assert!(body.ends_with("&resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
            assert!(!body.contains("scope="));
        }
        for key in [
            "grant_type",
            "client_id",
            "client_secret",
            "refresh_token",
            "scope",
        ] {
            let mut config = OAuthConfig::new(
                format!("{}/token", _server.url()),
                "id".into(),
                "refresh".into(),
            );
            config.extra_params = vec![(key.into(), "override".into())];
            assert!(matches!(
                OAuthCredentialSource::start(config).await,
                Err(AuthError::Unavailable)
            ));
        }
        assert_eq!(endpoint.bodies.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn rotation_is_persisted_atomically_with_private_permissions() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, "old").unwrap();
        config.refresh_token_path = Some(path.clone());
        let source = OAuthCredentialSource::start(config).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rotated");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        endpoint.mode.store(5, Ordering::Relaxed);
        assert!(matches!(
            source.refresh().await,
            Err(AuthError::RefreshFailed)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rejected-rotated");
        endpoint.mode.store(3, Ordering::Relaxed);
        source.refresh().await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rejected-rotated");
        assert!(dir.path().join("refresh.lock").is_file());
        // Rotations also record which token they replaced, so the shared file
        // can prove a peer's rotation descends from this login.
        let sidecar = dir.path().join("refresh.lineage");
        assert!(sidecar.is_file());
        let body = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            body.lines()
                .all(|line| line.split(' ').all(|field| field.starts_with("sha256:"))),
            "the provenance sidecar must hold fingerprints only: {body:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// A reload names the account from the config, before it signs in, so a
    /// source that loads degraded still stands for it. The hint must describe
    /// the login the endpoint answers for, and must not describe another
    /// login dropped into the same file.
    #[tokio::test]
    async fn the_config_hint_names_the_login_a_live_source_signs_in_as() {
        let (_server, _endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, config.refresh_token.as_str()).unwrap();
        config.refresh_token_path = Some(path.clone());
        let hint = config.account_identity();
        let mut another = config.clone();
        another.refresh_token = "another-login".into();
        let source = OAuthCredentialSource::start(config).await.unwrap();
        let live = source
            .account_identity()
            .expect("a live source names its account");
        assert!(
            live.same_account(&hint),
            "the config hint must name the account the source signed in as"
        );
        assert!(
            !live.same_account(&another.account_identity()),
            "another login in the same file must not claim this account"
        );
    }

    /// An exchange that rotated the file and was then refused the bearer leaves
    /// no live source behind: only the config the next build reads. That config
    /// must still name the login it rotated, or the refused reload hands the
    /// same account a new daily window once the endpoint recovers.
    #[tokio::test]
    async fn a_refused_start_still_names_the_login_it_rotated() {
        let (_server, endpoint, config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, config.refresh_token.as_str()).unwrap();
        let before = {
            let mut config = config.clone();
            config.refresh_token_path = Some(path.clone());
            config.account_identity()
        };
        // The endpoint rotates the login, then refuses the bearer it issued.
        endpoint.mode.store(6, Ordering::Relaxed);
        let mut refused = config.clone();
        refused.refresh_token_path = Some(path.clone());
        assert!(matches!(
            OAuthCredentialSource::start(refused).await,
            Err(AuthError::RefreshFailed)
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "rejected-rotated",
            "the rotation must have landed in the file before the bearer was read"
        );
        // The next build reads the rotated file, as the config loader does.
        let mut after = config.clone();
        after.refresh_token = "rejected-rotated".into();
        after.refresh_token_path = Some(path.clone());
        assert!(
            before.same_account(&after.account_identity()),
            "a refused exchange still names the login it rotated"
        );
        // Only recorded rotations carry. A login dropped into the same file
        // proves no chain back to this one and must start fresh.
        std::fs::write(&path, "another-login").unwrap();
        let mut replacement = config.clone();
        replacement.refresh_token = "another-login".into();
        replacement.refresh_token_path = Some(path.clone());
        assert!(
            !before.same_account(&replacement.account_identity()),
            "a replacement login at the same file must not claim this account"
        );
    }

    /// The build that recovers reads the file the refused exchange wrote. A
    /// reload compares against the *live* source when the sign-in lands, so this
    /// one must name the login behind the rotated token too, or the previous
    /// build's degraded identity and the recovered one share nothing and the
    /// account is handed a fresh daily window.
    #[tokio::test]
    async fn a_source_started_from_a_rotated_file_still_names_the_login_behind_it() {
        let (_server, endpoint, config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, config.refresh_token.as_str()).unwrap();
        let before = {
            let mut config = config.clone();
            config.refresh_token_path = Some(path.clone());
            config.account_identity()
        };
        endpoint.mode.store(6, Ordering::Relaxed);
        let mut refused = config.clone();
        refused.refresh_token_path = Some(path.clone());
        assert!(matches!(
            OAuthCredentialSource::start(refused).await,
            Err(AuthError::RefreshFailed)
        ));
        // The endpoint recovers and the next build signs in with the token the
        // refused exchange was handed.
        endpoint.mode.store(0, Ordering::Relaxed);
        let mut recovered = config.clone();
        recovered.refresh_token = std::fs::read_to_string(&path).unwrap();
        recovered.refresh_token_path = Some(path.clone());
        let source = OAuthCredentialSource::start(recovered).await.unwrap();
        assert!(
            before.same_account(&source.account_identity().unwrap()),
            "a recovered build must name the login the refused one named"
        );
    }

    #[tokio::test]
    async fn oauth_shared_file_rotation_during_rejected_grant_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, "initial").unwrap();
        let server = TestServer::start(Router::new().route(
            "/token",
            post({
                let path = path.clone();
                move |body: String| {
                    let path = path.clone();
                    async move {
                        let token = body
                            .split('&')
                            .find_map(|field| field.strip_prefix("refresh_token="));
                        let access = match token {
                            Some("initial") => "initial-access",
                            Some("unlocked-rotation") => "new-access",
                            _ => {
                                return (
                                    http::StatusCode::BAD_REQUEST,
                                    serde_json::json!({"error":"invalid_grant"}).to_string(),
                                )
                            }
                        };
                        if token == Some("initial") && path.with_extension("reject").exists() {
                            persist_token(&path, "unlocked-rotation").unwrap();
                            return (http::StatusCode::UNAUTHORIZED, String::new());
                        }
                        (
                            http::StatusCode::OK,
                            serde_json::json!({"access_token":access,"token_type":"Bearer"})
                                .to_string(),
                        )
                    }
                }
            }),
        ))
        .await
        .unwrap();
        let mut config = OAuthConfig::new(
            format!("{}/token", server.url()),
            "client".into(),
            "initial".into(),
        );
        config.refresh_token_path = Some(path.clone());
        let source = OAuthCredentialSource::start(config).await.unwrap();
        std::fs::write(path.with_extension("reject"), "").unwrap();
        source.refresh().await.unwrap();
        let AuthMaterial::Header { value, .. } = source.current().unwrap() else {
            panic!("expected bearer header");
        };
        assert_eq!(value, "Bearer new-access");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_sidecar_open_does_not_start_another_open() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        let sidecar = path.with_extension("lock");
        let blocked_sidecar = dir.path().join("blocked.lock");
        config.refresh_token_path = Some(path);
        config.request_timeout = Duration::from_secs(1);
        let source = OAuthCredentialSource::start(config).await.unwrap();

        fs::remove_file(&sidecar).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&sidecar)
            .status()
            .unwrap()
            .success());
        let first = source.refresh().await;

        // A second open could succeed at the replacement path while the first
        // worker is still blocked on the FIFO's inode.
        fs::rename(&sidecar, &blocked_sidecar).unwrap();
        let second = source.refresh().await;
        let third = source.refresh().await;
        let grants_while_blocked = endpoint.bodies.lock().await.len();
        let _reader = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&blocked_sidecar)
            .unwrap();

        assert!(matches!(first, Err(AuthError::RefreshTimedOut)));
        assert!(
            matches!(second, Err(AuthError::RefreshTimedOut))
                && matches!(third, Err(AuthError::RefreshTimedOut)),
            "another sidecar open ran while the first was blocked: {second:?}, {third:?}"
        );
        assert_eq!(grants_while_blocked, 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match source.refresh().await {
                    Err(AuthError::RefreshTimedOut) => tokio::task::yield_now().await,
                    result => break result,
                }
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(endpoint.bodies.lock().await.len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_token_file_read_releases_refresh_locks() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        config.refresh_token_path = Some(path.clone());
        config.request_timeout = Duration::from_secs(1);
        let source = OAuthCredentialSource::start(config).await.unwrap();

        fs::remove_file(&path).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let pipe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), source.refresh()).await;
        let sidecar = open_token_lock(&path).unwrap();
        let file_unlocked = sidecar.try_lock().is_ok();
        let mutex_unlocked = source.inner.state.try_lock().is_ok();
        drop(sidecar);

        fs::remove_file(&path).unwrap();
        fs::write(&path, "peer-refresh").unwrap();
        let second = source.refresh().await;
        drop(pipe);

        assert!(
            matches!(result, Ok(Err(AuthError::RefreshTimedOut))),
            "stalled token read must return RefreshTimedOut before the pipe closes: {result:?}"
        );
        assert!(file_unlocked && mutex_unlocked);
        assert!(
            matches!(second, Err(AuthError::RefreshTimedOut)),
            "a read is still in flight, so another read must not start: {second:?}"
        );
        assert_eq!(endpoint.bodies.lock().await.len(), 1);
    }

    /// A build reads the lineage sidecar on the caller's thread, where no
    /// deadline can reach it, so a fifo there must read as "no proof" instead of
    /// blocking startup. The credential may also be one the config disables.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stalled_lineage_sidecar_does_not_block_a_build() {
        let (_server, _endpoint, config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, config.refresh_token.as_str()).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(path.with_extension("lineage"))
            .status()
            .unwrap()
            .success());
        let mut config = config;
        config.refresh_token_path = Some(path);
        let probe = config.clone();
        // The read runs on a blocking worker only so a hang shows up as a
        // timeout here instead of wedging the whole test process.
        let blocked = tokio::task::spawn_blocking(move || probe.account_identity());
        let hint = tokio::time::timeout(Duration::from_secs(2), blocked)
            .await
            .expect("reading a stalled lineage must not block")
            .unwrap();
        let source = OAuthCredentialSource::start(config).await.unwrap();
        assert!(
            hint.same_account(&source.account_identity().unwrap()),
            "an unreadable sidecar leaves the login the token names"
        );
    }

    /// A peer that rotates a shared login can leave the lineage sidecar
    /// readable without write access. That proof must still name the login, or
    /// a reload drops the connection to the previous token and the same
    /// account is handed a fresh daily window.
    #[cfg(unix)]
    #[test]
    fn a_read_only_lineage_sidecar_keeps_the_chain_and_still_appends() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        fs::write(&path, "current").unwrap();
        let old = token_fingerprint("old");
        let current = token_fingerprint("current");
        append_provenance(&path, &old, &current).unwrap();
        let sidecar = provenance_path(&path);
        let mut permissions = fs::metadata(&sidecar).unwrap().permissions();
        permissions.set_mode(0o400);
        fs::set_permissions(&sidecar, permissions).unwrap();

        let mut config = OAuthConfig::new(
            "https://example.test/token".into(),
            "client".into(),
            "current".into(),
        );
        config.refresh_token_path = Some(path.clone());
        assert_eq!(
            recorded_lineage(&config),
            vec![old, current.clone()],
            "a sidecar the gateway can read but not write must still prove the chain"
        );

        // The directory is still ours, so the next rotation atomically replaces
        // the read-only sidecar instead of losing its proof.
        append_provenance(&path, &current, &token_fingerprint("next")).unwrap();
        let edges = read_provenance(&path);
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[1].0, current);
    }

    #[tokio::test]
    async fn oversized_token_file_does_not_replace_in_memory_token() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        fs::write(&path, "x".repeat(64 * 1024 + 1)).unwrap();
        config.refresh_token_path = Some(path);
        let _source = OAuthCredentialSource::start(config).await.unwrap();
        assert!(endpoint.bodies.lock().await[0].contains("refresh_token=refresh%2Fsecret"));
    }

    #[tokio::test]
    async fn persistence_failure_retains_in_memory_rotation() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        config.refresh_token_path = Some(dir.path().join("missing").join("refresh"));
        let source = OAuthCredentialSource::start(config).await.unwrap();
        source.refresh().await.unwrap();
        assert!(endpoint.bodies.lock().await[1].contains("refresh_token=rotated"));
        assert!(source.current().is_ok());
    }

    #[tokio::test]
    async fn unchanged_file_does_not_replace_an_unpersisted_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        let backup = dir.path().join("old");
        fs::write(&path, "initial").unwrap();
        let server = TestServer::start(Router::new().route(
            "/token",
            post({
                let path = path.clone();
                let backup = backup.clone();
                move |body: String| {
                    let path = path.clone();
                    let backup = backup.clone();
                    async move {
                        if body.split('&').any(|field| field == "refresh_token=initial") {
                            if backup.exists() {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    r#"{"error":"invalid_grant"}"#,
                                );
                            }
                            fs::rename(&path, backup).unwrap();
                            fs::create_dir(path).unwrap();
                            return (StatusCode::OK, r#"{"access_token":"first","token_type":"Bearer","refresh_token":"rotated"}"#);
                        }
                        assert!(body.split('&').any(|field| field == "refresh_token=rotated"));
                        (StatusCode::OK, r#"{"access_token":"next","token_type":"Bearer"}"#)
                    }
                }
            }),
        ))
        .await
        .unwrap();
        let mut config = OAuthConfig::new(
            format!("{}/token", server.url()),
            "client".into(),
            "initial".into(),
        );
        config.refresh_token_path = Some(path.clone());
        let source = OAuthCredentialSource::start(config).await.unwrap();
        fs::remove_dir(&path).unwrap();
        fs::hard_link(backup, &path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "initial");
        source.refresh().await.unwrap();
    }

    #[tokio::test]
    async fn initial_form_rotation_and_single_flight() {
        let (_server, endpoint, config) = fixture(3600).await;
        let source = Arc::new(OAuthCredentialSource::start(config).await.unwrap());
        let AuthMaterial::Header { value, .. } = source.current().unwrap() else {
            panic!("expected header")
        };
        assert_eq!(value, "Bearer access");
        assert!(value.is_sensitive());
        assert_eq!(endpoint.bodies.lock().await[0], "grant_type=refresh_token&client_id=id+%2B%26&refresh_token=refresh%2Fsecret&client_secret=secret%3D%26&scope=one+two");
        let mut tasks = Vec::new();
        let barrier = Arc::new(tokio::sync::Barrier::new(20));
        for _ in 0..20 {
            let source = source.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                source.refresh().await
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let bodies = endpoint.bodies.lock().await;
        assert_eq!(bodies.len(), 2);
        assert!(bodies[1].contains("refresh_token=rotated"));
    }

    #[tokio::test]
    async fn cancelled_caller_preserves_rotated_refresh_token() {
        let (_server, endpoint, config) = fixture(3600).await;
        let source = Arc::new(OAuthCredentialSource::start(config).await.unwrap());
        endpoint.mode.store(4, Ordering::Relaxed);
        let caller_source = source.clone();
        let caller = tokio::spawn(async move { caller_source.refresh().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while endpoint.bodies.lock().await.len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        endpoint.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while source.inner.generation.load(Ordering::Acquire) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        endpoint.mode.store(0, Ordering::Relaxed);
        source.refresh().await.unwrap();
        let bodies = endpoint.bodies.lock().await;
        assert_eq!(bodies.len(), 3);
        assert!(bodies[2].contains("refresh_token=cancel-rotated"));
    }

    #[tokio::test]
    async fn rejected_access_tokens_preserve_rotated_refresh_token() {
        for mode in [5, 6, 7] {
            let (_server, endpoint, config) = fixture(3600).await;
            let source = OAuthCredentialSource::start(config).await.unwrap();
            endpoint.mode.store(mode, Ordering::Relaxed);
            assert!(matches!(
                source.refresh().await,
                Err(AuthError::RefreshFailed)
            ));
            endpoint.mode.store(0, Ordering::Relaxed);
            source.refresh().await.unwrap();
            let bodies = endpoint.bodies.lock().await;
            assert_eq!(bodies.len(), 3);
            assert!(bodies[2].contains("refresh_token=rejected-rotated"));
        }
    }

    #[tokio::test]
    async fn background_refreshes_and_stops_on_drop() {
        let (_server, endpoint, mut config) = fixture(2).await;
        config.refresh_skew = Duration::from_secs(1);
        let source = OAuthCredentialSource::start(config).await.unwrap();
        tokio::time::timeout(Duration::from_millis(1800), async {
            while endpoint.bodies.lock().await.len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(source.current().is_ok());
        drop(source);
        let hits = endpoint.bodies.lock().await.len();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(endpoint.bodies.lock().await.len(), hits);
    }

    #[tokio::test]
    async fn failed_refresh_expires_and_retries() {
        let (_server, endpoint, config) = fixture(1).await;
        let source = OAuthCredentialSource::start(config).await.unwrap();
        endpoint.fail.store(true, Ordering::Relaxed);
        assert!(matches!(
            source.refresh().await,
            Err(AuthError::RefreshFailed)
        ));
        assert!(source.current().is_ok());
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(matches!(source.current(), Err(AuthError::Unavailable)));
        endpoint.fail.store(false, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(3), async {
            while source.current().is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejects_errors_empty_oversized_and_insecure_endpoints() {
        let (_server, endpoint, config) = fixture(3600).await;
        endpoint.fail.store(true, Ordering::Relaxed);
        assert!(matches!(
            OAuthCredentialSource::start(config).await,
            Err(AuthError::RefreshFailed)
        ));
        endpoint.fail.store(false, Ordering::Relaxed);
        for mode in [1, 2] {
            endpoint.mode.store(mode, Ordering::Relaxed);
            let config = OAuthConfig::new(
                format!("{}/token", _server.url()),
                "id".into(),
                "refresh".into(),
            );
            assert!(matches!(
                OAuthCredentialSource::start(config).await,
                Err(AuthError::RefreshFailed)
            ));
        }
        // A URL the config cannot use is local, not a remote refusal: it
        // reports `Unavailable`, so a load stays fail-closed instead of
        // retrying an answer no attempt can change.
        let config = OAuthConfig::new(
            "http://example.com/token".into(),
            "id".into(),
            "refresh".into(),
        );
        assert!(matches!(
            OAuthCredentialSource::start(config).await,
            Err(AuthError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn default_expiry_and_timeout() {
        let (_server, endpoint, config) = fixture(3600).await;
        endpoint.mode.store(3, Ordering::Relaxed);
        let source = OAuthCredentialSource::start(config).await.unwrap();
        assert!(
            source.inner.token.load().as_ref().unwrap().expires
                > Instant::now() + Duration::from_secs(3500)
        );
        source.inner.token.store(None);
        assert!(matches!(source.current(), Err(AuthError::Unavailable)));
        let mut config = OAuthConfig::new(
            format!("{}/token", _server.url()),
            "id".into(),
            "refresh".into(),
        );
        config.request_timeout = Duration::from_millis(1);
        assert!(matches!(
            OAuthCredentialSource::start(config).await,
            Err(AuthError::RefreshFailed)
        ));
    }

    /// A token endpoint that issues a new access token, and a new refresh
    /// token, on every exchange, as a provider does each time the refresh
    /// token is presented again.
    async fn rotating_endpoint() -> TestServer {
        let issued = Arc::new(AtomicU64::new(0));
        let endpoint_issued = Arc::clone(&issued);
        TestServer::start(Router::new().route(
            "/token",
            post(move || {
                let issued = Arc::clone(&endpoint_issued);
                async move {
                    let index = issued.fetch_add(1, Ordering::Relaxed);
                    Json(serde_json::json!({
                        "access_token": format!("access-{index}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": format!("rotated-{index}"),
                    }))
                }
            }),
        ))
        .await
        .unwrap()
    }

    /// The account is not the access token: every exchange issues a new one,
    /// and a rebuild must still carry the spent window of the same account.
    #[tokio::test]
    async fn an_account_identity_survives_a_rotated_access_token() {
        let server = rotating_endpoint().await;
        let url = format!("{}/token", server.url());
        let source = |client: &str, refresh: &str| {
            OAuthCredentialSource::start(OAuthConfig::new(
                url.clone(),
                client.into(),
                refresh.into(),
            ))
        };
        let first = source("fix4-client", "refresh-secret").await.unwrap();
        let second = source("fix4-client", "refresh-secret").await.unwrap();
        // The bearer really rotated, so the material would read as a new
        // account.
        assert!(first.current().unwrap() != second.current().unwrap());
        // Each build records the rotations the endpoint issued to it, so the
        // snapshots differ; the runtime question is whether they name one
        // account.
        assert!(first
            .account_identity()
            .unwrap()
            .same_account(&second.account_identity().unwrap()));

        // A different refresh token, or a different client, is another
        // account even at the same endpoint.
        let other_token = source("fix4-client", "another-refresh").await.unwrap();
        assert!(!first
            .account_identity()
            .unwrap()
            .same_account(&other_token.account_identity().unwrap()));
        let other_client = source("another-client", "refresh-secret").await.unwrap();
        assert!(!first
            .account_identity()
            .unwrap()
            .same_account(&other_client.account_identity().unwrap()));
    }

    /// A sidecar file is the account: the refresh token it carries rotates
    /// inside it, while a different file names a different account.
    #[tokio::test]
    async fn an_account_identity_names_the_sidecar_file_not_its_token() {
        let server = rotating_endpoint().await;
        let url = format!("{}/token", server.url());
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        std::fs::write(&one, "file-secret").unwrap();
        std::fs::write(&two, "file-secret").unwrap();
        // A `refresh_token = "file:<path>"` credential arrives with the file's
        // content as its inline token, because the config loader reads it. The
        // fixture does the same so a replacement really is another login.
        let source = |path: &std::path::Path| {
            let token = std::fs::read_to_string(path)
                .unwrap()
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            let mut config = OAuthConfig::new(url.clone(), "fix4-client".into(), token);
            config.refresh_token_path = Some(path.to_path_buf());
            OAuthCredentialSource::start(config)
        };
        let same = |left: &OAuthCredentialSource, right: &OAuthCredentialSource| {
            left.account_identity()
                .unwrap()
                .same_account(&right.account_identity().unwrap())
        };
        let first = source(&one).await.unwrap();
        let second = source(&one).await.unwrap();
        // The exchange wrote a rotated token back into the shared file.
        assert_eq!(
            std::fs::read_to_string(&one).unwrap(),
            "rotated-1",
            "the second source must have rotated the shared sidecar"
        );
        assert!(first.current().unwrap() != second.current().unwrap());
        assert!(
            same(&first, &second),
            "two builds of one rotating login name one account"
        );
        let elsewhere = source(&two).await.unwrap();
        assert!(
            !same(&first, &elsewhere),
            "a different file names a different account"
        );
        // A token this login never owned, dropped into the same file by another
        // sign-in, is a different account even though the path is unchanged.
        std::fs::write(&one, "another-login").unwrap();
        let replacement = source(&one).await.unwrap();
        assert!(
            !same(&first, &replacement),
            "a replacement login at the same file starts fresh"
        );
    }

    /// An issuer may return the same refresh token it was given. That is no
    /// rotation, so the sidecar must not record a token as its own predecessor
    /// (the walk would then follow the self-edge instead of the real one).
    #[tokio::test]
    async fn an_echoed_refresh_token_records_no_rotation() {
        let (_server, endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, "account-a").unwrap();
        config.refresh_token_path = Some(path.clone());
        endpoint.mode.store(8, Ordering::Relaxed);
        let _source = OAuthCredentialSource::start(config).await.unwrap();
        // No edge at all is the same statement as an empty sidecar.
        let body = std::fs::read_to_string(path.with_extension("lineage")).unwrap_or_default();
        assert!(
            body.trim().is_empty(),
            "an echoed token is not a rotation: {body:?}"
        );
    }

    /// Another credential can point a secret at `<token>.lineage`. The
    /// gateway may only write lineage it recognizes, and must leave any other
    /// file untouched while still saving the rotated token.
    #[tokio::test]
    async fn an_existing_secret_at_the_lineage_path_is_left_intact() {
        let (_server, _endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, "account-a").unwrap();
        let sidecar = dir.path().join("refresh.lineage");
        std::fs::write(&sidecar, "operator-secret\n").unwrap();
        config.refresh_token_path = Some(path.clone());
        let _source = OAuthCredentialSource::start(config).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&sidecar).unwrap(),
            "operator-secret\n",
            "a file that is not this gateway's lineage must never be rewritten"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rotated");
    }

    /// The issuer can invalidate the presented refresh token as soon as it
    /// answers. A lineage destination that cannot be replaced therefore must
    /// not cost the rotated token: the next build has to start from the file.
    #[tokio::test]
    async fn a_failed_lineage_write_still_persists_the_rotated_token() {
        let (_server, _endpoint, mut config) = fixture(3600).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        std::fs::write(&path, "account-a").unwrap();
        std::fs::create_dir(dir.path().join("refresh.lineage")).unwrap();
        let token_url = config.token_url.clone();
        let client_id = config.client_id.clone();
        config.refresh_token_path = Some(path.clone());
        let _source = OAuthCredentialSource::start(config).await.unwrap();
        let rotated = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            rotated, "rotated",
            "a lineage destination that cannot be replaced must not cost the rotated token"
        );
        let mut next = OAuthConfig::new(token_url, client_id, rotated);
        next.refresh_token_path = Some(path);
        OAuthCredentialSource::start(next).await.unwrap();
    }

    /// The sidecar keeps only the newest rotation window, so a shared login
    /// that went untouched for a long time starts fresh instead of accepting a
    /// chain that lost its root. Oldest edges fall off; the window itself still
    /// proves a chain from its oldest retained token.
    #[test]
    fn the_lineage_sidecar_keeps_only_the_newest_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh");
        let generation = |number: usize| token_fingerprint(&format!("generation-{number}"));
        // The contract is 40 rotations leaving the newest 32 edges. The
        // expectations are literals, not `MAX_PROVENANCE_EDGES`, so changing
        // the implementation cap fails this test instead of following it.
        let total = 40;
        let mut previous = generation(0);
        for number in 1..=total {
            let next = generation(number);
            append_provenance(&path, &previous, &next).unwrap();
            previous = next;
        }
        let sidecar = provenance_path(&path);
        let body = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(
            body.lines().count(),
            32,
            "the sidecar must keep a bounded window of 32 edges: {body:?}"
        );
        assert!(
            body.lines()
                .all(|line| line.split(' ').all(|field| field.starts_with("sha256:"))),
            "the bounded window must hold fingerprints only: {body:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let edges = read_provenance(&path);
        assert_eq!(edges.len(), 32);
        let dropped = 8;
        assert_eq!(
            edges[0].0,
            generation(dropped),
            "only the oldest 8 edges may fall off"
        );
        assert_eq!(edges.last().unwrap().1, generation(total));
        let newest = generation(total);
        assert!(
            !proven_owner(&[generation(0)], &newest, &edges),
            "a chain that lost its root through the cap must start fresh"
        );
        assert!(
            proven_owner(&[generation(dropped)], &newest, &edges),
            "the oldest retained token still proves the window"
        );
    }

    /// The provenance sidecar proves continuity only when the walk back
    /// reaches a token this source owns. A login dropped into the file has no
    /// edge, and a chain that ends at a foreign token proves nothing, however
    /// many rotations it records.
    #[test]
    fn provenance_proves_only_a_chain_back_to_an_owned_token() {
        let owned = vec![token_fingerprint("owned")];
        let edges = vec![
            (token_fingerprint("foreign"), token_fingerprint("next")),
            (token_fingerprint("next"), token_fingerprint("later")),
        ];
        assert!(!proven_owner(&owned, &token_fingerprint("later"), &edges));
        assert!(!proven_owner(&owned, &token_fingerprint("foreign"), &edges));
        assert!(proven_owner(&owned, &token_fingerprint("owned"), &edges));
        let rotation = vec![
            (token_fingerprint("owned"), token_fingerprint("rotation")),
            (token_fingerprint("rotation"), token_fingerprint("after")),
        ];
        assert!(proven_owner(&owned, &token_fingerprint("after"), &rotation));
        let cycle = vec![
            (token_fingerprint("a"), token_fingerprint("b")),
            (token_fingerprint("b"), token_fingerprint("a")),
        ];
        assert!(!proven_owner(&owned, &token_fingerprint("b"), &cycle));
    }
}
