//! A client-version tracker that keeps the last observed value in a state
//! file. The feed (URL and the JSON path of the version field) is supplied by
//! the operator; while either is unset the tracker is unconfigured, skips
//! every refresh and the adapter keeps sending the deployment's own header.
//!
//! One file per tracked header. Writes are atomic (temp file + rename) so a
//! crash mid-write never leaves a half value on disk.

use async_trait::async_trait;
use http_body_util::BodyExt;
use llmux_types::{ClientVersionTracker, TrackerError};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

/// Where the current value is read from.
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
    /// The value adapters send.
    pub value: String,
    /// Where the value came from the last time it was read.
    pub source: String,
    /// Unix epoch milliseconds of the last successful read.
    pub observed_at_ms: u64,
}

pub struct FileClientVersionTracker {
    header: &'static str,
    state_path: PathBuf,
    feed: FeedSpec,
    client: llmux_types::HttpClient,
    /// The value to send now; mirrors the state file after every load.
    current: RwLock<Option<Arc<str>>>,
    /// Serialises refreshes so two 426s never read the feed at once.
    refreshing: tokio::sync::Mutex<()>,
}

impl FileClientVersionTracker {
    /// Loads the state file if it exists; a missing or unreadable file leaves
    /// `current()` unset, which is not an error (a fresh host has no value yet).
    pub fn new(header: &'static str, state_path: PathBuf, feed: FeedSpec) -> Self {
        let current: Option<Arc<str>> = std::fs::read(&state_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TrackedVersion>(&bytes).ok())
            .map(|tracked| Arc::from(tracked.value.as_str()));
        Self {
            header,
            state_path,
            feed,
            client: llmux_types::http_client(),
            current: RwLock::new(current),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    pub fn feed(&self) -> &FeedSpec {
        &self.feed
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

    fn parse_feed(document: &serde_json::Value, spec: &FeedSpec) -> Result<String, TrackerError> {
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
    fn persist(path: &Path, tracked: &TrackedVersion) -> std::io::Result<()> {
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
            },
        )
        .unwrap();
    }

    /// Re-reads the state file from disk so a value another process wrote
    /// (the scheduled refresh) is picked up without a restart.
    pub fn reload(&self) -> Option<Arc<str>> {
        let value: Option<Arc<str>> = std::fs::read(&self.state_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TrackedVersion>(&bytes).ok())
            .map(|tracked| Arc::from(tracked.value.as_str()));
        if let Some(value) = &value {
            *self.current.write().unwrap() = Some(value.clone());
        }
        self.current.read().unwrap().clone()
    }
}

#[async_trait]
impl ClientVersionTracker for FileClientVersionTracker {
    fn header(&self) -> &'static str {
        self.header
    }

    fn current(&self) -> Option<Arc<str>> {
        self.current.read().unwrap().clone()
    }

    async fn refresh(&self) -> Result<Option<Arc<str>>, TrackerError> {
        if !self.feed.is_configured() {
            // Quietly skip: the last known value stays in use.
            return Err(TrackerError::Unconfigured);
        }
        let _guard = self.refreshing.lock().await;
        let url = self.feed.url.clone().expect("configured url");
        let request = http::Request::builder()
            .uri(&url)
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
        if !response.status().is_success() {
            return Err(TrackerError::Unavailable);
        }
        // The feed is a small JSON document. A body past the cap is a faulty
        // or hostile endpoint, not a version: keep the last known value
        // rather than buffer an unbounded response in memory.
        const MAX_FEED_BYTES: u64 = 64 * 1024;
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| TrackerError::Unavailable)?;
            if frame
                .data_ref()
                .is_some_and(|data| bytes.len() as u64 + data.len() as u64 > MAX_FEED_BYTES)
            {
                return Err(TrackerError::Unavailable);
            }
            if let Some(data) = frame.data_ref() {
                bytes.extend_from_slice(data);
            }
        }
        let document: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| TrackerError::Unavailable)?;
        let value = Self::parse_feed(&document, &self.feed)?;
        let observed: Arc<str> = Arc::from(value.as_str());
        let tracked = TrackedVersion {
            value,
            source: url,
            observed_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis() as u64)
                .unwrap_or_default(),
        };
        // Disk first, then memory: a reader never sees a value that is not
        // also on disk for the next start.
        let path = self.state_path.clone();
        let persisted = tokio::task::spawn_blocking(move || Self::persist(&path, &tracked)).await;
        match persisted {
            Ok(Ok(())) => {
                *self.current.write().unwrap() = Some(observed.clone());
                Ok(Some(observed))
            }
            _ => Err(TrackerError::Unavailable),
        }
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
            },
        )
        .unwrap();
        let tracker =
            FileClientVersionTracker::new("x-deepai-code-theos", path.clone(), FeedSpec::default());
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
            FeedSpec {
                url: Some(format!("{}/feed", server.url())),
                field_path: Some("lane".into()),
            },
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
            FeedSpec {
                url: Some("http://127.0.0.1:9/feed".into()),
                field_path: Some("lane".into()),
            },
        );
        assert_eq!(tracker.refresh().await, Err(TrackerError::Unavailable));
        assert!(!path.exists());
        assert_eq!(tracker.current(), None);
    }

    #[tokio::test]
    async fn reload_picks_up_a_value_another_process_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepai_code.json");
        let tracker =
            FileClientVersionTracker::new("x-deepai-code-theos", path.clone(), FeedSpec::default());
        assert_eq!(tracker.current(), None);
        FileClientVersionTracker::persist(
            &path,
            &TrackedVersion {
                value: "8".into(),
                source: "other".into(),
                observed_at_ms: 2,
            },
        )
        .unwrap();
        assert_eq!(tracker.reload().as_deref(), Some("8"));
        assert_eq!(tracker.current().as_deref(), Some("8"));
    }
}
