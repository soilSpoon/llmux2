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
use http_body_util::BodyExt;
use llmux_types::{ClientVersionTracker, TrackerError};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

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
}

pub struct FileClientVersionTracker {
    header: &'static str,
    pub(crate) state_path: PathBuf,
    source: VersionSource,
    client: llmux_types::HttpClient,
    /// The value to send now; mirrors the state file after every load.
    pub(crate) current: RwLock<Option<Arc<str>>>,
    /// Serialises refreshes so two 426s never read the source at once.
    refreshing: tokio::sync::Mutex<()>,
}

impl FileClientVersionTracker {
    /// Loads the state file if it exists; a missing or unreadable file leaves
    /// `current()` unset, which is not an error (a fresh host has no value yet).
    pub fn new(header: &'static str, state_path: PathBuf, source: VersionSource) -> Self {
        let current =
            Self::read_state(&state_path).map(|tracked| Arc::from(tracked.value.as_str()));
        Self {
            header,
            state_path,
            source,
            client: llmux_types::http_client(),
            current: RwLock::new(current),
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
            },
        )
        .unwrap();
    }

    pub fn persist_for_test(path: &Path, value: &str) {
        Self::persist(
            path,
            &TrackedVersion {
                value: value.to_owned(),
                source: "test".into(),
                observed_at_ms: 1,
                helper_sha256: None,
                helper_changed_from: None,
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

    /// The helper hash change recorded in the state file, if the last read
    /// saw one: `(previous, current)`. `None` when the last read kept the
    /// helper or the bundle named none.
    pub fn helper_change(&self) -> Option<(String, String)> {
        let tracked = Self::read_state(&self.state_path)?;
        let previous = tracked.helper_changed_from?;
        Some((previous, tracked.helper_sha256?))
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
    pub(crate) async fn request(
        &self,
        url: &str,
        method: http::Method,
    ) -> Result<http::Response<http_body_util::Full<bytes::Bytes>>, TrackerError> {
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
        // Collect here so both callers see one body type; a HEAD has none.
        let (parts, body) = response.into_parts();
        let bytes = http_body_util::BodyExt::collect(body)
            .await
            .map_err(|_| TrackerError::Unavailable)?
            .to_bytes();
        Ok(http::Response::from_parts(
            parts,
            http_body_util::Full::new(bytes),
        ))
    }

    /// Reads a response body up to `max_bytes`; past the cap it is a faulty
    /// or hostile endpoint, not a release, and the last known value stays.
    pub(crate) async fn body(
        &self,
        response: http::Response<http_body_util::Full<bytes::Bytes>>,
        max_bytes: u64,
    ) -> Result<Vec<u8>, TrackerError> {
        const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;
        let cap = max_bytes.min(MAX_BUNDLE_BYTES);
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
                    let mut body = b"...".to_vec();
                    body.extend_from_slice(
                        format!(r#""X-DeepAI-Code-Theos":"{lane}"..."#).as_bytes(),
                    );
                    axum::body::Bytes::from(body)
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
                                axum::body::Bytes::from_static(
                                    br#"..."X-DeepAI-Code-Theos":"8"..."#,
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
        // The bundle bytes for a helper: the lane constant, then the helper's
        // name, a NUL and the helper's bytes. A plain fn so no closure is
        // moved into the route handlers.
        fn bundle(helper: &[u8]) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(br#"..."X-DeepAI-Code-Theos":"8"..."#);
            bytes.extend_from_slice(crate::version_lane::HELPER_NAME);
            bytes.push(0);
            bytes.extend_from_slice(helper);
            bytes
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
        assert!(first.helper_sha256.is_some(), "the helper is hashed");
        assert!(first.helper_changed_from.is_none(), "no prior helper");

        // A later release changes the helper's bytes but keeps the lane.
        release.store(1, Ordering::Relaxed);
        let lane = tracker.refresh().await.unwrap();
        assert_eq!(lane.as_deref(), Some("8"), "the lane is unchanged");
        let second: TrackedVersion =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_ne!(
            first.helper_sha256, second.helper_sha256,
            "the helper changed"
        );
        assert_eq!(
            second.helper_changed_from.as_deref(),
            first.helper_sha256.as_deref(),
            "the change is recorded with the release that changed it"
        );
        // Same release again: the recorded change is kept and nothing is read.
        tracker.refresh().await.unwrap();
        let third: TrackedVersion = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(third.helper_changed_from, second.helper_changed_from);
    }

    /// A bundle without the helper yields no hash: nothing is invented.
    #[test]
    fn a_bundle_without_the_helper_yields_no_hash() {
        use FileClientVersionTracker as T;
        assert!(T::helper_sha256_from_bundle(br#""X-DeepAI-Code-Theos":"8""#).is_none());
        assert!(T::helper_sha256_from_bundle(b"t3-resource-monitor").is_none());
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
}
