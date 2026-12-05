//! The DeepAI Code lane source of the client-version tracker: a public
//! download's redirect names the release, and the lane header constant is
//! read from the release bundle, once per release. Nothing here makes a
//! model call or sends a credential; nothing here imitates the app's
//! check-in or its proof and machine headers.

use crate::version_tracker::{FeedSpec, FileClientVersionTracker, TrackedVersion};
use llmux_types::TrackerError;
use std::sync::Arc;

/// The largest bundle read. DeepAI Code's is about 200 MB; past the cap it
/// is a faulty or hostile endpoint, not a release.
const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

/// A release bundle is read once per app version: the state file records
/// which version the lane was read from, and the bundle is not fetched again
/// until the download names a different one.
pub struct LaneRelease;

impl LaneRelease {
    /// How a lane's provenance is written in the state file: the app
    /// version the bundle carried, so an operator reading the file sees
    /// which release the lane belongs to.
    pub fn source(app_version: &str) -> String {
        format!("dmg {app_version}")
    }
}

impl FileClientVersionTracker {
    /// The lane from the DeepAI Code release. `HEAD` on the public download
    /// answers with a redirect whose target names the release
    /// (`...-0.3.56.dmg`). When that app version is not the one last read,
    /// the bundle is fetched once and the lane constant read out of it;
    /// otherwise the recorded lane is the current one and nothing is
    /// downloaded.
    pub(crate) async fn refresh_lane(
        &self,
        download: &str,
    ) -> Result<Option<Arc<str>>, TrackerError> {
        let response = self.request(download, http::Method::HEAD).await?;
        if !(response.status().is_success() || response.status().is_redirection()) {
            return Err(TrackerError::Unavailable);
        }
        let location = response
            .headers()
            .get(http::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(TrackerError::Unavailable)?;
        let app_version =
            Self::app_version_from_location(location).ok_or(TrackerError::Unavailable)?;
        let recorded = Self::read_state(&self.state_path);
        if recorded
            .as_ref()
            .is_some_and(|tracked| tracked.source == LaneRelease::source(&app_version))
        {
            // Same release: the recorded lane is the current one.
            return Ok(recorded.map(|tracked| Arc::from(tracked.value.as_str())));
        }
        let bundle_url = absolute_url(download, location);
        let response = self.request(&bundle_url, http::Method::GET).await?;
        if !response.status().is_success() {
            return Err(TrackerError::Unavailable);
        }
        let bundle = self.body(response, MAX_BUNDLE_BYTES).await?;
        let lane = Self::lane_from_bundle(&bundle).ok_or(TrackerError::Unavailable)?;
        let tracked = TrackedVersion {
            value: lane,
            source: LaneRelease::source(&app_version),
            observed_at_ms: now_ms(),
        };
        self.record(tracked).await.map(Some)
    }

    /// The version from a JSON feed: the document is small, and a body past
    /// the cap is a faulty or hostile endpoint, not a version.
    pub(crate) async fn refresh_feed(
        &self,
        feed: &FeedSpec,
    ) -> Result<Option<Arc<str>>, TrackerError> {
        let url = feed.url.as_deref().unwrap_or_default();
        let response = self.request(url, http::Method::GET).await?;
        if !response.status().is_success() {
            return Err(TrackerError::Unavailable);
        }
        const MAX_FEED_BYTES: u64 = 64 * 1024;
        let bytes = self.body(response, MAX_FEED_BYTES).await?;
        let document: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| TrackerError::Unavailable)?;
        let value = Self::parse_feed(&document, feed)?;
        let tracked = TrackedVersion {
            source: url.to_owned(),
            value,
            observed_at_ms: now_ms(),
        };
        self.record(tracked).await.map(Some)
    }

    /// Disk first, then memory: a reader never sees a value that is not
    /// also on disk for the next start.
    async fn record(&self, tracked: TrackedVersion) -> Result<Arc<str>, TrackerError> {
        let value: Arc<str> = Arc::from(tracked.value.as_str());
        let path = self.state_path.clone();
        let persisted = tokio::task::spawn_blocking(move || Self::persist(&path, &tracked)).await;
        match persisted {
            Ok(Ok(())) => {
                *self.current.write().unwrap() = Some(value.clone());
                Ok(value)
            }
            _ => Err(TrackerError::Unavailable),
        }
    }

    /// The app version from a redirect target's file name: the digits and
    /// dots before `.dmg` (or another extension), for example
    /// `DeepAI-Code-0.3.56.dmg` or `deepai-code-0.3.56-arm64.dmg`.
    pub fn app_version_from_location(location: &str) -> Option<String> {
        let file = location.rsplit(['/', '\\']).next()?;
        let file = file.split(['?', '#']).next()?;
        let stem = file.strip_suffix(".dmg")?;
        // A version is digits and dots only, starting with a digit. The name
        // may carry a suffix after it (`...-0.4.0-arm64`), so the first
        // segment that reads as a version is it, not the last one.
        stem.split(['-', '_'])
            .find(|segment| {
                !segment.is_empty()
                    && segment.starts_with(|c: char| c.is_ascii_digit())
                    && segment.chars().all(|c| c.is_ascii_digit() || c == '.')
            })
            .map(str::to_owned)
    }

    /// The lane constant out of a release bundle: the header name followed
    /// by its value. The bundle is an Electron `app.asar` archive, a plain
    /// concatenation of files, so the constant is found as bytes.
    pub fn lane_from_bundle(bundle: &[u8]) -> Option<String> {
        let needle = b"X-DeepAI-Code-Theos";
        let mut rest = bundle;
        loop {
            let at = find(rest, needle)?;
            let after = &rest[at + needle.len()..];
            if let Some(lane) = lane_after_header(after) {
                return Some(lane);
            }
            rest = after;
        }
    }
}

/// A release bundle may name the header in a comment or a string table
/// before the real assignment, so every occurrence is tried in turn.
fn lane_after_header(after: &[u8]) -> Option<String> {
    let mut i = 0;
    // `"X-DeepAI-Code-Theos": "8"` or `"X-DeepAI-Code-Theos":"8"`
    while i < after.len() && (after[i] == b' ' || after[i] == b'\t') {
        i += 1;
    }
    if after.get(i) != Some(&b'"') {
        // Not a quoted header name: an object key in minified form ends
        // with the quote already consumed. Try a colon directly.
    }
    // Skip the closing quote of the key and whitespace.
    if after.get(i) == Some(&b'"') {
        i += 1;
    }
    while i < after.len()
        && (after[i] == b' ' || after[i] == b'\t' || after[i] == b'\n' || after[i] == b'\r')
    {
        i += 1;
    }
    if after.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < after.len()
        && (after[i] == b' ' || after[i] == b'\t' || after[i] == b'\n' || after[i] == b'\r')
    {
        i += 1;
    }
    let quote = match after.get(i) {
        Some(&b'"') => b'"',
        Some(&b'\'') => b'\'',
        _ => return None,
    };
    i += 1;
    let start = i;
    while i < after.len() && after[i] != quote {
        i += 1;
    }
    if i >= after.len() || i == start {
        return None;
    }
    let value = std::str::from_utf8(&after[start..i]).ok()?;
    // The lane is a short token; a long value is not it.
    (value.len() <= 16 && !value.is_empty()).then(|| value.to_owned())
}

/// A small `memmem`, so no new dependency is needed.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Resolves a redirect target against the download URL: the target may be
/// absolute or relative.
fn absolute_url(base: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_owned();
    }
    match base.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if location.starts_with('/') {
                format!("{scheme}://{authority}{location}")
            } else {
                let directory = base
                    .rsplit_once('/')
                    .map(|(dir, _)| dir)
                    .unwrap_or_default();
                format!("{scheme}://{authority}{directory}/{location}")
            }
        }
        None => location.to_owned(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}
