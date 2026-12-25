//! A client-version tracker that keeps the last observed value in a state
//! file. The value is read from a public source that needs no credential and
//! makes no model call: for DeepAI Code the release feed (electron-updater's
//! `latest-mac.yml`) names the release and, only when the release changed,
//! the release bundle is read, in which the lane header constant lives.
//!
//! One file per tracked header. Writes are atomic (temp file + rename) so a
//! crash mid-write never leaves a half value on disk. The state file is read
//! again on every request, so a value another process recorded is sent on the
//! next request without a reload.

use async_trait::async_trait;
use http_body_util::{BodyExt, Full};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use llmux_types::{ClientVersionTracker, TrackerError};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    future::Future,
    net::{SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, RwLock},
    task::{Context, Poll},
};
use tower_service::Service;

/// The public sources a tracked value can be read from. Never a model
/// endpoint, never an authenticated call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum VersionSource {
    /// No source: the tracker is unconfigured, skips every refresh, and the
    /// adapter keeps sending the deployment's own header.
    #[default]
    Unconfigured,
    /// A public JSON document and the dot-separated path of the version
    /// field in it (for example `releases.0.version`). The interface other
    /// providers plug into; none is wired yet.
    Feed {
        /// Public update feed or download metadata document.
        url: Option<String>,
        /// Dot-separated path into the feed's JSON.
        field_path: Option<String>,
    },
    /// DeepAI Code: the public release feed (electron-updater's
    /// `latest-mac.yml`) names the app version and the bundle. The lane
    /// header constant is read from the bundle, and only when the app
    /// version changed since the last observation, so the large download
    /// happens at most once per release.
    Lane {
        /// The public release feed URL, for example
        /// `https://downloads.deepai.org/deepai-code/releases/latest-mac.yml`.
        feed: String,
    },
}

impl From<FeedSpec> for VersionSource {
    fn from(feed: FeedSpec) -> Self {
        Self::Feed {
            url: feed.url,
            field_path: feed.field_path,
        }
    }
}

/// Where a JSON feed's version is read from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedSpec {
    /// Public update feed or download metadata document. Never a model
    /// endpoint.
    pub url: Option<String>,
    /// Dot-separated path into the feed's JSON, for example
    /// `releases.0.version` or `lane`.
    pub field_path: Option<String>,
}

impl FeedSpec {
    pub fn is_configured(&self) -> bool {
        self.url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
            && self
                .field_path
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty())
    }
}

/// What the state file holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedVersion {
    /// The value adapters send: for DeepAI Code the lane number.
    pub value: String,
    /// Where the value came from the last time it was read: for a lane, the
    /// app version the bundle carried, for a feed, the feed URL.
    pub source: String,
    /// Unix epoch milliseconds of the last successful read.
    pub observed_at_ms: u64,
    /// SHA-256 of the release bundle's proof helper (`t3-resource-monitor`),
    /// lowercase hex. Read from the same bundle bytes as the lane, so a
    /// change to the helper is seen before a 426 names it. `None` when the
    /// bundle carries no helper (nothing is invented).
    #[serde(default)]
    pub helper_sha256: Option<String>,
    /// The helper hash the previous release carried, set only on the read
    /// that saw it change. `None` on a read that keeps the helper.
    #[serde(default)]
    pub helper_changed_from: Option<String>,
    /// Whether the release bundle's asar was actually read on this
    /// observation, so an empty `helper_sha256` means "this release carries
    /// no helper" rather than "not looked at yet". A state file written
    /// before this reader ran has no field and reads as `false`, so the
    /// first poll after an upgrade inspects the same release once to record
    /// the baseline.
    #[serde(default)]
    pub helper_inspected: bool,
}

/// The bundle client uses a resolver whose answers are the addresses the
/// connector then dials. A name that resolves to any non-public address is
/// refused there, so the check cannot be bypassed by a second DNS answer.
type BundleHttpClient =
    Client<HttpsConnector<HttpConnector<PublicInternetResolver>>, Full<bytes::Bytes>>;

pub struct FileClientVersionTracker {
    header: &'static str,
    pub(crate) state_path: PathBuf,
    source: VersionSource,
    client: llmux_types::HttpClient,
    bundle_client: BundleHttpClient,
    /// The value to send now; mirrors the state file after every load.
    pub(crate) current: RwLock<Option<Arc<str>>>,
    /// The helper change seen by the last successful read, `(previous,
    /// current)`. It is taken once by the caller that reports it, so a
    /// transition is alerted once rather than on every later poll.
    pub(crate) pending_helper_change: std::sync::Mutex<Option<(String, String)>>,
    /// Serialises refreshes so two 426s never read the source at once.
    refreshing: tokio::sync::Mutex<()>,
}

/// DNS resolution for a release bundle. Every answer must be public: one
/// private answer is enough for the connect picker to choose it, so mixed
/// answers are refused as well.
#[derive(Clone, Copy)]
struct PublicInternetResolver;

impl Service<hyper_util::client::legacy::connect::dns::Name> for PublicInternetResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = Box<dyn Error + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: hyper_util::client::legacy::connect::dns::Name) -> Self::Future {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let resolved =
                tokio::task::spawn_blocking(move || (host.as_str(), 0).to_socket_addrs())
                    .await
                    .map_err(|err| Box::new(err) as Box<dyn Error + Send + Sync>)?
                    .map_err(|err| Box::new(err) as Box<dyn Error + Send + Sync>)?;
            let addrs: Vec<SocketAddr> = resolved.collect();
            if addrs.is_empty()
                || addrs
                    .iter()
                    .any(|addr| llmux_types::ip_addr_is_non_public(addr.ip()))
            {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "release bundle host resolves to a non-public address",
                )) as Box<dyn Error + Send + Sync>);
            }
            Ok(addrs.into_iter())
        })
    }
}

/// The connector under the TLS layer. It must accept a non-HTTP scheme:
/// the TLS layer picks HTTPS first and hands the same URI down, and
/// `HttpConnector` refuses it by default, so an HTTPS bundle URL would
/// never be dialed.
fn bundle_http_connector() -> HttpConnector<PublicInternetResolver> {
    let mut http = HttpConnector::new_with_resolver(PublicInternetResolver);
    http.enforce_http(false);
    http
}

/// The bundle client over the given TLS configuration. Test-only: the
/// production path uses the webpki roots, while the HTTPS regression test
/// trusts its own local listener.
#[cfg(test)]
fn bundle_client_with_tls_config(tls: rustls::ClientConfig) -> BundleHttpClient {
    let https = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(bundle_http_connector());
    Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https)
}

fn bundle_http_client() -> BundleHttpClient {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(bundle_http_connector());
    Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https)
}

/// The name an earlier release wrote the tracker's state under:
/// `deepai_code_version.json` beside the current `deepai_code.json`.
fn legacy_state_path(state_path: &Path) -> PathBuf {
    let stem = state_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("deepai_code");
    state_path.with_file_name(format!("{stem}_version.json"))
}

impl FileClientVersionTracker {
    /// Loads the state file if it exists; a missing or unreadable file leaves
    /// `current()` unset, which is not an error (a fresh host has no value yet).
    pub fn new(header: &'static str, state_path: PathBuf, source: VersionSource) -> Self {
        // A file under the name an earlier release wrote (`<stem>_version.json`)
        // still holds the last observed value: read it when the current name
        // has none, so a rename does not forget the value and re-download.
        let legacy_path = legacy_state_path(&state_path);
        let current = Self::read_state(&state_path)
            .or_else(|| Self::read_state(&legacy_path))
            .map(|tracked| Arc::from(tracked.value.as_str()));
        Self {
            header,
            state_path,
            source,
            client: llmux_types::http_client(),
            bundle_client: bundle_http_client(),
            current: RwLock::new(current),
            pending_helper_change: std::sync::Mutex::new(None),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    /// The state file as written, or `None` when it is missing or malformed.
    pub(crate) fn read_state(path: &Path) -> Option<TrackedVersion> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub fn source(&self) -> &VersionSource {
        &self.source
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// Replaces the bundle client so an HTTPS test can trust its own
    /// listener. The production client keeps the webpki roots.
    #[cfg(test)]
    fn with_bundle_client_for_test(mut self, bundle_client: BundleHttpClient) -> Self {
        self.bundle_client = bundle_client;
        self
    }

    /// Reads `field_path` out of a JSON document. Each segment indexes an
    /// object key or, when the key is all digits, an array position.
    fn extract<'a>(document: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
        let mut node = document;
        for segment in path.split('.').map(str::trim).filter(|s| !s.is_empty()) {
            node = match node {
                serde_json::Value::Object(map) => map.get(segment)?,
                serde_json::Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        Some(node)
    }

    pub(crate) fn parse_feed(
        document: &serde_json::Value,
        spec: &FeedSpec,
    ) -> Result<String, TrackerError> {
        let path = spec
            .field_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .ok_or(TrackerError::Unconfigured)?;
        let node = Self::extract(document, path).ok_or(TrackerError::Unavailable)?;
        let value = match node {
            serde_json::Value::String(value) => value.trim().to_owned(),
            serde_json::Value::Number(number) => number.to_string(),
            _ => return Err(TrackerError::Unavailable),
        };
        // An empty value is no version: replacing the last known value
        // with "" would send an empty header on the next request.
        if value.is_empty() {
            return Err(TrackerError::Unavailable);
        }
        // The version is sent as an HTTP header. A value a header cannot
        // carry (an internal newline or other control byte) would make every
        // request's header conversion fail and fall back to the deployment's
        // stale configured value, so it is no observation: the last known
        // working version stays.
        if http::HeaderValue::from_str(&value).is_err() {
            return Err(TrackerError::Unavailable);
        }
        Ok(value)
    }

    /// Atomically replaces the state file.
    pub(crate) fn persist(path: &Path, tracked: &TrackedVersion) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(tracked)?;
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)
    }

    /// Writes a state file as an earlier run would have, for tests that need
    /// a pre-existing value.
    pub fn persist_for_test(path: &Path, value: &str) {
        Self::persist(
            path,
            &TrackedVersion {
                value: value.to_owned(),
                source: "test".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
                // Written as an earlier build did: nothing was inspected.
                helper_inspected: false,
            },
        )
        .unwrap();
    }

    /// Writes a state file with a helper hash, for tests that need a
    /// previous release's helper on disk.
    pub fn persist_with_helper_for_test(
        path: &Path,
        value: &str,
        source: &str,
        helper_sha256: &str,
    ) {
        Self::persist(
            path,
            &TrackedVersion {
                value: value.to_owned(),
                source: source.into(),
                observed_at_ms: 1,
                helper_sha256: Some(helper_sha256.to_owned()),
                helper_changed_from: None,
                // The helper hash could only come from a read that inspected
                // the release, so this state is marked as inspected.
                helper_inspected: true,
            },
        )
        .unwrap();
    }

    /// Re-reads the state file from disk so a value another process wrote
    /// (the scheduled refresh) is picked up without a restart.
    pub fn reload(&self) -> Option<Arc<str>> {
        let value: Option<Arc<str>> =
            Self::read_state(&self.state_path).map(|tracked| Arc::from(tracked.value.as_str()));
        if let Some(value) = &value {
            *self.current.write().unwrap() = Some(value.clone());
        }
        self.current.read().unwrap().clone()
    }

    /// The helper change the last successful read saw: `(previous, current)`.
    /// It is taken out of memory once, so the caller that reports it alerts
    /// on the transition only; the state file keeps the change for an
    /// operator but a later poll does not read it back as news.
    pub fn take_helper_change(&self) -> Option<(String, String)> {
        self.pending_helper_change.lock().unwrap().take()
    }
}

#[async_trait]
impl ClientVersionTracker for FileClientVersionTracker {
    fn header(&self) -> &'static str {
        self.header
    }

    fn current(&self) -> Option<Arc<str>> {
        // The state file is a few hundred bytes. Reading it on every request
        // is what makes a value another process recorded (the daily check,
        // an operator) reach the wire on the next request, with no reload.
        match Self::read_state(&self.state_path) {
            Some(tracked) => {
                let value: Arc<str> = Arc::from(tracked.value.as_str());
                *self.current.write().unwrap() = Some(value.clone());
                Some(value)
            }
            // Missing or malformed: the last value seen in memory stays, so
            // a half-written file never blanks the header.
            None => self.current.read().unwrap().clone(),
        }
    }

    async fn refresh(&self) -> Result<Option<Arc<str>>, TrackerError> {
        match &self.source {
            VersionSource::Unconfigured => {
                // Quietly skip: the last known value stays in use.
                Err(TrackerError::Unconfigured)
            }
            VersionSource::Lane { feed } => {
                let _guard = self.refreshing.lock().await;
                self.refresh_lane(feed).await
            }
            VersionSource::Feed { url, field_path } => {
                let feed = FeedSpec {
                    url: url.clone(),
                    field_path: field_path.clone(),
                };
                if !feed.is_configured() {
                    // Quietly skip: the last known value stays in use.
                    return Err(TrackerError::Unconfigured);
                }
                let _guard = self.refreshing.lock().await;
                self.refresh_feed(&feed).await
            }
        }
    }
}

impl FileClientVersionTracker {
    /// A public request with no credential: `HEAD` reads only the headers.
    /// The body is returned as it arrives, not collected: the reader stops
    /// at the cap while the bytes are still coming, so a response of any
    /// size is refused without being held first.
    pub(crate) async fn request(
        &self,
        url: &str,
        method: http::Method,
    ) -> Result<http::Response<hyper::body::Incoming>, TrackerError> {
        let request = http::Request::builder()
            .method(method)
            .uri(url)
            .header(http::header::ACCEPT, "application/json")
            .header(
                http::header::USER_AGENT,
                concat!("llmux/", env!("CARGO_PKG_VERSION")),
            )
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .map_err(|_| TrackerError::Unavailable)?;
        let response = self
            .client
            .request(request)
            .await
            .map_err(|_| TrackerError::Unavailable)?;
        Ok(response)
    }

    /// The release-bundle request. It is separate from the feed client so
    /// a loopback feed fixture remains possible while an off-origin bundle
    /// name is never dialed when DNS resolves it to a non-public address.
    pub(crate) async fn request_bundle(
        &self,
        url: &str,
        method: http::Method,
    ) -> Result<http::Response<hyper::body::Incoming>, TrackerError> {
        let request = http::Request::builder()
            .method(method)
            .uri(url)
            .header(http::header::ACCEPT, "application/json")
            .header(
                http::header::USER_AGENT,
                concat!("llmux/", env!("CARGO_PKG_VERSION")),
            )
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .map_err(|_| TrackerError::Unavailable)?;
        let response = self
            .bundle_client
            .request(request)
            .await
            .map_err(|_| TrackerError::Unavailable)?;
        Ok(response)
    }

    /// Reads a response body up to `max_bytes`; past the cap it is a faulty
    /// or hostile endpoint, not a release, and the last known value stays.
    pub(crate) async fn body(
        &self,
        response: http::Response<hyper::body::Incoming>,
        max_bytes: u64,
    ) -> Result<Vec<u8>, TrackerError> {
        let cap = read_cap(max_bytes);
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| TrackerError::Unavailable)?;
            if frame
                .data_ref()
                .is_some_and(|data| bytes.len() as u64 + data.len() as u64 > cap)
            {
                return Err(TrackerError::Unavailable);
            }
            if let Some(data) = frame.data_ref() {
                bytes.extend_from_slice(data);
            }
        }
        Ok(bytes)
    }
}

/// The cap is the limit the caller asked for; no lower ceiling is applied
/// here. The feed asks for 64 KiB, while a release bundle asks for 512 MiB:
/// a real `0.3.60` zip is 398.8 MB, so a 256 MiB ceiling would stop the
/// download before the asar could be parsed and the release would stay
/// unseen.
fn read_cap(max_bytes: u64) -> u64 {
    max_bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};

    #[test]
    fn extracts_a_dotted_path_from_objects_and_arrays() {
        let document = serde_json::json!({"releases": [{"version": "0.3.57"}], "lane": 8});
        assert_eq!(
            FileClientVersionTracker::extract(&document, "releases.0.version").unwrap(),
            "0.3.57"
        );
        assert_eq!(
            FileClientVersionTracker::extract(&document, "lane").unwrap(),
            8
        );
        assert!(FileClientVersionTracker::extract(&document, "releases.3.version").is_none());
        assert!(FileClientVersionTracker::extract(&document, "nope").is_none());
    }

    #[test]
    fn parses_string_and_number_fields_but_not_objects() {
        let spec = FeedSpec {
            url: Some("https://example.invalid/feed".into()),
            field_path: Some("lane".into()),
        };
        assert_eq!(
            FileClientVersionTracker::parse_feed(&serde_json::json!({"lane": "9"}), &spec).unwrap(),
            "9"
        );
        assert_eq!(
            FileClientVersionTracker::parse_feed(&serde_json::json!({"lane": 9}), &spec).unwrap(),
            "9"
        );
        assert!(FileClientVersionTracker::parse_feed(
            &serde_json::json!({"lane": {"n": 9}}),
            &spec
        )
        .is_err());
        let unconfigured = FeedSpec::default();
        assert_eq!(
            FileClientVersionTracker::parse_feed(&serde_json::json!({"lane": 9}), &unconfigured),
            Err(TrackerError::Unconfigured)
        );
    }

    /// An empty or whitespace-only version is no version: the refresh fails
    /// so the last known value stays in use instead of being replaced by "".
    #[test]
    fn an_empty_feed_value_is_a_failed_refresh() {
        let spec = FeedSpec {
            url: Some("https://example.invalid/feed".into()),
            field_path: Some("lane".into()),
        };
        assert_eq!(
            FileClientVersionTracker::parse_feed(&serde_json::json!({"lane": ""}), &spec),
            Err(TrackerError::Unavailable)
        );
        assert_eq!(
            FileClientVersionTracker::parse_feed(&serde_json::json!({"lane": "  \t "}), &spec),
            Err(TrackerError::Unavailable)
        );
    }

    /// A version is sent as an HTTP header value. A feed value holding a
    /// character a header cannot carry (an internal newline, a control
    /// byte) would make every request's `HeaderValue` conversion fail and
    /// silently fall back to the deployment's stale configured header, so
    /// it is refused as an observation and the last known value stays.
    #[test]
    fn a_feed_value_that_cannot_be_a_header_is_a_failed_refresh() {
        let spec = FeedSpec {
            url: Some("https://example.invalid/feed".into()),
            field_path: Some("lane".into()),
        };
        for value in [
            "8\n9",
            "8\r\nx-injected: 1",
            "8\u{0}9",
            "8\u{7f}",
            "lane\u{1f}",
        ] {
            assert_eq!(
                FileClientVersionTracker::parse_feed(&serde_json::json!({ "lane": value }), &spec),
                Err(TrackerError::Unavailable),
                "{value:?} cannot be sent as a header"
            );
        }
        // An outer trim keeps a printable value usable.
        assert_eq!(
            FileClientVersionTracker::parse_feed(
                &serde_json::json!({"lane": " 2026.12.1 "}),
                &spec
            ),
            Ok("2026.12.1".into())
        );
    }

    #[tokio::test]
    async fn unconfigured_tracker_skips_the_feed_and_keeps_the_last_known_value() {
        // A state file left by an earlier run is still the value to send.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "test".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: false,
            },
        )
        .unwrap();
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            FeedSpec::default().into(),
        );
        assert_eq!(tracker.current().as_deref(), Some("8"));
        assert_eq!(tracker.refresh().await, Err(TrackerError::Unconfigured));
        assert_eq!(tracker.current().as_deref(), Some("8"));
    }

    #[tokio::test]
    async fn refresh_records_the_feed_value_in_the_state_file_and_memory() {
        let server = llmux_testkit::TestServer::start(Router::new().route(
            "/feed",
            get(|| async { axum::Json(serde_json::json!({"lane": "9"})) }),
        ))
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            (FeedSpec {
                url: Some(format!("{}/feed", server.url())),
                field_path: Some("lane".into()),
            })
            .into(),
        );
        assert_eq!(tracker.current(), None);
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("9"));
        assert_eq!(tracker.current().as_deref(), Some("9"));
        let on_disk: TrackedVersion =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk.value, "9");
        assert_eq!(on_disk.source, format!("{}/feed", server.url()));
        assert!(on_disk.observed_at_ms > 0);
    }

    #[tokio::test]
    async fn an_unreadable_feed_leaves_the_state_file_untouched() {
        // Nothing listens on this port.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            (FeedSpec {
                url: Some("http://127.0.0.1:9/feed".into()),
                field_path: Some("lane".into()),
            })
            .into(),
        );
        assert_eq!(tracker.refresh().await, Err(TrackerError::Unavailable));
        assert!(!path.exists());
        assert_eq!(tracker.current(), None);
    }

    #[tokio::test]
    async fn reload_picks_up_a_value_another_process_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            FeedSpec::default().into(),
        );
        assert_eq!(tracker.current(), None);
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "other".into(),
                observed_at_ms: 2,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: false,
            },
        )
        .unwrap();
        assert_eq!(tracker.reload().as_deref(), Some("8"));
        assert_eq!(tracker.current().as_deref(), Some("8"));
    }

    /// (D1-d-i) A lane value another process wrote to the state file is the
    /// value on the very next request: nothing is hard-coded, and no reload
    /// or restart is needed.
    #[tokio::test]
    async fn the_lane_value_in_the_state_file_is_the_value_on_the_next_request() {
        use crate::openai_compat::OpenAiCompat;
        use futures_util::FutureExt;
        use llmux_types::AuthMaterial;
        use llmux_types::ProviderAdapter as _;
        use llmux_types::{
            Billing, Deployment, DeploymentIdx, InboundFormat, QuotaSpec, RequestId,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = Arc::new(FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            VersionSource::Unconfigured,
        ));
        let adapter =
            OpenAiCompat::with_version_tracker(llmux_types::provider::DEEPAI_CODE, tracker.clone());
        let mut deployment = Deployment {
            headers: http::HeaderMap::new(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: llmux_types::ProviderKind(llmux_types::provider::DEEPAI_CODE.into()),
            credential: "key".into(),
            base_url: "https://api.deepai.org/deepai_code".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: std::time::Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        deployment
            .headers
            .insert("x-deepai-code-theos", http::HeaderValue::from_static("7"));
        let req = llmux_types::GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "m".into(),
            stream: false,
            body: bytes::Bytes::from_static(br#"{"model":"m","messages":[]}"#),
            est_input_tokens: 0,
            anthropic_headers: http::HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let build = |adapter: &OpenAiCompat, dep: &Deployment| {
            adapter
                .build_request(&req, dep, &AuthMaterial::None)
                .now_or_never()
                .unwrap()
                .unwrap()
        };
        // No state yet: the deployment header.
        assert_eq!(
            build(&adapter, &deployment).headers()["x-deepai-code-theos"],
            "7"
        );
        // Another process (the daily refresh, or an operator) records a lane.
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "dmg 0.3.56".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: true,
            },
        )
        .unwrap();
        assert_eq!(
            build(&adapter, &deployment).headers()["x-deepai-code-theos"],
            "8"
        );
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "9".into(),
                source: "dmg 0.3.57".into(),
                observed_at_ms: 2,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: true,
            },
        )
        .unwrap();
        assert_eq!(
            build(&adapter, &deployment).headers()["x-deepai-code-theos"],
            "9"
        );
        // The tracker's reported value is the one on the wire.
        assert_eq!(tracker.current().as_deref(), Some("9"));
    }

    /// (D1-d-ii) A 426 makes the executor refresh the tracker once and retry
    /// with the lane the state holds. With the lane source, that refresh
    /// follows a release change: the retry carries the new lane. When the
    /// release is unchanged the refresh returns the recorded lane without a
    /// download, and a retry that is refused again parks the leg (the
    /// request path itself is covered in `llmux-core` with a fake tracker).
    #[tokio::test]
    async fn a_refresh_after_a_release_change_hands_out_the_new_lane_for_the_retry() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bundles = Arc::new(AtomicUsize::new(0));
        // The release the feed names: 0.3.56, then 0.3.57 after the 426.
        let release = Arc::new(AtomicUsize::new(56));
        let release_in_route = Arc::clone(&release);
        let feed = {
            let release = release_in_route;
            move || {
                let release = Arc::clone(&release);
                async move {
                    let version = release.load(Ordering::Relaxed);
                    (
                        [(http::header::CONTENT_TYPE, "text/yaml")],
                        format!(
                            "version: 0.3.{version}\nfiles:\n  - url: DeepAI-Code-0.3.{version}.dmg\n    sha512: x\npath: DeepAI-Code-0.3.{version}.dmg\nreleaseDate: '2026-12-02T05:36:42Z'\n"
                        ),
                    )
                        .into_response()
                }
            }
        };
        let bundle = |lane: &'static str| {
            let bundles = Arc::clone(&bundles);
            move || {
                let bundles = Arc::clone(&bundles);
                async move {
                    bundles.fetch_add(1, Ordering::Relaxed);
                    axum::body::Bytes::from(crate::release_bundle::fixture::release_zip_named(
                        lane, None,
                    ))
                }
            }
        };
        let server = llmux_testkit::TestServer::start(
            Router::new()
                .route("/releases/latest-mac.yml", get(feed.clone()))
                .route("/releases/DeepAI-Code-0.3.56.dmg", get(bundle("8")))
                .route("/releases/DeepAI-Code-0.3.57.dmg", get(bundle("9"))),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            dir.path().join("deepai_code.json"),
            VersionSource::Lane {
                feed: format!("{}/releases/latest-mac.yml", server.url()),
            },
        );
        // The release the last read came from names lane 8.
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        assert_eq!(bundles.load(Ordering::Relaxed), 1);
        let on_disk: TrackedVersion =
            serde_json::from_slice(&std::fs::read(dir.path().join("deepai_code.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.source, "dmg 0.3.56");
        // Same release: the recorded lane, nothing downloaded.
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        assert_eq!(bundles.load(Ordering::Relaxed), 1);
        // A 426 arrives; the one refresh before the retry finds a new release.
        release.store(57, Ordering::Relaxed);
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("9"));
        assert_eq!(bundles.load(Ordering::Relaxed), 2);
        assert_eq!(tracker.current().as_deref(), Some("9"));
    }

    /// (D1-a) The lane is read from the public release feed, not
    /// hard-coded: the feed names the app version and the bundle, and only a
    /// new version fetches the bundle. The state file records the lane with
    /// its release.
    #[tokio::test]
    async fn a_new_release_reads_the_lane_from_the_bundle_once() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bundles = Arc::new(AtomicUsize::new(0));
        let bundles_in_route = Arc::clone(&bundles);
        let server = llmux_testkit::TestServer::start(
            Router::new()
                .route(
                    "/latest-mac.yml",
                    get(|| async {
                        (
                            [(http::header::CONTENT_TYPE, "text/yaml")],
                            "version: 0.3.56\nfiles:\n  - url: DeepAI-Code-0.3.56.dmg\n    sha512: x\nreleaseDate: '2026-12-02T05:36:42Z'\n",
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/DeepAI-Code-0.3.56.dmg",
                    get({
                        let bundles = bundles_in_route;
                        move || {
                            let bundles = Arc::clone(&bundles);
                            async move {
                                bundles.fetch_add(1, Ordering::Relaxed);
                                axum::body::Bytes::from(
                                    crate::release_bundle::fixture::release_zip_named("8", None),
                                )
                            }
                        }
                    }),
                ),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            VersionSource::Lane {
                feed: format!("{}/latest-mac.yml", server.url()),
            },
        );
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        let on_disk: TrackedVersion =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk.value, "8");
        assert_eq!(on_disk.source, "dmg 0.3.56");
        assert!(on_disk.observed_at_ms > 0);
        // Same release again: the recorded lane, and no second download.
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        assert_eq!(bundles.load(Ordering::Relaxed), 1);
    }

    /// The production bundle URL is HTTPS. The TLS layer chooses the
    /// scheme and hands the same URI to the inner connector, which refuses
    /// any scheme but HTTP unless told otherwise: before the fix the
    /// request failed inside the connector and no HTTPS bundle was ever
    /// read. This serves the bundle over a trusted loopback TLS listener
    /// and reads it through the real request path.
    #[tokio::test]
    async fn the_bundle_is_read_over_https() {
        let (url, server) = https_bundle_once(br#""X-DeepAI-Code-Theos":"9""#).await;
        let dir = tempfile::tempdir().unwrap();
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            dir.path().join("deepai_code.json"),
            VersionSource::Unconfigured,
        )
        .with_bundle_client_for_test(https_bundle_client());
        let response = tracker
            .request_bundle(&url, http::Method::GET)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let body = tracker.body(response, 1024 * 1024).await.unwrap();
        assert_eq!(
            FileClientVersionTracker::lane_from_bundle(&body).as_deref(),
            Some("9")
        );
        server.await.unwrap();
    }

    /// The bundle reader accepts the whole release: a real `0.3.60` bundle is
    /// 398,799,583 bytes, so a read must not stop below the bundle limit. The
    /// feed keeps its own 64 KiB limit; the cap is what the caller asked for.
    #[test]
    fn a_read_cap_is_the_limit_the_caller_asked_for() {
        assert_eq!(read_cap(64 * 1024), 64 * 1024);
        let bundle = crate::release_bundle::MAX_BUNDLE_BYTES;
        assert_eq!(read_cap(bundle), bundle);
        assert!(
            bundle > 398_799_583,
            "the published 0.3.60 bundle fits in the bundle limit"
        );
    }

    /// The fixture CA and its leaf certificate, decoded once for the test's
    /// TLS server and client. The CA is the trust anchor; the leaf is what
    /// the server presents, so the chain is verified the way production
    /// verifies a real host.
    fn https_bundle_identity() -> (
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::CertificateDer<'static>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ) {
        use base64::Engine as _;
        fn der(pem: &str) -> Vec<u8> {
            let body: String = pem
                .lines()
                .filter(|line| !line.starts_with("-----"))
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(body)
                .expect("the fixture is valid PEM")
        }
        let ca = rustls::pki_types::CertificateDer::from(der(include_str!(
            "../tests/fixtures/ca-cert.pem"
        )));
        let leaf = rustls::pki_types::CertificateDer::from(der(include_str!(
            "../tests/fixtures/leaf-cert.pem"
        )));
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
                der(include_str!("../tests/fixtures/leaf-key.pem")),
            ));
        (vec![leaf], ca, key)
    }

    /// A bundle client that trusts only the fixture CA, so the HTTPS
    /// transfer completes against the local listener.
    fn https_bundle_client() -> BundleHttpClient {
        let (_, ca, _) = https_bundle_identity();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).expect("the fixture CA is a trust anchor");
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        bundle_client_with_tls_config(tls)
    }

    /// Serves one HTTPS GET with `body` on a loopback port and returns its
    /// URL plus the accept task.
    async fn https_bundle_once(body: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (chain, _, key) = https_bundle_identity();
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..read]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            stream.flush().await.unwrap();
            let _ = stream.shutdown().await;
        });
        (
            format!("https://127.0.0.1:{port}/DeepAI-Code-0.3.56.dmg"),
            task,
        )
    }

    /// The release feed is read as electron-updater writes it: `version`
    /// and the first `files[].url`, quoted or not; a feed without either is
    /// not a release.
    #[test]
    fn the_release_is_read_from_the_updater_feed() {
        use FileClientVersionTracker as T;
        let feed = b"version: 0.3.56\nfiles:\n  - url: DeepAI-Code-0.3.56.dmg\n    sha512: abc\n    size: 202000000\npath: DeepAI-Code-0.3.56.dmg\nsha512: abc\nreleaseDate: '2026-12-02T05:36:42Z'\n";
        let release = T::release_from_yml(feed).unwrap();
        assert_eq!(release.version, "0.3.56");
        assert_eq!(release.bundle, "DeepAI-Code-0.3.56.dmg");
        let quoted = b"version: \"0.3.57\"\nfiles:\n  - url: \"https://downloads.deepai.org/x/DeepAI-Code-0.3.57.dmg\"\n";
        let release = T::release_from_yml(quoted).unwrap();
        assert_eq!(release.version, "0.3.57");
        assert!(release.bundle.starts_with("https://"));
        assert!(T::release_from_yml(b"files:\n  - url: a.dmg\n").is_none());
        assert!(T::release_from_yml(b"version: 0.3.56\n").is_none());
    }

    /// The app version out of a release file name, and nothing out of a
    /// redirect that names no release.
    #[test]
    fn the_app_version_is_read_from_the_release_file_name() {
        use FileClientVersionTracker as T;
        assert_eq!(
            T::app_version_from_location("https://files.example/DeepAI-Code-0.3.56.dmg").as_deref(),
            Some("0.3.56")
        );
        assert_eq!(
            T::app_version_from_location("/download/deepai-code-0.4.0-arm64.dmg?x=1").as_deref(),
            Some("0.4.0")
        );
        assert!(T::app_version_from_location("/download/latest").is_none());
        assert!(T::app_version_from_location("/download/DeepAI-Code.dmg").is_none());
    }

    /// The lane constant is read next to its header name in the bundle, and
    /// a bundle without it yields no lane.
    #[test]
    fn the_lane_is_read_next_to_its_header_name() {
        use FileClientVersionTracker as T;
        assert_eq!(
            T::lane_from_bundle(br#"let h={"X-DeepAI-Code-Theos":"8"};"#).as_deref(),
            Some("8")
        );
        assert_eq!(
            T::lane_from_bundle(b"X-DeepAI-Code-Theos: \"12\"").as_deref(),
            Some("12")
        );
        assert_eq!(
            T::lane_from_bundle(br#""X-DeepAI-Code-Proof":"abc""X-DeepAI-Code-Theos": "9""#)
                .as_deref(),
            Some("9")
        );
        assert!(T::lane_from_bundle(b"nothing here").is_none());
        assert!(T::lane_from_bundle(b"X-DeepAI-Code-Theos: [1,2]").is_none());
    }

    /// (D1-d-ii) When the source cannot be read the last known lane stays
    /// and the refusal is not retried: `refresh()` fails, which parks the leg.
    #[tokio::test]
    async fn an_unreadable_source_keeps_the_last_lane_and_fails_the_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "dmg 0.3.56".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: true,
            },
        )
        .unwrap();
        // Nothing listens on this port.
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            VersionSource::Lane {
                feed: "http://127.0.0.1:9/latest-mac.yml".into(),
            },
        );
        assert_eq!(tracker.refresh().await, Err(TrackerError::Unavailable));
        assert_eq!(tracker.current().as_deref(), Some("8"));
    }
    /// A response streamed in chunks with no `Content-Length`: past the
    /// cap the read stops while the bytes are still arriving, so the gateway
    /// never holds more than the cap however large the response is. The
    /// server sends slowly and forever; a reader that collected the whole
    /// body first would never return from it, and the streaming reader
    /// refuses at the cap.
    #[tokio::test]
    async fn a_response_over_the_cap_is_refused_while_streaming() {
        use axum::body::Body;
        use futures_util::StreamExt;
        let server = llmux_testkit::TestServer::start(Router::new().route(
            "/big",
            get(|| async {
                let stream = futures_util::stream::unfold((), |()| async move {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    let chunk = axum::body::Bytes::from(vec![b'x'; 64 * 1024]);
                    Some((Ok::<_, std::io::Error>(chunk), ()))
                })
                .take(4096);
                (
                    [(http::header::CONTENT_TYPE, "application/octet-stream")],
                    Body::from_stream(stream),
                )
            }),
        ))
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            dir.path().join("deepai_code.json"),
            VersionSource::Unconfigured,
        );
        let started = std::time::Instant::now();
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let response = tracker
                .request(&format!("{}/big", server.url()), http::Method::GET)
                .await
                .unwrap();
            tracker.body(response, 1024 * 1024).await
        })
        .await
        .expect("the read must stop at the cap, not wait for the whole body");
        assert_eq!(read, Err(TrackerError::Unavailable));
        // 16 chunks of 64 KiB is the 1 MiB cap; at 20 ms each that is under
        // a second, against the 80 s the whole body would take.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "the reader stopped at the cap after {:?}, not after the whole body",
            started.elapsed()
        );
    }

    /// (D2-4) The lane tracker also reads the proof helper's bytes from the
    /// release bundle. When a release changes those bytes, the change is
    /// recorded with the lane, before any 426 arrives.
    #[tokio::test]
    async fn a_changed_helper_is_recorded_with_the_lane() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicU8, Ordering};
        // The release the feed names: 0 = 0.3.56 (helper v1), 1 = 0.3.57
        // (helper v2). The lane stays "8" in both.
        let release = Arc::new(AtomicU8::new(0));
        let feed_release = Arc::clone(&release);
        // The bundle is the format the app ships: a zip whose deflated
        // `app.asar` carries the helper at the path its header names.
        fn bundle(helper: &[u8]) -> Vec<u8> {
            crate::release_bundle::fixture::release_zip(Some(helper))
        }
        let server = llmux_testkit::TestServer::start(
            Router::new()
                .route(
                    "/latest-mac.yml",
                    get(move || {
                        let release = Arc::clone(&feed_release);
                        async move {
                            let version = if release.load(Ordering::Relaxed) == 0 {
                                "0.3.56"
                            } else {
                                "0.3.57"
                            };
                            (
                                [(http::header::CONTENT_TYPE, "text/yaml")],
                                format!(
                                    "version: {version}\nfiles:\n  - url: DeepAI-Code-{version}.dmg\n"
                                ),
                            )
                                .into_response()
                        }
                    }),
                )
                .route(
                    "/DeepAI-Code-0.3.56.dmg",
                    get(|| async { axum::body::Bytes::from(bundle(b"PROOF-HELPER-V1")) }),
                )
                .route(
                    "/DeepAI-Code-0.3.57.dmg",
                    get(|| async { axum::body::Bytes::from(bundle(b"PROOF-HELPER-V2")) }),
                ),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            VersionSource::Lane {
                feed: format!("{}/latest-mac.yml", server.url()),
            },
        );
        tracker.refresh().await.unwrap();
        let first: TrackedVersion = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            first.helper_sha256.as_deref(),
            Some(sha256_hex(b"PROOF-HELPER-V1").as_str()),
            "the helper's own bytes are hashed"
        );
        assert!(first.helper_changed_from.is_none(), "no prior helper");
        assert!(first.helper_inspected, "the asar was read");

        // A later release changes the helper's bytes but keeps the lane.
        release.store(1, Ordering::Relaxed);
        let lane = tracker.refresh().await.unwrap();
        assert_eq!(lane.as_deref(), Some("8"), "the lane is unchanged");
        let second: TrackedVersion =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            second.helper_sha256.as_deref(),
            Some(sha256_hex(b"PROOF-HELPER-V2").as_str())
        );
        assert_eq!(
            second.helper_changed_from.as_deref(),
            first.helper_sha256.as_deref(),
            "the change is recorded with the release that changed it"
        );
        // The poll after the change reports it once; a later same-release
        // poll has nothing to report.
        assert_eq!(
            tracker.take_helper_change(),
            Some((
                first.helper_sha256.clone().unwrap(),
                second.helper_sha256.clone().unwrap()
            ))
        );
        assert_eq!(tracker.take_helper_change(), None);
        tracker.refresh().await.unwrap();
        assert_eq!(tracker.take_helper_change(), None);
        let third: TrackedVersion = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(third.helper_changed_from, second.helper_changed_from);
    }

    /// An upgraded state file (no `helper_inspected` field) names the same
    /// release as the feed, but its helper hash is empty because the old
    /// reader never looked: the first poll reads the bundle once to record
    /// the baseline, and only later polls of that release skip it.
    #[tokio::test]
    async fn an_upgraded_state_inspects_the_same_release_once() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bundles = Arc::new(AtomicUsize::new(0));
        let bundles_in_route = Arc::clone(&bundles);
        let server = llmux_testkit::TestServer::start(
            Router::new()
                .route(
                    "/latest-mac.yml",
                    get(|| async {
                        (
                            [(http::header::CONTENT_TYPE, "text/yaml")],
                            "version: 0.3.60\nfiles:\n  - url: DeepAI-Code-0.3.60.dmg\n",
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/DeepAI-Code-0.3.60.dmg",
                    get(move || {
                        let bundles = Arc::clone(&bundles_in_route);
                        async move {
                            bundles.fetch_add(1, Ordering::Relaxed);
                            axum::body::Bytes::from(crate::release_bundle::fixture::release_zip(
                                Some(b"PROOF-HELPER-V1"),
                            ))
                        }
                    }),
                ),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        // The state an earlier build left: the same release, no hash.
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "dmg 0.3.60".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
                helper_inspected: false,
            },
        )
        .unwrap();
        let tracker = FileClientVersionTracker::new(
            "x-deepai-code-theos",
            path.clone(),
            VersionSource::Lane {
                feed: format!("{}/latest-mac.yml", server.url()),
            },
        );
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        assert_eq!(bundles.load(Ordering::Relaxed), 1, "the baseline is read");
        let recorded: TrackedVersion =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            recorded.helper_sha256.as_deref(),
            Some(sha256_hex(b"PROOF-HELPER-V1").as_str())
        );
        assert!(recorded.helper_inspected);
        // The same release again now skips the download.
        assert_eq!(tracker.refresh().await.unwrap().as_deref(), Some("8"));
        assert_eq!(bundles.load(Ordering::Relaxed), 1);
    }

    /// The asar copy is hashed, not the tree copy next to it in the bundle:
    /// they are different files, and a scanner cannot tell which one it
    /// found.
    #[test]
    fn the_helper_hash_is_the_asar_copy_not_the_tree_copy() {
        let zip = crate::release_bundle::fixture::release_zip(Some(b"PROOF-HELPER-V1"));
        let read = crate::release_bundle::read_release(&zip).unwrap();
        assert_eq!(read.lane.as_deref(), Some("8"));
        assert_eq!(
            read.helper_sha256.as_deref(),
            Some(sha256_hex(b"PROOF-HELPER-V1").as_str())
        );
        assert_ne!(
            read.helper_sha256.as_deref(),
            Some(sha256_hex(b"TREE-COPY-THAT-THE-APP-DOES-NOT-RUN").as_str()),
            "the tree copy is not the file the app runs"
        );
    }

    /// A bundle without the helper yields no hash: nothing is invented. The
    /// bundle was read (the lane is there), so an empty hash means the
    /// release carries no helper.
    #[test]
    fn a_bundle_without_the_helper_yields_no_hash() {
        let zip = crate::release_bundle::fixture::release_zip(None);
        let read = crate::release_bundle::read_release(&zip).unwrap();
        assert_eq!(read.lane.as_deref(), Some("8"));
        assert!(read.helper_sha256.is_none());
    }

    /// Bytes that are not the release's format are no observation at all:
    /// a literal in them cannot stand in for the helper.
    #[test]
    fn a_bundle_that_is_not_a_zip_is_not_inspected() {
        let bytes = br#"{"X-DeepAI-Code-Theos":"8" "t3-resource-monitor"}"#;
        assert!(crate::release_bundle::read_release(bytes).is_none());
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        crate::release_bundle::hex(&Sha256::digest(bytes))
    }
}
