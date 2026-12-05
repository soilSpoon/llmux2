//! Tracks the client identity an upstream insists on. DeepAI Code refuses a
//! request whose lane header names a retired app version (HTTP 426) and does
//! not publish the current value; the only durable source is the released
//! app bundle itself. The release feed says only that the release changed.
//! The balance endpoint (`/deepai_code/theos`) is not a lane source: with a
//! stale lane it answers the same 426, so it cannot be used to recover one. A tracker reads that source on demand and keeps the
//! last value it saw, so the gateway sends the current marker without anyone
//! editing configuration or code.

use async_trait::async_trait;
use std::sync::Arc;

/// Why a tracker could not produce a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackerError {
    /// The tracker has no source configured (`url` or `field_path` unset).
    /// Nothing is wrong: the last known value stays in use.
    Unconfigured,
    /// The source could not be read or did not contain the field.
    Unavailable,
}

/// The header an adapter stamps with the tracked value.
#[async_trait]
pub trait ClientVersionTracker: Send + Sync {
    /// Header name the tracked value is sent under.
    fn header(&self) -> &'static str;

    /// The value to send now: the last one the tracker observed, or `None`
    /// when it never observed one. Must not do network I/O.
    fn current(&self) -> Option<Arc<str>>;

    /// Re-reads the source. A configured tracker that reads a new value
    /// records it (state file included) before returning; an unconfigured one
    /// returns `Err(Unconfigured)` without touching anything.
    async fn refresh(&self) -> Result<Option<Arc<str>>, TrackerError>;

    /// The check-in and proof headers a request carries, once the client has
    /// checked in with the upstream. Empty until a check-in state exists:
    /// nothing here imitates the app's check-in, and no value is invented.
    /// Must not do network I/O.
    fn checkin_headers(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }
}

/// A tracker with no source. `current()` is always `None`, so adapters keep
/// whatever their deployment headers already carry.
pub struct NoClientVersionTracker;

#[async_trait]
impl ClientVersionTracker for NoClientVersionTracker {
    fn header(&self) -> &'static str {
        ""
    }

    fn current(&self) -> Option<Arc<str>> {
        None
    }

    async fn refresh(&self) -> Result<Option<Arc<str>>, TrackerError> {
        Err(TrackerError::Unconfigured)
    }
}
