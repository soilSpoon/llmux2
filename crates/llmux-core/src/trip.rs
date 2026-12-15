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

/// Characters of each upstream string read for account warnings.
const SCANNED_CHARS: usize = 4_096;

/// Whether an error body speaks about the account. Only the upstream's own
/// words count: the message-like fields of a JSON body (or the whole text of
/// a non-JSON one), minus anything quoted, because upstreams quote a rejected
/// request's parameters and values back and a buyer must not be able to close
/// the owner's account by naming one.
pub(crate) fn account_warning(body: &[u8]) -> bool {
    let parsed = serde_json::from_slice::<serde_json::Value>(body).ok();
    let lossy;
    let mut texts = Vec::new();
    match &parsed {
        Some(value) => spoken(value, &mut texts),
        None => {
            lossy = String::from_utf8_lossy(body);
            texts.push(&*lossy);
        }
    }
    texts.iter().any(|text| {
        let text = unquoted(text).to_ascii_lowercase();
        ACCOUNT_WARNINGS.iter().any(|marker| text.contains(marker))
    })
}

/// Collect the strings an upstream writes itself. `param`, `loc` and other
/// fields that name parts of the request are skipped.
fn spoken<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| spoken(item, out)),
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                if matches!(
                    key.as_str(),
                    "error"
                        | "errors"
                        | "message"
                        | "msg"
                        | "detail"
                        | "code"
                        | "type"
                        | "reason"
                        | "error_description"
                ) {
                    spoken(value, out);
                }
            }
        }
        _ => {}
    }
}

/// `text` without its quoted spans. `"…"` and `` `…` `` always quote; `'`
/// quotes only when it opens after a non-word character and closes before
/// one, so an apostrophe (`account's`) is ordinary text. Only the first
/// [`SCANNED_CHARS`] characters are read, which bounds the quadratic worst
/// case of many unclosed quotes; account warnings lead their message.
fn unquoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().take(SCANNED_CHARS).collect();
    let word = |at: usize| chars.get(at).is_some_and(|c| c.is_alphanumeric());
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let quote = chars[at];
        let opens = match quote {
            '"' | '`' => true,
            '\'' => at == 0 || !word(at - 1),
            _ => false,
        };
        let close = opens
            .then(|| {
                (at + 1..chars.len())
                    .find(|&end| chars[end] == quote && (quote != '\'' || !word(end + 1)))
            })
            .flatten();
        match close {
            Some(end) => {
                out.push(' ');
                at = end + 1;
            }
            None => {
                out.push(quote);
                at += 1;
            }
        }
    }
    out
}

/// What an operator does to reopen a tripped account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripRecovery {
    /// The guard keeps a trip file: remove it, then reload or restart.
    RemoveFileThenReload,
    /// No trip file is configured, so the trip lives only in this process:
    /// a reload or restart reopens the account.
    Reload,
}

impl TripRecovery {
    /// The operator instruction, for errors and logs.
    pub fn instruction(self) -> &'static str {
        match self {
            Self::RemoveFileThenReload => {
                "remove its trip file, then reload or restart the gateway"
            }
            Self::Reload => "reload or restart the gateway (the trip is not recorded on disk)",
        }
    }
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

    pub fn recovery(&self) -> TripRecovery {
        if self.file.is_some() {
            TripRecovery::RemoveFileThenReload
        } else {
            TripRecovery::Reload
        }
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
            UpstreamError::BadRequest { body, .. }
            | UpstreamError::ModelNotFound { body, .. }
            | UpstreamError::ProviderRejected { body, .. }
            | UpstreamError::Server { body, .. },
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
            "llmux: owned subscription {credential} tripped ({reason}): disabled; to reopen, {}",
            self.recovery().instruction()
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
    use bytes::Bytes;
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

    #[test]
    fn account_warnings_survive_apostrophes_but_not_quoted_request_values() {
        for spoken in [
            br#"{"error":{"message":"Your account's access was suspended for violating OpenAI's terms."}}"#.as_slice(),
            br#"{"error":{"code":"account_deactivated","message":"Unsupported parameter: 'x'"}}"#,
            b"Your account's been suspended for violating our 'usage' terms.",
            b"Your account has been banned.",
        ] {
            assert!(account_warning(spoken), "{}", String::from_utf8_lossy(spoken));
        }
        for echoed in [
            br#"{"error":{"message":"Unsupported parameter: 'banned_tools'","param":"banned_tools"}}"#.as_slice(),
            br#"{"error":{"message":"Unknown tool \"suspended\" in 'tools[0]'"}}"#,
            br#"{"error":{"message":"Bad request","param":"terms_of_service"}}"#,
            b"unknown field `violation`",
        ] {
            assert!(!account_warning(echoed), "{}", String::from_utf8_lossy(echoed));
        }
    }

    #[test]
    fn server_error_bodies_are_scanned_without_turning_every_server_error_into_a_trip() {
        use http::StatusCode;

        let warning = UpstreamError::Server {
            status: StatusCode::BAD_GATEWAY,
            body: Bytes::from_static(
                br#"{"error":{"code":"invalid_request_error","message":"Account suspended by upstream policy enforcement"}}"#,
            ),
        };
        let (trip, disabled) = (account(), AtomicBool::new(false));
        trip.observe(&disabled, Some(&warning), false, None);
        assert!(trip.is_tripped() && disabled.load(Ordering::Relaxed));

        let ordinary = UpstreamError::Server {
            status: StatusCode::BAD_GATEWAY,
            body: Bytes::from_static(br#"{"error":{"message":"upstream exploded"}}"#),
        };
        let (trip, disabled) = (account(), AtomicBool::new(false));
        trip.observe(&disabled, Some(&ordinary), false, None);
        assert!(!trip.is_tripped() && !disabled.load(Ordering::Relaxed));
    }

    #[test]
    fn deployment_quota_insufficiency_does_not_count_toward_account_trip() {
        let (trip, disabled) = (account(), AtomicBool::new(false));
        let insufficient = UpstreamError::DeploymentQuotaExhausted {
            reset_at: None,
            body: bytes::Bytes::new(),
        };
        for attempt in 1..=3 {
            assert!(
                !trip.observe(&disabled, Some(&insufficient), false, None),
                "deployment-scoped refusal {attempt} must not park the account"
            );
        }
        assert!(!trip.is_tripped());
        assert!(!disabled.load(Ordering::Relaxed));

        for account_wide in [
            UpstreamError::RateLimited { retry_after: None },
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: Bytes::new(),
            },
        ] {
            let (trip, disabled) = (account(), AtomicBool::new(false));
            assert!(!trip.observe(&disabled, Some(&account_wide), false, None));
            assert!(!trip.observe(&disabled, Some(&account_wide), false, None));
            assert!(
                trip.observe(&disabled, Some(&account_wide), false, None),
                "account-wide rate/quota signals still count toward the trip"
            );
        }
    }
}
