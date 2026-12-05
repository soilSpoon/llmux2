//! The DeepAI Code lane source of the client-version tracker: the public
//! release feed names the release, and the lane header constant is read
//! from the release bundle, once per release. Nothing here makes a
//! model call or sends a credential; nothing here imitates the app's
//! check-in or its proof and machine headers.

use crate::version_tracker::{FeedSpec, FileClientVersionTracker, TrackedVersion};
use llmux_types::TrackerError;
use std::sync::Arc;

/// The largest bundle read. DeepAI Code's is about 200 MB; past the cap it
/// is a faulty or hostile endpoint, not a release.
const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

/// The name of the proof helper whose bytes are hashed with each release,
/// so a change to the proof algorithm is seen before a 426 names it.
pub(crate) const HELPER_NAME: &[u8] = b"t3-resource-monitor";

/// The release the feed names.
pub struct LaneRelease {
    /// The app version, as `version:` states it.
    pub version: String,
    /// The bundle URL, as `files[].url` states it (often relative).
    pub bundle: String,
}

impl LaneRelease {
    /// How a lane's provenance is written in the state file: the app
    /// version the bundle carried, so an operator reading the file sees
    /// which release the lane belongs to.
    pub fn source(app_version: &str) -> String {
        format!("dmg {app_version}")
    }
}

impl FileClientVersionTracker {
    /// The lane from the DeepAI Code release. The release feed (electron-
    /// updater's `latest-mac.yml`, public) names the app version and the
    /// bundle. When that version is not the one last read, the bundle is
    /// fetched once and the lane constant read out of it; otherwise the
    /// recorded lane is the current one and nothing is downloaded. A feed
    /// that names no version or no bundle is not a release: `Unavailable`.
    pub(crate) async fn refresh_lane(&self, feed: &str) -> Result<Option<Arc<str>>, TrackerError> {
        let response = self.request(feed, http::Method::GET).await?;
        if !response.status().is_success() {
            return Err(TrackerError::Unavailable);
        }
        const MAX_FEED_BYTES: u64 = 64 * 1024;
        let bytes = self.body(response, MAX_FEED_BYTES).await?;
        let release = Self::release_from_yml(&bytes).ok_or(TrackerError::Unavailable)?;
        let recorded = Self::read_state(&self.state_path);
        if recorded
            .as_ref()
            .is_some_and(|tracked| tracked.source == LaneRelease::source(&release.version))
        {
            // Same release: the recorded lane is the current one.
            return Ok(recorded.map(|tracked| Arc::from(tracked.value.as_str())));
        }
        let bundle_url = absolute_url(feed, &release.bundle);
        let response = self.request(&bundle_url, http::Method::GET).await?;
        if !response.status().is_success() {
            return Err(TrackerError::Unavailable);
        }
        let bundle = self.body(response, MAX_BUNDLE_BYTES).await?;
        let lane = Self::lane_from_bundle(&bundle).ok_or(TrackerError::Unavailable)?;
        let helper_sha256 = Self::helper_sha256_from_bundle(&bundle);
        // The helper is compared with the last release's, whatever that
        // release was. A new app version that keeps the helper is not a
        // change; a changed helper is recorded even when the lane is the
        // same, because the proof it produces may differ. A bundle without
        // the helper keeps the comparison unset rather than naming a change
        // that was not observed.
        let helper_changed_from = match (&recorded, &helper_sha256) {
            (Some(previous), Some(current)) => (previous.helper_sha256.as_deref()
                != Some(current.as_str()))
            .then(|| previous.helper_sha256.clone())
            .flatten(),
            _ => None,
        };
        let tracked = TrackedVersion {
            value: lane,
            source: LaneRelease::source(&release.version),
            observed_at_ms: now_ms(),
            helper_sha256,
            helper_changed_from,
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
            helper_sha256: None,
            helper_changed_from: None,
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

    /// The release the feed names: `version:` and the first `files[].url`.
    /// The URL is relative to the feed (electron-updater resolves it that
    /// way) and is kept as written; the caller resolves it.
    pub fn release_from_yml(yml: &[u8]) -> Option<LaneRelease> {
        let text = std::str::from_utf8(yml).ok()?;
        let mut version = None;
        let mut bundle = None;
        let mut in_files = false;
        for line in text.lines() {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if trimmed.starts_with("files:") {
                in_files = true;
                continue;
            }
            if in_files && indent == 0 && !trimmed.starts_with('#') && !trimmed.is_empty() {
                in_files = false;
            }
            if let Some(value) = trimmed.strip_prefix("version:") {
                if version.is_none() {
                    version = Some(value.trim().trim_matches('"').to_owned());
                }
            } else if in_files {
                // `  - url: name.dmg` (a list item) or `    url: name.dmg`.
                let field = trimmed.strip_prefix("- ").unwrap_or(trimmed);
                if let Some(value) = field.strip_prefix("url:") {
                    if bundle.is_none() {
                        bundle = Some(value.trim().trim_matches('"').to_owned());
                    }
                }
            }
        }
        let version = version.filter(|v| !v.is_empty())?;
        let bundle = bundle.filter(|u| !u.is_empty())?;
        Some(LaneRelease { version, bundle })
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

    /// SHA-256 of the proof helper's bytes in a release bundle, or `None`
    /// when the bundle names no helper. The helper is read the same way as
    /// the lane: as bytes, by name. The bytes after the *last* occurrence
    /// of the name are hashed, up to the next NUL or the end of the bundle,
    /// so a name in a string table does not shadow the bytes that follow.
    pub fn helper_sha256_from_bundle(bundle: &[u8]) -> Option<String> {
        use sha2::{Digest, Sha256};
        let at = find_last(bundle, HELPER_NAME)?;
        let rest = &bundle[at + HELPER_NAME.len()..];
        // A separator (NUL, quote or newline) may follow the name; the
        // helper's bytes start after it and run to the next NUL or quote.
        let rest = rest
            .strip_prefix(&[0][..])
            .or_else(|| rest.strip_prefix(b"\""))
            .or_else(|| rest.strip_prefix(b"\n"))
            .unwrap_or(rest);
        let end = rest
            .iter()
            .position(|&b| b == 0 || b == b'"' || b == b'\n')
            .unwrap_or(rest.len());
        (end > 0).then(|| hex(&Sha256::digest(&rest[..end])))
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

/// Resolves the feed's bundle url (or a redirect target) against the URL
/// it was read from: the target may be absolute, root-relative or relative
/// to the document's directory.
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
                // The directory is the base without its last segment; it
                // already carries scheme and authority.
                let directory = base
                    .rsplit_once('/')
                    .map(|(dir, _)| dir)
                    .unwrap_or_default();
                format!("{directory}/{location}")
            }
        }
        None => location.to_owned(),
    }
}

/// The last occurrence of `needle`, so a name in a string table does not
/// shadow the bytes that follow it.
fn find_last(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// Lowercase hex, so the state file reads the same on every platform.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::absolute_url;

    /// The lane has one source, the bundle. The balance endpoint
    /// `/deepai_code/theos` answers the same 426 whenever the lane is stale
    /// (measured 2026-12-05), so a tracker that read it would learn nothing
    /// exactly when it needs to. This fixes that no tracker source builds a
    /// request to it: the only URLs a tracker requests are the feed and the
    /// bundle the feed names. The sources are read at compile time, so the
    /// test needs no working directory; this test's own text is not among
    /// them.
    #[test]
    fn the_lane_tracker_never_requests_the_balance_endpoint() {
        for (file, text) in [
            (
                "version_lane.rs",
                include_str!("version_lane.rs")
                    .split("#[cfg(test)]")
                    .next()
                    .unwrap_or(""),
            ),
            ("version_tracker.rs", include_str!("version_tracker.rs")),
            (
                "client_version.rs",
                include_str!("../../llmux-types/src/client_version.rs"),
            ),
        ] {
            let code = text
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            // Built from parts so this test's own source does not carry
            // the path it forbids.
            let path = format!("/{}", ["deepai_code", "theos"].join("/"));
            assert!(!code.contains(&path), "{file} names the balance endpoint");
        }
    }

    /// electron-updater writes `files[].url` relative to the feed; a
    /// redirect target may be absolute or root-relative. All three resolve
    /// against the document they came from, and never double the origin.
    #[test]
    fn a_relative_bundle_url_resolves_against_the_feed() {
        let feed = "https://downloads.deepai.org/deepai-code/releases/latest-mac.yml";
        assert_eq!(
            absolute_url(feed, "DeepAI-Code-0.3.56.dmg"),
            "https://downloads.deepai.org/deepai-code/releases/DeepAI-Code-0.3.56.dmg"
        );
        assert_eq!(
            absolute_url(feed, "/x/DeepAI-Code-0.3.56.dmg"),
            "https://downloads.deepai.org/x/DeepAI-Code-0.3.56.dmg"
        );
        assert_eq!(
            absolute_url(
                feed,
                "https://downloads.deepai.org/x/DeepAI-Code-0.3.56.dmg"
            ),
            "https://downloads.deepai.org/x/DeepAI-Code-0.3.56.dmg"
        );
    }
}
