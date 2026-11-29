//! Account-safety trips for owned subscriptions.
//!
//! An owned subscription is one person's account, so some upstream answers
//! are about the account, not the request. Two responses follow:
//!
//! - A hard trip (a 403, a failed token refresh, or an account warning in an
//!   error body) disables the credential and writes its trip file. While the
//!   file exists the credential starts disabled on every load, so a reload, a
//!   restart or a slot swap cannot reopen it; an operator removes the file.
//! - A soft trip (`trip_429s` rate limits within a day) parks every leg on the
//!   account for a day. The park lifts on its own.
//!
//! Both write one line to stderr so the host's alerting can page the operator.

use llmux_types::SubscriptionGuard;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::Instant;

pub(crate) const DAY: Duration = Duration::from_secs(86_400);

/// Lowercase fragments of an upstream error that speak about the account
/// rather than the request. A buyer prompt that the provider flags as a
/// policy violation counts too: that is how an account gets banned.
const ACCOUNT_WARNINGS: [&str; 8] = [
    "deactivated",
    "suspended",
    "banned",
    "terms of service",
    "terms of use",
    "violat",
    "suspicious activity",
    "unusual activity",
];

pub(crate) fn account_warning(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    ACCOUNT_WARNINGS.iter().any(|marker| text.contains(marker))
}

/// Whether a guard's trip file marks the account as tripped.
pub(crate) fn tripped(guard: &SubscriptionGuard) -> bool {
    guard
        .trip_file
        .as_deref()
        .is_some_and(|path| Path::new(path).exists())
}

pub(crate) struct AccountTrip {
    credential: Arc<str>,
    file: Option<Arc<str>>,
    threshold: usize,
    rate_limits: Mutex<VecDeque<Instant>>,
}

impl AccountTrip {
    pub fn new(credential: Arc<str>, guard: &SubscriptionGuard) -> Self {
        Self {
            credential,
            file: guard.trip_file.clone(),
            threshold: guard.trip_429s as usize,
            rate_limits: Mutex::default(),
        }
    }

    /// Disable the account and persist the trip. `reason` is a fixed label,
    /// never upstream text, so no credential or prompt material is written.
    pub fn trip(&self, disabled: &AtomicBool, reason: &'static str) {
        disabled.store(true, Ordering::Relaxed);
        let credential = &self.credential;
        if let Some(path) = &self.file {
            let record = serde_json::json!({
                "credential": &**credential,
                "reason": reason,
                "at_ms": crate::request_log::now_ms(),
            });
            if let Err(err) = std::fs::write(&**path, format!("{record}\n")) {
                eprintln!(
                    "llmux: owned subscription {credential}: trip file {path} not written: {err}"
                );
            }
        }
        eprintln!(
            "llmux: owned subscription {credential} tripped ({reason}): disabled until its trip file is removed"
        );
    }

    /// Count one rate limit; true when it is the account's `trip_429s`-th
    /// within a day. The count restarts after a park.
    pub fn rate_limited(&self, now: Instant) -> bool {
        let mut seen = self
            .rate_limits
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        while seen
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= DAY)
        {
            seen.pop_front();
        }
        seen.push_back(now);
        if seen.len() < self.threshold {
            return false;
        }
        seen.clear();
        eprintln!(
            "llmux: owned subscription {} parked for a day after {} rate limits within a day",
            self.credential, self.threshold
        );
        true
    }
}
