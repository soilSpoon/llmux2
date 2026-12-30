//! A dynamic credential whose remote sign-in may not land yet.
//!
//! `disabled = true` is a routing decision, not a sign-in one: such a
//! credential is never contacted, so a dead account cannot cost the gateway a
//! remote refresh it will never use. An enabled credential signs in once at
//! load; when that remote sign-in is refused (a logged-out account, a revoked
//! refresh token, an outage) the credential loads *degraded* instead of
//! aborting the build: its `current()` reports `AuthError::Unavailable`, so
//! its legs fail over like a leg with no material and no request is ever sent
//! unauthenticated.
//!
//! One background task retries the sign-in with backoff until it lands, and a
//! request that needs the credential joins one start attempt directly, so a
//! returned login heals the credential in place without a reload. The task
//! holds a weak handle: a reload replaces the source, the old one drops, and
//! its retries stop instead of piling up.
//!
//! A structural failure is not a remote one: a missing or unparseable state
//! file (`AuthError::Unavailable`) is returned to the caller, whose config
//! load reported it, so bad local state stays fail-closed.

use async_trait::async_trait;
use llmux_types::{AccountIdentity, AuthError, AuthMaterial, CredentialSource};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;

/// The delay before the first background retry. Each later retry doubles it.
pub const FIRST_RETRY: Duration = Duration::from_secs(1);
/// The longest delay any retry waits.
pub const MAX_RETRY: Duration = Duration::from_secs(60);

/// One attempt at building the live source.
pub type Attempt =
    Pin<Box<dyn Future<Output = Result<Arc<dyn CredentialSource>, AuthError>> + Send>>;

/// Builds a fresh live source for each attempt, so a start whose config it
/// consumed can still be retried.
pub type Starter = Arc<dyn Fn() -> Attempt + Send + Sync>;

struct Inner {
    label: Arc<str>,
    start: Starter,
    /// The account the credential stands for, named from the config so a
    /// source that loads degraded still carries the replaced account's spend
    /// across a reload. The live source's own identity wins once it has one:
    /// it tracks the rotations the account's token lineage went through.
    identity: Option<AccountIdentity>,
    /// The live source once a sign-in lands; `None` while degraded or held.
    live: Mutex<Option<Arc<dyn CredentialSource>>>,
    /// Serializes start attempts, so a request and a retry never sign in
    /// twice at once (a second exchange can revoke the first token).
    gate: AsyncMutex<()>,
    first_delay: Duration,
    /// Set once a background retry task exists; a later failure only feeds it.
    retrying: AtomicBool,
}

/// A dynamic credential source that can be held back or degraded.
pub struct Retrying {
    inner: Arc<Inner>,
}

impl Retrying {
    /// A source that signs in now. A remote refusal degrades it and schedules
    /// retries; a structural `AuthError::Unavailable` is returned to the
    /// caller.
    pub async fn start(
        label: Arc<str>,
        start: Starter,
        identity: Option<AccountIdentity>,
        first_delay: Duration,
    ) -> Result<Arc<Self>, AuthError> {
        let retrying = Arc::new(Self {
            inner: Arc::new(Inner {
                label,
                start,
                identity,
                live: Mutex::new(None),
                gate: AsyncMutex::new(()),
                first_delay,
                retrying: AtomicBool::new(false),
            }),
        });
        match retrying.inner.sign_in().await {
            Ok(()) => {}
            Err(AuthError::Unavailable) => return Err(AuthError::Unavailable),
            Err(err) => {
                eprintln!(
                    "llmux-providers: credential '{}' did not sign in at load ({err}); its legs fail over while it retries",
                    retrying.inner.label
                );
                retrying.schedule_retries();
            }
        }
        Ok(retrying)
    }

    /// A source the config disables or the route never needs yet: it makes no
    /// sign-in attempt, and one starts only when a request asks for it.
    pub fn hold(label: Arc<str>, start: Starter, identity: Option<AccountIdentity>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Inner {
                label,
                start,
                identity,
                live: Mutex::new(None),
                gate: AsyncMutex::new(()),
                first_delay: FIRST_RETRY,
                retrying: AtomicBool::new(false),
            }),
        })
    }
}

impl Inner {
    fn live(&self) -> Option<Arc<dyn CredentialSource>> {
        self.live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// One serialized start attempt; the second caller that finds the source
    /// live does nothing.
    async fn sign_in(&self) -> Result<(), AuthError> {
        let _gate = self.gate.lock().await;
        if self.live().is_some() {
            return Ok(());
        }
        let source = (self.start.as_ref())().await?;
        *self.live.lock().unwrap_or_else(|err| err.into_inner()) = Some(source);
        Ok(())
    }
}

impl Retrying {
    /// Starts the one background task that retries until a sign-in lands.
    fn schedule_retries(&self) {
        if self.inner.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(background(Arc::downgrade(&self.inner)));
    }
}

async fn background(inner: Weak<Inner>) {
    let Some(first) = inner.upgrade().map(|inner| inner.first_delay) else {
        return;
    };
    let mut delay = first;
    loop {
        tokio::time::sleep(delay).await;
        let Some(inner) = inner.upgrade() else {
            // The source was replaced by a reload or the executor dropped it.
            return;
        };
        if inner.live().is_some() {
            return;
        }
        match inner.sign_in().await {
            Ok(()) => {
                eprintln!(
                    "llmux-providers: credential '{}' signed in again; it serves from the next request",
                    inner.label
                );
                return;
            }
            Err(err @ AuthError::Unavailable) => {
                // Structural, not remote: no later attempt can fix it.
                eprintln!(
                    "llmux-providers: credential '{}' cannot sign in ({err}); it stays closed",
                    inner.label
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "llmux-providers: credential '{}' sign-in retry failed ({err}); backing off",
                    inner.label
                );
            }
        }
        delay = delay.saturating_mul(2).min(MAX_RETRY);
    }
}

#[async_trait]
impl CredentialSource for Retrying {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        match self.inner.live() {
            Some(source) => source.current(),
            None => Err(AuthError::Unavailable),
        }
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        if let Some(source) = self.inner.live() {
            return source.refresh().await;
        }
        // The request's one attempt. A returned login heals the credential
        // here; a still-refused one reports the failure the route turns into
        // a non-fatal skip and keeps the background retries going. A
        // structural failure cannot heal, so it only closes the credential.
        let result = self.inner.sign_in().await;
        match result {
            Ok(()) | Err(AuthError::Unavailable) => {}
            Err(_) => self.schedule_retries(),
        }
        result
    }

    fn awaiting_login(&self) -> bool {
        self.inner.live().is_none()
    }

    fn account_identity(&self) -> Option<AccountIdentity> {
        self.inner
            .live()
            .and_then(|source| source.account_identity())
            .or_else(|| self.inner.identity.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A live source with one bearer.
    struct Key;

    #[async_trait]
    impl CredentialSource for Key {
        fn current(&self) -> Result<AuthMaterial, AuthError> {
            Ok(AuthMaterial::Bearer("token".into()))
        }

        async fn refresh(&self) -> Result<(), AuthError> {
            Ok(())
        }
    }

    /// A starter that refuses the first `failures` attempts, then succeeds.
    fn starter(failures: usize, calls: Arc<AtomicUsize>) -> Starter {
        Arc::new(move || -> Attempt {
            let calls = calls.clone();
            Box::pin(async move {
                let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt <= failures {
                    return Err(AuthError::RefreshFailed);
                }
                let source: Arc<dyn CredentialSource> = Arc::new(Key);
                Ok(source)
            })
        })
    }

    #[tokio::test]
    async fn a_structural_sign_in_is_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        // The first attempt is refused remotely, so the source degrades; the
        // retry finds unusable local state, which no later attempt can fix.
        let start: Starter = {
            let calls = calls.clone();
            Arc::new(move || -> Attempt {
                let calls = calls.clone();
                Box::pin(async move {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    match attempt {
                        1 => Err(AuthError::RefreshFailed),
                        _ => Err(AuthError::Unavailable),
                    }
                })
            })
        };
        let source = Retrying::start("structural".into(), start, None, Duration::from_millis(5))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one start and one retry, then the structural failure ends the loop"
        );
        assert!(source.awaiting_login());
    }

    #[tokio::test]
    async fn a_held_credential_contacts_nobody_until_a_request_asks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let source = Retrying::hold("held".into(), starter(0, calls.clone()), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(source.awaiting_login());
        assert!(matches!(source.current(), Err(AuthError::Unavailable)));

        source.refresh().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!source.awaiting_login());
        assert!(matches!(source.current(), Ok(AuthMaterial::Bearer(_))));
    }

    #[tokio::test]
    async fn a_refused_start_degrades_and_retries_with_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = std::time::Instant::now();
        let source = Retrying::start(
            "degraded".into(),
            starter(2, calls.clone()),
            None,
            Duration::from_millis(5),
        )
        .await
        .expect("a refused sign-in must not abort the build");
        assert!(source.awaiting_login());
        assert!(matches!(source.current(), Err(AuthError::Unavailable)));

        tokio::time::timeout(Duration::from_secs(2), async {
            while source.current().is_err() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the retries must land");
        // Two retries at 5ms then 10ms: the delay doubles instead of spinning.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= Duration::from_millis(15),
            "the retries must back off, not loop: {:?}",
            started.elapsed()
        );
        assert!(!source.awaiting_login());
    }

    #[tokio::test]
    async fn a_structural_start_failure_stays_fatal() {
        let start: Starter = Arc::new(|| -> Attempt {
            Box::pin(async { Err::<Arc<dyn CredentialSource>, AuthError>(AuthError::Unavailable) })
        });
        assert!(matches!(
            Retrying::start("structural".into(), start, None, FIRST_RETRY).await,
            Err(AuthError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn a_request_heals_a_degraded_credential() {
        let calls = Arc::new(AtomicUsize::new(0));
        let source = Retrying::start(
            "heal".into(),
            starter(1, calls.clone()),
            None,
            // Long enough that only the request can land the second attempt.
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(source.awaiting_login());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        source.refresh().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(source.current().is_ok());
    }

    /// A credential named by its config keeps that account while it has not
    /// signed in: a reload that loads degraded still carries its spend, and
    /// only a real account replacement (a changed config or token lineage)
    /// starts fresh.
    #[tokio::test]
    async fn a_source_without_a_sign_in_still_names_its_account() {
        let identity = AccountIdentity::from_coordinates(["synthetic-target".to_owned()]);
        let calls = Arc::new(AtomicUsize::new(0));
        let held = Retrying::hold(
            "held".into(),
            starter(0, calls.clone()),
            Some(identity.clone()),
        );
        assert!(held.awaiting_login());
        assert!(matches!(
            held.account_identity(),
            Some(named) if named == identity
        ));

        let refused = Retrying::start(
            "closed".into(),
            starter(usize::MAX, calls),
            Some(identity.clone()),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(refused.awaiting_login());
        assert!(matches!(
            refused.account_identity(),
            Some(named) if named == identity
        ));
    }

    #[tokio::test]
    async fn one_request_never_starts_the_credential_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let source = Retrying::hold("once".into(), starter(0, calls.clone()), None);
        assert!(source.refresh().await.is_ok());
        // A live source delegates, so the starter is not called again.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(source.refresh().await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
