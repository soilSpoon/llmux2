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

use llmux_types::{SubscriptionGuard, UpstreamError};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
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

pub(crate) struct AccountTrip {
    credential: Arc<str>,
    file: Option<Arc<str>>,
    /// Set by a trip in this process; without a trip file it is the only
    /// record, so it lasts until the process restarts.
    tripped: AtomicBool,
    threshold: usize,
    rate_limits: Mutex<VecDeque<Instant>>,
}

impl AccountTrip {
    pub fn new(credential: Arc<str>, guard: &SubscriptionGuard) -> Self {
        Self {
            credential,
            file: guard.trip_file.clone(),
            // A trip found at load latches for this executor's lifetime:
            // startup never built a usable credential source for it, so
            // only a reload or restart (with the marker gone) reopens it.
            tripped: AtomicBool::new(guard.tripped()),
            threshold: guard.trip_429s as usize,
            rate_limits: Mutex::default(),
        }
    }

    /// Disable the account and persist the trip. `reason` is a fixed label,
    /// never upstream text, so no credential or prompt material is written.
    /// Whether the account is closed by a trip: this process recorded one,
    /// or the trip file exists, whoever wrote it (an executor replaced by a
    /// reload, an earlier process, an operator).
    pub fn is_tripped(&self) -> bool {
        if self.tripped.load(Ordering::Relaxed) {
            return true;
        }
        // A marker seen once latches like a trip of this executor: removing
        // it reopens the account only through a reload or restart.
        let seen = self
            .file
            .as_deref()
            .is_some_and(|path| Path::new(path).exists());
        if seen {
            self.tripped.store(true, Ordering::Relaxed);
        }
        seen
    }

    /// React to an upstream error from the account, inside or outside a
    /// committed stream. Trips on a fatal auth answer or an account warning;
    /// returns true when the account must be parked for a day.
    pub fn observe(
        &self,
        disabled: &AtomicBool,
        error: Option<&UpstreamError>,
        auth_fatal: bool,
        expires_at: Option<SystemTime>,
    ) -> bool {
        // An expired deployment's auth failure says nothing about the
        // account, inside a committed stream or not.
        if auth_fatal && expires_at.is_none_or(|end| SystemTime::now() < end) {
            self.trip(disabled, "auth_failure");
            return false;
        }
        if let Some(
            UpstreamError::BadRequest { body, .. } | UpstreamError::ModelNotFound { body, .. },
        ) = error
        {
            if account_warning(body) {
                self.trip(disabled, "account_warning");
                return false;
            }
        }
        matches!(
            error,
            Some(UpstreamError::RateLimited { .. } | UpstreamError::QuotaExhausted { .. })
        ) && self.rate_limited(Instant::now())
    }

    fn trip(&self, disabled: &AtomicBool, reason: &'static str) {
        self.tripped.store(true, Ordering::Relaxed);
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
    fn rate_limited(&self, now: Instant) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn account() -> AccountTrip {
        let guard = SubscriptionGuard {
            concurrent: 1,
            rpm: 1,
            rph: 1,
            rpd: 1,
            trip_429s: 3,
            trip_file: None,
        };
        AccountTrip::new("acct".into(), &guard)
    }

    #[test]
    fn an_expired_legs_auth_failure_says_nothing_about_the_account() {
        let forbidden = UpstreamError::Auth { refreshable: false };
        let expired = Some(SystemTime::now() - Duration::from_secs(1));
        let (trip, disabled) = (account(), AtomicBool::new(false));
        trip.observe(&disabled, Some(&forbidden), true, expired);
        assert!(!trip.is_tripped() && !disabled.load(Ordering::Relaxed));

        let live = Some(SystemTime::now() + Duration::from_secs(3_600));
        for expires_at in [live, None] {
            let (trip, disabled) = (account(), AtomicBool::new(false));
            trip.observe(&disabled, Some(&forbidden), true, expires_at);
            assert!(trip.is_tripped() && disabled.load(Ordering::Relaxed));
        }
    }
}
