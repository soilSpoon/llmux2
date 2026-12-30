//! Axum boundary for the OpenAI-compatible gateway.

mod admin;
mod body_spool;
mod budget_guard;
mod catalog;
mod char_filter;
mod dashboard;
mod free_catalog;
mod lifecycle;
#[cfg(unix)]
mod notify;
mod policy;
pub use lifecycle::{bind, serve};

use axum::body::Bytes;
use axum::{
    body::{self, Body},
    extract::{Request, State},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use llmux_config::{is_restricted_opencode_free_route, ApiKey, RuntimeConfig};
use llmux_core::{Executor, GatewayError, InitError, LiveModels, RequestLog, RoutedError};
use llmux_providers::autoclaw_portal::{AutoClawPortalConfig, AutoClawPortalSource};
use llmux_providers::nous_portal::{NousPortalConfig, NousPortalSource};
use llmux_providers::oauth::{OAuthConfig, OAuthCredentialSource};
use llmux_providers::{
    truncate_middle_for_format, AcpAgent, DevinAcp, DevinAcpConfig, NoAuthSource, OpenAiCompat,
    RequestMetadata, Retrying, Starter, StaticKey, FIRST_RETRY,
};
use llmux_providers::{DahlConfig, DahlCredentialSource};
use llmux_types::{
    provider, AccountIdentity, AcpAgentSpec, AuthError, ContextOverflow, CredentialSource,
    GatewayRequest, GatewayResponse, InboundFormat, LegStateFile, ProviderRegistry, RequestId,
    SpoolStore, SseEvent, TrafficClass, UpstreamError, MINIMAL_OPENAI_CHAT_COST,
};
use serde_json::{json, value::RawValue, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    error::Error,
    sync::Arc,
    time::{Duration, SystemTime},
};
use subtle::ConstantTimeEq;

/// The commit this binary was built from (see `build.rs`): a full git SHA,
/// an explicit `LLMUX_BUILD_SHA`, or `unknown`.
pub const BUILD_SHA: &str = env!("LLMUX_BUILD_SHA");
const BUILD_HEADER: HeaderName = HeaderName::from_static("x-llmux-build");
// Evaluated at compile time: a commit string that is not a valid header
// value fails the build instead of turning `/healthz` into a 500.
const BUILD_HEADER_VALUE: HeaderValue = HeaderValue::from_static(BUILD_SHA);
const DEPLOYMENT_HEADER: HeaderName = HeaderName::from_static("x-llmux-deployment");
const ATTEMPTS_HEADER: HeaderName = HeaderName::from_static("x-llmux-attempts");
const CONTEXT_OVERFLOW_HEADER: HeaderName = HeaderName::from_static("x-llmux-context-overflow");
const FREE_ONLY_HEADER: HeaderName = HeaderName::from_static("x-llmux-free-only");
const DROPPED_MESSAGES_HEADER: HeaderName = HeaderName::from_static("x-llmux-dropped-messages");
const MAX_MESSAGES_ERROR_BYTES: usize = 16 * 1024 * 1024;
const ANTHROPIC_KEY_HEADER: HeaderName = HeaderName::from_static(provider::ANTHROPIC_KEY_HEADER);
const DEEPAI_KEY_HEADER: HeaderName = HeaderName::from_static(provider::DEEPAI_KEY_HEADER);

/// Credential sources of `[[budget_guards]]` credentials, by credential id.
type GuardAuth = std::collections::HashMap<Arc<str>, Arc<dyn CredentialSource>>;

struct Active {
    config: Arc<RuntimeConfig>,
    executor: Arc<Executor>,
    /// Auth for each budget guard's usage endpoint (its credential's key).
    guard_auth: GuardAuth,
    /// Character-filter counters; carried across a reload so a reload does
    /// not reset them.
    char_filter_metrics: Arc<char_filter::Metrics>,
}

struct AppState {
    active: arc_swap::ArcSwap<Active>,
    spool: SpoolStore,
    dashboard: Option<dashboard::Dashboard>,
    config_path: Option<std::path::PathBuf>,
    reload_lock: tokio::sync::Mutex<()>,
    catalog: Arc<catalog::Catalog>,
    /// Credit reservations that outlive executor rebuilds, so a reload with
    /// unchanged credit input cannot hand back a spent budget.
    credit_ledgers: Arc<llmux_core::CreditLedgers>,
    /// Wakes the budget-guard poller and the ledger clock after a reload so
    /// changed guards apply now.
    budget_wake: Arc<tokio::sync::Notify>,
    /// The one DeepAI Code version tracker: shared by the daily poller and
    /// by the adapter every build (startup or reload) installs, so an
    /// observed value reaches request headers without a second refresh.
    tracker: DeepAiCodeTracker,
    /// Wakes the free-catalog discovery loop after a reload: its own
    /// `Notify`, because one shared permit across several waiters can be
    /// consumed by the wrong loop and leave discovery asleep for good.
    free_catalog_wake: Arc<tokio::sync::Notify>,
    /// Wakes the leg state poll after a reload, apart from `budget_wake`:
    /// one reload's `notify_one` stores one permit, and with three workers
    /// on one `Notify` the leg poll could lose it and stay asleep — for
    /// good, when polling is disabled and the reload is its only wake-up.
    leg_state_wake: Arc<tokio::sync::Notify>,
}

/// The free-limit ledger's clock: every minute, and right after a reload,
/// each ledger whose reset instant has passed starts a new window (usage
/// back to zero). Parks themselves are timed to those instants and lapse on
/// their own; a balance-402 park lapses after `ledger_recheck`. With no
/// ledgers in the state file the loop only waits for the reload wake-up.
mod ledger {
    use super::AppState;
    use std::{sync::Arc, time::Duration};

    /// Runs the ledger clock until the app state is dropped. Each tick
    /// advances every ledger to now; a reload wakes it at once so ledgers
    /// added by the new state file are kept from the start.
    pub(crate) fn spawn(state: std::sync::Weak<AppState>) {
        tokio::spawn(async move {
            let wake = match state.upgrade() {
                Some(app) => Arc::clone(&app.budget_wake),
                None => return,
            };
            loop {
                let reset = state
                    .upgrade()
                    .map(|app| {
                        app.active
                            .load_full()
                            .executor
                            .ledger_tick(std::time::SystemTime::now())
                    })
                    .unwrap_or(0);
                if reset > 0 {
                    eprintln!("llmux-server: free ledger windows reset count={reset}");
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                    () = wake.notified() => {}
                }
            }
        });
    }
}

/// Feed the DeepAI Code client-version tracker reads. Both values are
/// unset until an operator names a public source; the tracker then reads
/// the public release feed instead (see [`deepai_code_tracker`]). Never a
/// model endpoint.
pub struct DeepAiCodeFeed {
    pub url: Option<String>,
    pub field_path: Option<String>,
}

impl DeepAiCodeFeed {
    fn non_empty(name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    pub fn from_env() -> Self {
        Self {
            url: Self::non_empty("LLMUX_DEEPAI_CODE_FEED_URL"),
            field_path: Self::non_empty("LLMUX_DEEPAI_CODE_FEED_FIELD"),
        }
    }
}

/// Where the tracker keeps its last observed value. Beside the request log
/// when one is configured, so the two travel together.
fn deepai_code_state_path(config: &RuntimeConfig) -> std::path::PathBuf {
    // The config's directory first; the environment still places the file
    // when the config does not, so a deployment that cannot carry a config
    // field keeps its path.
    let dir = config.server.client_version_state_dir.clone().or_else(|| {
        std::env::var_os("LLMUX_CLIENT_VERSION_STATE_DIR").map(std::path::PathBuf::from)
    });
    dir.unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("deepai_code.json")
}

type DeepAiCodeTracker = Arc<llmux_providers::version_tracker::FileClientVersionTracker>;

/// The DeepAI Code tracker reads the public release feed (electron-updater's
/// `latest-mac.yml`): it names the app version, and a new version's bundle
/// carries the lane. No credential, no model call, nothing hard-coded. A
/// JSON feed named in the environment (`DeepAiCodeFeed`) takes the place of
/// the release feed. Other providers have the same interface
/// (`VersionSource`) with no source wired.
fn deepai_code_tracker(config: &RuntimeConfig, feed: DeepAiCodeFeed) -> DeepAiCodeTracker {
    let source = match feed {
        // The environment names no complete feed: the release feed.
        DeepAiCodeFeed {
            url: Some(url),
            field_path: Some(field_path),
        } => llmux_providers::version_tracker::VersionSource::Feed {
            url: Some(url),
            field_path: Some(field_path),
        },
        _ => llmux_providers::version_tracker::VersionSource::Lane {
            feed: provider::DEEPAI_CODE_RELEASE_FEED.into(),
        },
    };
    Arc::new(
        llmux_providers::version_tracker::FileClientVersionTracker::new(
            provider::DEEPAI_CODE_LANE_HEADER,
            deepai_code_state_path(config),
            source,
        ),
    )
}

fn provider_registry(
    devin: DevinAcpConfig,
    acp_agents: &std::collections::HashMap<Arc<str>, AcpAgentSpec>,
    deepai_code_tracker: DeepAiCodeTracker,
) -> ProviderRegistry {
    let mut registry = ProviderRegistry::default();
    llmux_providers::register_static_adapters(&mut registry);
    registry.register(Arc::new(OpenAiCompat::with_version_tracker(
        provider::DEEPAI_CODE,
        deepai_code_tracker,
    )));
    registry.register(Arc::new(DevinAcp::new(devin)));
    registry.register(Arc::new(AcpAgent::new(acp_agents.clone())));
    registry
}

fn static_sources(
    config: &mut RuntimeConfig,
) -> Result<std::collections::HashMap<Arc<str>, Arc<dyn CredentialSource>>, llmux_types::BuildError>
{
    std::mem::take(&mut config.api_keys)
        .into_iter()
        .map(|(id, ApiKey { provider, key })| {
            let source = match provider.0.as_ref() {
                provider::ANTHROPIC => StaticKey::header(ANTHROPIC_KEY_HEADER, &key)?,
                provider::DEEPAI => StaticKey::header(DEEPAI_KEY_HEADER, &key)?,
                provider::DEEPAI_CODE => StaticKey::header(DEEPAI_KEY_HEADER, &key)?,
                _ => StaticKey::bearer(&key)?,
            };
            Ok((id, Arc::new(source) as Arc<dyn CredentialSource>))
        })
        .collect()
}

/// Wraps a dynamic credential's start so a refused remote sign-in degrades
/// that one credential instead of aborting the build. A credential the config
/// disables is never contacted; it signs in only when a request needs it,
/// which is the path an admin re-enable takes.
///
/// `identity` names the account from the config, so a source that loads
/// degraded still stands for the account its reload replaced: the rebuilt
/// executor carries that account's spent allowance instead of handing out a
/// fresh one when the sign-in lands.
async fn dynamic_source<F, Fut>(
    id: Arc<str>,
    disabled: &std::collections::HashSet<Arc<str>>,
    identity: AccountIdentity,
    starter: F,
) -> Result<Arc<dyn CredentialSource>, AuthError>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut:
        std::future::Future<Output = Result<Arc<dyn CredentialSource>, AuthError>> + Send + 'static,
{
    let start: Starter = Arc::new(move || Box::pin(starter()));
    if disabled.contains(&id) {
        let source: Arc<dyn CredentialSource> = Retrying::hold(id, start, Some(identity));
        return Ok(source);
    }
    let source: Arc<dyn CredentialSource> =
        Retrying::start(id, start, Some(identity), FIRST_RETRY).await?;
    Ok(source)
}

pub fn validate_startup(mut config: RuntimeConfig) -> Result<(), Box<dyn Error + Send + Sync>> {
    let registry = provider_registry(
        DevinAcpConfig::from_env(),
        &config.acp_agents,
        deepai_code_tracker(&config, DeepAiCodeFeed::from_env()),
    );
    let sources = static_sources(&mut config)?;
    let credentials = sources
        .keys()
        .chain(config.oauth.keys())
        .chain(config.nous.keys())
        .chain(config.dahl.keys())
        .chain(config.autoclaw.keys())
        .chain(config.acp_agents.keys())
        .cloned()
        .collect();
    Executor::validate(&config, &registry, &credentials)?;
    Ok(())
}

pub async fn app(config: RuntimeConfig) -> Result<Router, Box<dyn Error + Send + Sync>> {
    app_with_path(config, None).await
}

pub async fn app_with_path(
    config: RuntimeConfig,
    config_path: Option<std::path::PathBuf>,
) -> Result<Router, Box<dyn Error + Send + Sync>> {
    app_with(config, config_path, DevinAcpConfig::from_env()).await
}

/// Same as [`app`], with an explicit Devin CLI config. Tests use this so they
/// never read process environment or a real `devin` binary.
pub async fn app_with_devin(
    config: RuntimeConfig,
    devin: DevinAcpConfig,
) -> Result<Router, Box<dyn Error + Send + Sync>> {
    app_with(config, None, devin).await
}

async fn app_with(
    config: RuntimeConfig,
    config_path: Option<std::path::PathBuf>,
    devin: DevinAcpConfig,
) -> Result<Router, Box<dyn Error + Send + Sync>> {
    // One tracker instance serves both the daily poller and the adapter
    // that stamps the lane header: two instances over one state file leave
    // the adapter on a stale value until its own refresh.
    let tracker = deepai_code_tracker(&config, DeepAiCodeFeed::from_env());
    let (router, state) = app_with_state(config, config_path, devin, Some(tracker.clone())).await?;
    // Always running, so guards added later by `/admin/reload` are polled
    // too; with no guards configured it only waits for the reload wake-up.
    budget_guard::spawn(
        Arc::downgrade(&state),
        Arc::new(budget_guard::HttpUsageSource::new()),
    );
    ledger::spawn(Arc::downgrade(&state));
    leg_state_poll::spawn(Arc::downgrade(&state));
    free_catalog::spawn(Arc::downgrade(&state));
    version_tracker::spawn(tracker);
    Ok(router)
}

/// Re-reads the DeepAI Code lane version once a day so a released app
/// update is followed without anyone editing configuration. An unconfigured
/// feed makes the loop idle; a failed read is reported and the last known
/// value stays in use. Never a model call.
mod version_tracker {
    use super::DeepAiCodeTracker;
    use llmux_types::{ClientVersionTracker, TrackerError};

    /// One poll: refresh from the feed when configured, then pick up a state
    /// file another process (a scheduled job) replaced. Returns the lines to
    /// log, if any.
    pub(super) async fn tick(tracker: &DeepAiCodeTracker) -> Vec<String> {
        // The daily poll runs outside any request deadline, so a feed or
        // bundle that never answers must not hold the poller forever. The
        // release bundle is fetched only when the app version changed (see
        // `refresh_lane`); otherwise the poll is one small GET. An
        // unconfigured source answers `Unconfigured` at once, so the poll
        // is quiet and nothing is read.
        const FEED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
        let refreshed = match tokio::time::timeout(FEED_TIMEOUT, tracker.refresh()).await {
            Ok(result) => result,
            Err(_) => Err(TrackerError::Unavailable),
        };
        let mut lines = match refreshed {
            Ok(Some(value)) => vec![format!(
                "llmux-server: deepai_code lane version {value} observed"
            )],
            Ok(None) => Vec::new(),
            Err(TrackerError::Unavailable) => vec![
                "llmux-server: deepai_code lane version source unreadable; keeping the last known value"
                    .to_owned(),
            ],
            Err(TrackerError::Unconfigured) => Vec::new(),
        };
        tracker.reload();
        // A release that changed the proof helper is reported before any 426
        // names it: the helper produces the proof, so its change is the
        // earliest sign the proof algorithm moved.
        if let Some((previous, current)) = tracker.take_helper_change() {
            lines.push(format!(
                "llmux-server: ALERT deepai_code proof helper changed ({previous} -> {current}); the proof algorithm may have moved, expect 426 if the check-in is not updated"
            ));
        }
        lines
    }

    pub(super) fn spawn(tracker: DeepAiCodeTracker) {
        tokio::spawn(async move {
            loop {
                for line in tick(&tracker).await {
                    eprintln!("{line}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::tick;
        use llmux_providers::version_tracker::{FeedSpec, FileClientVersionTracker, VersionSource};
        use llmux_types::ClientVersionTracker as _;

        fn tracker(path: std::path::PathBuf, feed: FeedSpec) -> super::DeepAiCodeTracker {
            std::sync::Arc::new(FileClientVersionTracker::new(
                llmux_types::provider::DEEPAI_CODE_LANE_HEADER,
                path,
                VersionSource::from(feed),
            ))
        }

        fn lane_tracker(
            path: std::path::PathBuf,
            feed: impl Into<String>,
        ) -> super::DeepAiCodeTracker {
            std::sync::Arc::new(FileClientVersionTracker::new(
                llmux_types::provider::DEEPAI_CODE_LANE_HEADER,
                path,
                VersionSource::Lane { feed: feed.into() },
            ))
        }

        #[tokio::test]
        async fn an_unconfigured_feed_polls_quietly() {
            let dir = tempfile::tempdir().unwrap();
            let tracker = tracker(dir.path().join("v.json"), FeedSpec::default());
            assert_eq!(tick(&tracker).await, Vec::<String>::new());
            assert_eq!(tracker.current(), None);
        }

        #[tokio::test]
        async fn an_unreadable_feed_is_reported_and_the_last_value_kept() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("v.json");
            let tracker = tracker(
                path.clone(),
                FeedSpec {
                    url: Some("http://127.0.0.1:9/feed".into()),
                    field_path: Some("lane".into()),
                },
            );
            // A value an earlier run left behind is still what is sent.
            FileClientVersionTracker::persist_for_test(&path, "8");
            tracker.reload();
            assert_eq!(
                tick(&tracker).await,
                vec![
                    "llmux-server: deepai_code lane version source unreadable; keeping the last known value"
                ]
            );
            assert_eq!(tracker.current().as_deref(), Some("8"));
        }

        #[tokio::test]
        async fn a_feed_value_is_observed_and_reported() {
            let server = llmux_testkit::TestServer::start(axum::Router::new().route(
                "/feed",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"lane": "9"})) }),
            ))
            .await
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let tracker = tracker(
                dir.path().join("v.json"),
                FeedSpec {
                    url: Some(format!("{}/feed", server.url())),
                    field_path: Some("lane".into()),
                },
            );
            assert_eq!(
                tick(&tracker).await,
                vec!["llmux-server: deepai_code lane version 9 observed"]
            );
            assert_eq!(tracker.current().as_deref(), Some("9"));
        }

        #[tokio::test]
        async fn an_unreadable_release_feed_is_reported_and_the_last_value_kept() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("v.json");
            let tracker = lane_tracker(path.clone(), "http://127.0.0.1:9/latest-mac.yml");
            // A value an earlier run left behind is still what is sent.
            FileClientVersionTracker::persist_for_test(&path, "8");
            tracker.reload();
            assert_eq!(
                tick(&tracker).await,
                vec![
                    "llmux-server: deepai_code lane version source unreadable; keeping the last known value"
                ]
            );
            assert_eq!(tracker.current().as_deref(), Some("8"));
        }

        #[tokio::test]
        async fn a_new_release_lane_is_observed_and_reported() {
            use axum::response::IntoResponse;
            let server = llmux_testkit::TestServer::start(
                axum::Router::new()
                    .route(
                        "/latest-mac.yml",
                        axum::routing::get(|| async {
                            (
                                [(axum::http::header::CONTENT_TYPE, "text/yaml")],
                                "version: 0.3.56\nfiles:\n  - url: DeepAI-Code-0.3.56.dmg\n",
                            )
                                .into_response()
                        }),
                    )
                    .route(
                        "/DeepAI-Code-0.3.56.dmg",
                        axum::routing::get(|| async {
                            axum::body::Bytes::from(
                                llmux_providers::release_bundle::fixture::release_zip_named(
                                    "9", None,
                                ),
                            )
                        }),
                    ),
            )
            .await
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let tracker = lane_tracker(
                dir.path().join("v.json"),
                format!("{}/latest-mac.yml", server.url()),
            );
            assert_eq!(
                tick(&tracker).await,
                vec!["llmux-server: deepai_code lane version 9 observed"]
            );
            assert_eq!(tracker.current().as_deref(), Some("9"));
        }

        /// A release that changed the proof helper is an ALERT line from the
        /// daily poll, ahead of any 426. The lane line is still there.
        #[tokio::test]
        async fn a_changed_proof_helper_is_reported_as_an_alert() {
            use axum::response::IntoResponse;
            let server = llmux_testkit::TestServer::start(
                axum::Router::new()
                    .route(
                        "/latest-mac.yml",
                        axum::routing::get(|| async {
                            (
                                [(axum::http::header::CONTENT_TYPE, "text/yaml")],
                                "version: 0.3.57\nfiles:\n  - url: DeepAI-Code-0.3.57.dmg\n",
                            )
                                .into_response()
                        }),
                    )
                    .route(
                        "/DeepAI-Code-0.3.57.dmg",
                        axum::routing::get(|| async {
                            axum::body::Bytes::from(
                                llmux_providers::release_bundle::fixture::release_zip_named(
                                    "9",
                                    Some(b"PROOF-HELPER-V2"),
                                ),
                            )
                        }),
                    ),
            )
            .await
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("v.json");
            // The previous release's helper hash, as an earlier read left it.
            let previous = sha256_hex(b"PROOF-HELPER-V1");
            FileClientVersionTracker::persist_with_helper_for_test(
                &path,
                "9",
                "dmg 0.3.56",
                &previous,
            );
            let tracker = lane_tracker(path, format!("{}/latest-mac.yml", server.url()));
            let lines = tick(&tracker).await;
            let current = sha256_hex(b"PROOF-HELPER-V2");
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(
                lines[0],
                "llmux-server: deepai_code lane version 9 observed"
            );
            assert_eq!(
                lines[1],
                format!(
                    "llmux-server: ALERT deepai_code proof helper changed ({previous} -> {current}); the proof algorithm may have moved, expect 426 if the check-in is not updated"
                )
            );
            // The next poll sees the same release and has nothing new: the
            // alert was for the transition, not for every poll after it.
            let second = tick(&tracker).await;
            assert_eq!(
                second,
                vec!["llmux-server: deepai_code lane version 9 observed"],
                "{second:?}"
            );
            let third = tick(&tracker).await;
            assert_eq!(
                third,
                vec!["llmux-server: deepai_code lane version 9 observed"],
                "{third:?}"
            );
        }

        fn sha256_hex(bytes: &[u8]) -> String {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(bytes);
            let mut out = String::with_capacity(digest.len() * 2);
            for byte in digest {
                out.push_str(&format!("{byte:02x}"));
            }
            out
        }
    }
}

/// The runtime leg state file, re-read while running (work order
/// 4898150f item 3a). The file is the server's own state, apart from the
/// TOML config: a park, a recovery or a billing correction written by
/// discovery reaches routing within one poll, with no reload and no
/// redeploy. Only what the file may set without a rebuild is applied (see
/// [`llmux_core::Executor::sync_leg_state`]); a ledger row still needs a
/// reload. A malformed file changes nothing and is reported once, so a
/// half-written file never un-parks a leg.
mod leg_state_poll {
    use super::AppState;
    use llmux_types::LegStateFile;
    use std::{path::Path, sync::Arc};

    /// Read the file and apply it to the running routes. The file is a few
    /// hundred bytes, so it is parsed on every poll rather than fingerprinted
    /// by size and mtime, which miss a same-length write within one clock
    /// tick. `Err` is a malformed or unreadable file: nothing is applied.
    /// A missing file is an empty state and does recover legs.
    pub(crate) fn poll(executor: &llmux_core::Executor, path: &Path) -> Result<usize, String> {
        let (file, unknown) = LegStateFile::read_strict(path)?;
        for warning in super::leg_state_warnings(path, &unknown) {
            eprintln!("llmux-server: {warning}");
        }
        Ok(executor.sync_leg_state(&file))
    }

    /// Runs until the app state is dropped. The period is
    /// `server.leg_state_poll_interval`; when polling is disabled the loop
    /// only waits for the reload wake-up, so the file is still read at start
    /// and on `/admin/reload`.
    pub(crate) fn spawn(state: std::sync::Weak<AppState>) {
        tokio::spawn(async move {
            let Some(app) = state.upgrade() else { return };
            let wake = Arc::clone(&app.leg_state_wake);
            drop(app);
            loop {
                let Some(app) = state.upgrade() else { return };
                let period = app.active.load().config.server.leg_state_poll_interval;
                drop(app);
                match period {
                    Some(period) => {
                        tokio::select! {
                            () = tokio::time::sleep(period) => {}
                            () = wake.notified() => {}
                        }
                    }
                    None => wake.notified().await,
                }
                // The executor and the file are taken together after the
                // wait, at poll time, from the one active generation: a
                // reload during the wait replaced the executor and may have
                // repointed `server.leg_state_path`, and a poll of the
                // generation before the wait changes no routing. Taking the
                // path from the config the executor came from keeps a poll
                // from applying an old file to new routes. The binary always
                // records its config path; an embedded use has no path and
                // reads the configured file, as startup does.
                let (executor, path) = match state.upgrade() {
                    Some(app) => {
                        let active = app.active.load();
                        let path =
                            super::leg_state_path(&active.config, app.config_path.as_deref());
                        (Arc::clone(&active.executor), path)
                    }
                    None => return,
                };
                match poll(&executor, &path) {
                    Ok(0) => {}
                    Ok(changed) => {
                        eprintln!("llmux-server: leg state file applied legs_changed={changed}");
                    }
                    Err(err) => eprintln!("llmux-server: leg state file not applied: {err}"),
                }
            }
        });
    }
}

async fn app_with_state(
    config: RuntimeConfig,
    config_path: Option<std::path::PathBuf>,
    devin: DevinAcpConfig,
    tracker: Option<DeepAiCodeTracker>,
) -> Result<(Router, Arc<AppState>), Box<dyn Error + Send + Sync>> {
    let tracker =
        tracker.unwrap_or_else(|| deepai_code_tracker(&config, DeepAiCodeFeed::from_env()));
    let catalog = Arc::new(catalog::Catalog::new(devin.clone()));
    let spool = SpoolStore::open(
        &config.server.request_body_spool_dir,
        config.server.request_body_spool_budget_bytes,
    )?;
    let credit_ledgers = Arc::new(llmux_core::CreditLedgers::new());
    let leg_state_path = leg_state_path(&config, config_path.as_deref());
    // The gateway writes a runtime park row to the file it reads when the
    // config file's directory names it (the binary always passes its config
    // path). Embedded uses that name no config file write only to a
    // configured `server.leg_state_path`, never into the working directory.
    let leg_state_write_path = config_path.as_ref().map_or_else(
        || config.server.leg_state_path.clone(),
        |_| Some(leg_state_path.clone()),
    );
    let (leg_state, unknown_keys) = LegStateFile::read_strict(&leg_state_path)
        .map_err(|err| format!("leg state file: {err}"))?;
    for warning in leg_state_warnings(&leg_state_path, &unknown_keys) {
        eprintln!("llmux-server: {warning}");
    }
    let (config, executor, guard_auth) = build(
        config,
        devin,
        catalog.live(),
        &credit_ledgers,
        leg_state,
        tracker.clone(),
        leg_state_write_path,
    )
    .await?;
    let dashboard = config
        .server
        .dashboard_key
        .is_some()
        .then(dashboard::Dashboard::new);
    budget_guard::close_allowance_guards(&config, &executor);
    let state = Arc::new(AppState {
        active: arc_swap::ArcSwap::from_pointee(Active {
            config,
            executor: Arc::new(executor),
            guard_auth,
            char_filter_metrics: Arc::default(),
        }),
        spool,
        dashboard,
        config_path,
        reload_lock: tokio::sync::Mutex::new(()),
        catalog,
        credit_ledgers,
        budget_wake: Arc::default(),
        tracker,
        leg_state_wake: Arc::default(),
        free_catalog_wake: Arc::default(),
    });
    let mut router = Router::new()
        // The body stays exactly `ok` for deploy, guard, alert and probe; the
        // header lets a deploy check compare the running commit to main.
        .route(
            "/healthz",
            get(|| async { ([(BUILD_HEADER, BUILD_HEADER_VALUE)], "ok") }),
        )
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/messages", post(messages))
        .route("/v1/responses", post(responses));
    if state.dashboard.is_some() {
        router = router.merge(dashboard::routes()).merge(admin::routes());
    }
    let router = router.with_state(Arc::clone(&state));
    Ok((router, state))
}

/// `leg_state_write_path` is the file the gateway writes a runtime park row
/// to: the resolved leg state file when the build knows the config file's
/// directory, or a configured `server.leg_state_path`. It does not have to
/// exist yet: the first spent-balance 402 creates it.
async fn build(
    mut config: RuntimeConfig,
    devin: DevinAcpConfig,
    live: Arc<LiveModels>,
    credit_ledgers: &llmux_core::CreditLedgers,
    leg_state: LegStateFile,
    tracker: DeepAiCodeTracker,
    leg_state_write_path: Option<std::path::PathBuf>,
) -> Result<(Arc<RuntimeConfig>, Executor, GuardAuth), Box<dyn Error + Send + Sync>> {
    let registry = provider_registry(devin, &config.acp_agents, tracker);
    // Free legs without a stated allowance rank below stated free legs for
    // free-only traffic; the list is logged at every load and reload so the
    // operator can see which legs need a cap or lose the `free` mark.
    if !config.free_allowance_unknown.is_empty() {
        let legs: Vec<&str> = config
            .free_allowance_unknown
            .iter()
            .map(|id| id.as_ref())
            .collect();
        eprintln!(
            "llmux-server: {} free leg(s) without a known allowance rank below stated free legs for free-only traffic: {}",
            legs.len(),
            legs.join(", ")
        );
    }
    let mut sources = static_sources(&mut config)?;
    // Validate before starting OAuth sources: a rejected build must not
    // rotate refresh tokens the running gateway still relies on.
    Executor::validate(
        &config,
        &registry,
        &sources
            .keys()
            .chain(config.oauth.keys())
            .chain(config.nous.keys())
            .chain(config.dahl.keys())
            .chain(config.autoclaw.keys())
            .chain(config.acp_agents.keys())
            .cloned()
            .collect(),
    )?;
    // Open the request log before starting credential sources: their first
    // refresh can rotate tokens, so every fallible build step must finish
    // before they start.
    let request_log = config
        .server
        .request_log
        .as_deref()
        .map(|path| RequestLog::open_with_traffic_classes(path, traffic_class_map(&config.server)))
        .transpose()
        .map_err(InitError::RequestLog)?;
    for (id, credential) in std::mem::take(&mut config.oauth) {
        // A tripped owned subscription starts disabled and must not be asked
        // for a token: its refresh may be revoked, and a failed start would
        // take the whole gateway down with it.
        if config
            .subscription_guards
            .get(&id)
            .is_some_and(|guard| guard.tripped())
        {
            sources.insert(id, Arc::new(NoAuthSource));
            continue;
        }
        let mut oauth = OAuthConfig::new(
            credential.token_url,
            credential.client_id,
            credential.refresh_token.to_string(),
        );
        oauth.client_secret = credential.client_secret.map(|secret| secret.to_string());
        oauth.scopes = credential.scopes;
        if let Some(resource) = credential.resource {
            oauth.extra_params.push(("resource".into(), resource));
        }
        if let Some(token_field) = credential.token_field {
            oauth.token_field = token_field;
        }
        oauth.refresh_token_path = credential.refresh_token_path;
        oauth.refresh_skew = credential.refresh_skew;
        oauth.request_timeout = credential.request_timeout;
        let identity = oauth.account_identity();
        sources.insert(
            id.clone(),
            dynamic_source(id, &config.credential_disabled, identity, move || {
                let oauth = oauth.clone();
                async move {
                    Ok(Arc::new(OAuthCredentialSource::start(oauth).await?)
                        as Arc<dyn CredentialSource>)
                }
            })
            .await?,
        );
    }
    for (id, credential) in std::mem::take(&mut config.nous) {
        let mut nous = NousPortalConfig::new(credential.state_path);
        nous.refresh_skew = credential.refresh_skew;
        nous.request_timeout = credential.request_timeout;
        let identity = nous.account_identity();
        sources.insert(
            id.clone(),
            dynamic_source(id, &config.credential_disabled, identity, move || {
                let nous = nous.clone();
                async move {
                    Ok(Arc::new(NousPortalSource::start(nous).await?) as Arc<dyn CredentialSource>)
                }
            })
            .await?,
        );
    }
    for (id, credential) in std::mem::take(&mut config.dahl) {
        let dahl = DahlConfig {
            base_url: credential.base_url,
            fingerprint: credential.fingerprint,
            state_path: credential.state_path,
            allocation_tokens: credential.allocation_tokens,
            allocate_entire_pool: credential.allocate_entire_pool,
            request_timeout: credential.request_timeout,
        };
        let identity = dahl.account_identity();
        sources.insert(
            id.clone(),
            dynamic_source(id, &config.credential_disabled, identity, move || {
                let dahl = dahl.clone();
                async move {
                    Ok(Arc::new(DahlCredentialSource::start(dahl).await?)
                        as Arc<dyn CredentialSource>)
                }
            })
            .await?,
        );
    }
    for (id, credential) in std::mem::take(&mut config.autoclaw) {
        let mut autoclaw = AutoClawPortalConfig::new(
            credential.state_path,
            credential.app_id.to_string(),
            credential.app_key.to_string(),
        );
        autoclaw.refresh_skew = credential.refresh_skew;
        autoclaw.request_timeout = credential.request_timeout;
        let identity = autoclaw.account_identity();
        sources.insert(
            id.clone(),
            dynamic_source(id, &config.credential_disabled, identity, move || {
                let autoclaw = autoclaw.clone();
                async move {
                    Ok(Arc::new(AutoClawPortalSource::start(autoclaw).await?)
                        as Arc<dyn CredentialSource>)
                }
            })
            .await?,
        );
    }
    // acp_agent credentials name a local child process, not remote auth; the
    // executor still requires a source per referenced credential id.
    for id in config.acp_agents.keys() {
        sources.insert(id.clone(), Arc::new(NoAuthSource));
    }

    let guard_auth = config
        .budget_guards
        .iter()
        .filter_map(|guard| {
            let source = sources.get(&guard.credential)?;
            Some((guard.credential.clone(), Arc::clone(source)))
        })
        .collect();
    let config = Arc::new(config);
    let mut executor = Executor::with_leg_state(
        config.clone(),
        &registry,
        &sources,
        request_log,
        Some(credit_ledgers),
        Some(leg_state),
    )?;
    executor.set_devin_catalog(live);
    if let Some(path) = leg_state_write_path {
        executor.set_leg_state_path(path);
    }
    Ok((config, executor, guard_auth))
}

/// Where the runtime leg state file is read from: `server.leg_state_path`
/// when set, otherwise `llmux-leg-state.toml` next to the config file.
/// With neither, the process working directory holds the file.
pub(crate) fn leg_state_path(
    config: &RuntimeConfig,
    config_path: Option<&std::path::Path>,
) -> std::path::PathBuf {
    config.leg_state_path(config_path)
}

/// One line per unknown key the leg state file carried, each naming the
/// file so an operator can find and remove the key. Reported once per
/// startup and once per reload; the file still loads (see
/// `LegStateFile::parse`).
pub(crate) fn leg_state_warnings(path: &std::path::Path, warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| format!("{}: {warning}", path.display()))
        .collect()
}

/// The explicit `x-llmux-free-only` request flag: absent and `false` are
/// off, `true` is on, anything else is `None` (a client error).
fn free_only_header(headers: &HeaderMap) -> Option<bool> {
    match headers.get(FREE_ONLY_HEADER) {
        None => Some(false),
        Some(value) if value == "true" => Some(true),
        Some(value) if value == "false" => Some(false),
        Some(_) => None,
    }
}

fn invalid_free_only_header() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "x-llmux-free-only must be true or false",
    )
}

/// Only the key's own policy opens owned-subscription legs, and an explicit
/// `x-llmux-free-only: true` closes them again: that header is the probe's
/// and sweep's promise not to spend, so no request header can open a
/// subscription and the opted-in key cannot spend one under the header.
fn owned_subscription_allowed(
    header_free_only: bool,
    key_policy: Option<&llmux_config::KeyPolicy>,
) -> bool {
    !header_free_only && key_policy.is_some_and(|p| p.owned_subscription)
}

fn billed_allowed(
    config: &RuntimeConfig,
    key_policy: Option<&llmux_config::KeyPolicy>,
    model: &str,
    header_free_only: bool,
) -> bool {
    !header_free_only
        && key_policy.is_some_and(|p| p.billed_allow.iter().any(|id| id == model))
        && config.model_names.get(model).is_some_and(|&index| {
            config
                .deployment_candidates(index)
                .any(|idx| config.deployments[idx.0 as usize].billing.spends_money())
        })
}

async fn models(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let active = state.active.load();
    // Bearer-only identity, same extraction as `authorized`.
    let Some(client_key) = matched_key(
        &headers,
        &active.config.server.client_keys,
        InboundFormat::OpenAiChat,
    ) else {
        return unauthorized();
    };
    let live = if catalog::has_devin(&active.config) {
        let kick = state.catalog.kick();
        if kick.inflight && state.catalog.loaded().is_none() {
            state.catalog.wait_for(kick.target).await;
        }
        state.catalog.loaded()
    } else {
        None
    };
    let ids = catalog::listed_ids(&active.config, live.as_deref());
    let deny = &active.config.server.deny;
    let key_policy = active
        .config
        .server
        .key_policies
        .get(client_key.index)
        .and_then(Option::as_ref);
    let Some(header_free_only) = free_only_header(&headers) else {
        return invalid_free_only_header();
    };
    let free_only = header_free_only || key_policy.is_some_and(|p| p.free_only);
    // A usable free leg is a non-fallback deployment marked free (or owned
    // subscription capacity the key opted into) that could admit an OpenAI
    // chat request right now. Quota, cooldown, parking, expiry, and
    // stale-catalog state count because ci otherwise keeps buying models
    // whose every free leg can only return all_candidates_exhausted.
    let owned_subscription = owned_subscription_allowed(header_free_only, key_policy);
    // The periodic sweep is the only view that may reach a quarantined leg
    // (see `deployment_available_for`), so its listing must keep counting
    // that leg as usable: hiding the model from the sweep would leave the
    // leg quarantined with nothing left to produce the success that ends it.
    let probe = key_policy.is_some_and(|p| p.traffic_class == Some(TrafficClass::SyntheticProbe));
    let has_usable_free_leg = |id: &str| match active.config.model_names.get(id) {
        Some(&index) => active.config.deployment_candidates(index).any(|idx| {
            let dep = &active.config.deployments[idx.0 as usize];
            !dep.fallback
                && !is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
                && llmux_types::free_only_eligible(
                    dep.billing,
                    dep.balance_consuming,
                    owned_subscription,
                )
                && active.executor.free_account_qualifies(idx)
                && active.executor.deployment_available_for(
                    idx,
                    InboundFormat::OpenAiChat,
                    u64::from(MINIMAL_OPENAI_CHAT_COST),
                    probe,
                )
        }),
        None => false,
    };
    let data: Vec<_> = ids
        .into_iter()
        .filter(|&id| !policy::model_denied(deny, id))
        .filter(|&id| key_policy.is_none_or(|p| policy::allows_model(p, id)))
        .filter(|&id| {
            !free_only
                || billed_allowed(&active.config, key_policy, id, header_free_only)
                || has_usable_free_leg(id)
        })
        .map(|id| {
            // `free` only when the model has at least one non-fallback leg and
            // every non-fallback leg is marked free or included; a missing
            // marker is billed. Billed fallback legs never fire under the
            // probe's x-llmux-free-only requests, so they do not gate
            // sweeping, but a fallback-only model has no usable free leg and
            // must not be swept.
            let billing = match active.config.model_names.get(id) {
                Some(&index) => {
                    let mut saw_usable_free = false;
                    let mut all_free = true;
                    for idx in active.config.deployment_candidates(index) {
                        let dep = &active.config.deployments[idx.0 as usize];
                        if dep.fallback {
                            continue;
                        }
                        if is_restricted_opencode_free_route(
                            &dep.provider,
                            dep.billing,
                            &dep.base_url,
                        ) {
                            continue;
                        }
                        if dep.billing.eligible(true, false) {
                            saw_usable_free = true;
                        } else {
                            all_free = false;
                        }
                    }
                    if saw_usable_free && all_free {
                        "free"
                    } else {
                        "billed"
                    }
                }
                _ => "billed",
            };
            let mut entry = json!({"id": id, "object": "model", "created": 0, "owned_by": "llmux2", "billing": billing});
            // `root` (OpenAI's base-model field) names the canonical model an
            // alias routes to, so clients can tell spellings of one route apart.
            if let Some(&index) = active.config.model_names.get(id) {
                entry["root"] = json!(active.config.models[index].name.as_ref());
            }
            entry
        })
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn chat(State(state): State<Arc<AppState>>, request: Request) -> Response {
    execute(state, request, InboundFormat::OpenAiChat).await
}

async fn responses(State(state): State<Arc<AppState>>, request: Request) -> Response {
    execute(state, request, InboundFormat::OpenAiResponses).await
}

async fn messages(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let response = execute(state, request, InboundFormat::AnthropicMessages).await;
    if response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let mut payload: Value = body::to_bytes(body, MAX_MESSAGES_ERROR_BYTES)
        .await
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok())
        .unwrap_or_default();
    if !payload["error"].is_object() {
        payload = json!({"error":{"message":"Gateway request failed"}});
    }
    payload["type"] = json!("error");
    payload["error"]["type"] = json!(match parts.status {
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::FORBIDDEN => "permission_error",
        StatusCode::NOT_FOUND => "not_found_error",
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        status if status.is_server_error() => "api_error",
        _ => "invalid_request_error",
    });
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Body::from(payload.to_string()))
}

async fn execute(state: Arc<AppState>, request: Request, format: InboundFormat) -> Response {
    let active = state.active.load();
    let Some(client_key) =
        matched_key(request.headers(), &active.config.server.client_keys, format)
    else {
        return unauthorized();
    };
    let catalog = catalog::has_devin(&active.config).then(|| Arc::clone(&state.catalog));
    let start = state.dashboard.as_ref().map(|_| std::time::Instant::now());
    let response =
        execute_authorized(&active, &state.spool, request, format, client_key, catalog).await;
    if let (Some(dashboard), Some(start)) = (&state.dashboard, start) {
        dashboard.record_response(response.status(), start.elapsed());
    }
    response
}

fn unauthorized() -> Response {
    let mut response = error(
        StatusCode::UNAUTHORIZED,
        "invalid_api_key",
        "Invalid gateway API key",
    );
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

struct Ingress {
    store: SpoolStore,
    captured: body_spool::CapturedBody,
    body: Bytes,
}

fn capture_error(kind: body_spool::CaptureError) -> Response {
    match kind {
        body_spool::CaptureError::TooLarge => error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "Request body too large",
        ),
        body_spool::CaptureError::Read => error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Could not read request body",
        ),
        body_spool::CaptureError::BudgetExhausted => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "Request body storage capacity is temporarily exhausted",
        ),
        body_spool::CaptureError::Io => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Gateway could not store the request body",
        ),
    }
}

async fn execute_authorized(
    active: &Active,
    spool: &SpoolStore,
    request: Request,
    format: InboundFormat,
    client_key: MatchedKey,
    catalog: Option<Arc<catalog::Catalog>>,
) -> Response {
    let context_overflow = match request.headers().get(CONTEXT_OVERFLOW_HEADER) {
        None => None,
        Some(value) => match value.to_str().ok().and_then(ContextOverflow::from_name) {
            Some(policy) => Some(policy),
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "x-llmux-context-overflow must be `reject` or `middle-out`",
                );
            }
        },
    };
    let (parts, body) = request.into_parts();
    let captured = match body_spool::capture_body(
        body,
        spool.clone(),
        active.config.server.request_body_memory_bytes,
        active.config.server.max_request_bytes,
    )
    .await
    {
        Ok(captured) => captured,
        Err(error) => return capture_error(error),
    };
    let body = match captured.bytes().await {
        Ok(body) => body,
        Err(error) => return capture_error(error),
    };
    if let Some(catalog) = catalog {
        catalog.kick();
    }
    let end_user = match policy::resolve_end_user(&active.config.server, &parts.headers, &body) {
        Ok(id) => id,
        Err(err) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.message(),
            );
        }
    };
    let response = route_request(
        active,
        Ingress {
            store: spool.clone(),
            captured,
            body,
        },
        &parts.headers,
        format,
        context_overflow,
        end_user.clone(),
        client_key,
    )
    .await;
    policy::attach_end_user(response, end_user.as_deref())
}

async fn route_request(
    active: &Active,
    ingress: Ingress,
    headers: &HeaderMap,
    format: InboundFormat,
    context_overflow: Option<ContextOverflow>,
    end_user: Option<Arc<str>>,
    client_key: MatchedKey,
) -> Response {
    let Ingress {
        store,
        captured,
        body,
    } = ingress;
    let Ok(metadata) = RequestMetadata::parse(&body, format) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Expected a JSON object with a nonempty string model and optional boolean stream",
        );
    };
    let has_gateway_routing_fields = metadata.has_gateway_routing_fields;
    let request_stream = metadata.stream;
    let max_output_tokens = metadata.max_output_tokens;
    let prompt_bytes = metadata.prompt_bytes;
    if let Err(err) = policy::check_images(&body, &active.config.server) {
        return error(err.status(), err.code(), err.message());
    }
    if format == InboundFormat::OpenAiChat {
        if let Some(temperature) = metadata.temperature {
            match serde_json::from_str::<f64>(temperature.get()) {
                Ok(value) if (0.0..=2.0).contains(&value) => {}
                Ok(_) => return chat_bad_request("temperature: must be between 0 and 2"),
                Err(_) => return chat_bad_request("temperature: must be a number"),
            }
        }
    }

    let Some(header_free_only) = free_only_header(headers) else {
        return invalid_free_only_header();
    };
    let model: Arc<str> = Arc::from(metadata.model.as_ref());
    // The global deny list wins over everything — checked on the requested id
    // before any alias, canonical, or catch-all resolution, for every key.
    if policy::model_denied(&active.config.server.deny, &model) {
        return error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is denied by gateway policy",
        );
    }
    // A listed key may request only names its policy allows — checked on the
    // requested id before any alias, canonical, or catch-all resolution. A
    // free-only key never routes to a billed leg, header or not.
    let key_policy = active
        .config
        .server
        .key_policies
        .get(client_key.index)
        .and_then(Option::as_ref);
    let key_free_only = key_policy.is_some_and(|p| p.free_only);
    let free_only = header_free_only || key_free_only;
    let billed_allowed = billed_allowed(&active.config, key_policy, &model, header_free_only);
    let owned_subscription = owned_subscription_allowed(header_free_only, key_policy);
    // The accounting identity the log already records decides the routing
    // view too: a probe key may reach a quarantined leg, and no header or
    // body field can claim that class.
    let probe = key_policy.is_some_and(|p| p.traffic_class == Some(TrafficClass::SyntheticProbe));
    // Select the rule before routing, but do not create its metrics row yet:
    // a rejected or unknown model must not leave a permanent row. Structured
    // JSON output is data, not prose, so it bypasses the filter entirely.
    let char_filter_names = if metadata.structured_output {
        None
    } else {
        char_filter::select(&active.config.server.char_filters, &model, client_key.index)
    };
    if key_policy.is_some_and(|key_policy| !policy::allows_model(key_policy, &model)) {
        return error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Gateway key is not allowed to use this model",
        );
    }
    if active
        .config
        .model_names
        .get(model.as_ref())
        .and_then(|idx| active.config.model_allowed_keys.get(idx))
        .is_some_and(|keys| !authorized_for_format(headers, keys, format))
    {
        return error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Gateway key is not allowed to use this model",
        );
    }
    let request_id = RequestId(Arc::from(uuid::Uuid::new_v4().to_string()));
    let mut replay = match captured {
        body_spool::CapturedBody::Memory(_) => None,
        body_spool::CapturedBody::Spooled(spooled) => Some(spooled),
    };
    let upstream_body = if has_gateway_routing_fields {
        let Some(clean) = without_gateway_routing_fields(&body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Invalid JSON body",
            );
        };
        clean
    } else {
        body.clone()
    };
    if has_gateway_routing_fields && replay.is_some() {
        match body_spool::copy_to_spool(store.clone(), upstream_body.clone()).await {
            Ok(spooled) => replay = Some(spooled),
            Err(error) => return capture_error(error),
        }
    }
    let mut anthropic_headers = HeaderMap::new();
    if format == InboundFormat::AnthropicMessages {
        for name in ["anthropic-version", "anthropic-beta"] {
            for value in headers.get_all(name) {
                anthropic_headers.append(HeaderName::from_static(name), value.clone());
            }
        }
    }
    // The record describes the inbound request; a middle-out retry sends a
    // truncated body but must not shrink the logged image count.
    let image_count = policy::count_images(upstream_body.as_ref());
    drop(body);
    let inline_body = if replay.is_some() {
        drop(upstream_body);
        None
    } else {
        Some(upstream_body)
    };
    let request = |body: Bytes, prompt_bytes: u64| {
        let estimate = u32::try_from(prompt_bytes.div_ceil(4)).unwrap_or(u32::MAX);
        GatewayRequest {
            format,
            model: model.clone(),
            stream: request_stream,
            est_input_tokens: if format == InboundFormat::OpenAiChat {
                estimate.max(MINIMAL_OPENAI_CHAT_COST)
            } else {
                estimate
            },
            max_output_tokens,
            context_overflow,
            free_only,
            owned_subscription,
            probe,
            image_count,
            body,
            anthropic_headers: anthropic_headers.clone(),
            request_id: request_id.clone(),
            end_user: end_user.clone(),
            client_key: Some(client_key.fingerprint.clone()),
        }
    };

    // Outside the key's billed exceptions, a name without eligible free or
    // opted-in subscription capacity is unknown to a free-only key. A free
    // leg whose account is not confirmed to qualify lends no allowance, so a
    // model offered only by such legs is unknown too: 404, like a name with
    // no leg, rather than a retryable 429 for a model the catalog never
    // listed. Runtime parking still leaves the model offered, and the
    // executor answers a parked model.
    if key_free_only
        && !billed_allowed
        && !active.config.has_offered_leg_with_account(
            &model,
            SystemTime::now(),
            |id| active.executor.credential_admin_enabled(id),
            owned_subscription,
            |idx| active.executor.free_account_qualifies(idx),
        )
    {
        let error = GatewayError::UnknownModel;
        active
            .executor
            .record_refusal(&request(Bytes::new(), prompt_bytes), &error);
        return gateway_error(error);
    }

    let mut dropped = 0;
    let mut result = active
        .executor
        .execute_attributed_with_billing(
            request(inline_body.clone().unwrap_or_default(), prompt_bytes),
            replay.clone(),
            billed_allowed,
        )
        .await;
    if let Err(RoutedError {
        error:
            GatewayError::ContextLengthExceeded {
                limit,
                middle_out: true,
                ..
            },
        ..
    }) = result
    {
        let truncated = {
            let truncate_source = match &inline_body {
                Some(body) => body.clone(),
                None => match body_spool::read_spool_bytes(
                    replay.as_ref().expect("spooled body replay").clone(),
                )
                .await
                {
                    Ok(body) => body,
                    Err(error) => return capture_error(error),
                },
            };
            truncate_middle_for_format(
                &truncate_source,
                prompt_bytes,
                max_output_tokens,
                limit,
                format,
            )
        };
        if let Some(truncated) = truncated {
            dropped = truncated.dropped;
            let truncated_prompt_bytes = truncated.prompt_bytes;
            let truncated_source = truncated.body;
            drop(inline_body);
            let truncated_replay =
                if replay.is_some() {
                    let spooled =
                        match body_spool::copy_to_spool(store.clone(), truncated_source.clone())
                            .await
                        {
                            Ok(spooled) => spooled,
                            Err(error) => return capture_error(error),
                        };
                    drop(replay);
                    Some(spooled)
                } else {
                    None
                };
            let truncated_body = if truncated_replay.is_some() {
                drop(truncated_source);
                Bytes::new()
            } else {
                truncated_source
            };
            result = active
                .executor
                .execute_attributed_with_billing(
                    request(truncated_body, truncated_prompt_bytes),
                    truncated_replay,
                    billed_allowed,
                )
                .await;
        }
    }
    let routed = match result {
        Ok(routed) => routed,
        Err(RoutedError {
            error: GatewayError::UnknownModel,
            ..
        }) if format == InboundFormat::OpenAiChat && !free_only => {
            return chat_bad_request("Invalid model format");
        }
        Err(failure) => {
            let mut response = gateway_error(failure.error);
            if active.config.server.expose_routing_headers && failure.attempts > 0 {
                add_routing_headers(
                    &mut response,
                    failure.deployment.as_deref(),
                    failure.attempts,
                );
            }
            return response;
        }
    };
    let mut char_filter = char_filter_names.map(|names| {
        // A catch-all can serve arbitrary requested ids. Group those under
        // the catch-all itself so the metrics map stays bounded by config.
        let metrics_model: Arc<str> = if active.config.model_names.contains_key(model.as_ref()) {
            Arc::clone(&model)
        } else {
            Arc::from("*")
        };
        char_filter::CharFilter::new(
            &names,
            active
                .char_filter_metrics
                .row(&metrics_model, &client_key.fingerprint),
        )
    });
    let mut response = match routed.response {
        GatewayResponse::Complete { status, body, .. } => match char_filter.as_mut() {
            // Dropping the filter counts what the body lost. Off: the body
            // is passed on as it arrived.
            Some(filter) => {
                let filtered = filter
                    .filter_complete(std::str::from_utf8(&body).unwrap_or_default())
                    .map_or_else(|| body.clone(), Bytes::from);
                json_body(status, Body::from(filtered))
            }
            None => json_body(status, Body::from(body)),
        },
        GatewayResponse::Stream(events) => {
            let events: llmux_types::BoxStream<'_, Result<SseEvent, llmux_types::UpstreamError>> =
                match char_filter {
                    // The filter lives inside the stream: it is dropped, and so
                    // counts the request, when the stream ends or the client goes.
                    Some(mut filter) => Box::pin(
                        events.map(move |event| event.map(|event| filter.apply_event(event))),
                    ),
                    None => events,
                };
            let mut sequence_number = 0_u64;
            let stream = events.map(move |event| {
                let event = match event {
                    Ok(event) => {
                        if format == InboundFormat::OpenAiResponses {
                            sequence_number += 1;
                        }
                        let out = Event::default().data(event.data);
                        if let Some(name) = event.event {
                            out.event(name)
                        } else {
                            out
                        }
                    }
                    Err(_) if format == InboundFormat::OpenAiResponses => {
                        Event::default().event("error").data(
                            json!({
                                "type": "error",
                                "message": "Upstream stream ended unexpectedly",
                                "code": "stream_broken",
                                "param": null,
                                "sequence_number": sequence_number,
                            })
                            .to_string(),
                        )
                    }
                    Err(_) if format == InboundFormat::AnthropicMessages => Event::default()
                        .event("error")
                        .data(r#"{"type":"error","error":{"type":"api_error","message":"Upstream stream ended unexpectedly"}}"#),
                    Err(_) => Event::default().data(
                        r#"{"error":{"message":"Upstream stream ended unexpectedly","type":"upstream_error","param":null,"code":"stream_broken"}}"#,
                    ),
                };
                Ok::<_, Infallible>(event)
            });
            Sse::new(stream)
                .keep_alive(KeepAlive::default())
                .into_response()
        }
    };
    if dropped > 0 {
        response
            .headers_mut()
            .insert(DROPPED_MESSAGES_HEADER, HeaderValue::from(dropped));
    }
    if active.config.server.expose_routing_headers {
        add_routing_headers(&mut response, Some(&routed.deployment), routed.attempts);
    }
    response
}

fn add_routing_headers(response: &mut Response, deployment: Option<&str>, attempts: usize) {
    if let Some(value) = deployment.and_then(|id| HeaderValue::from_str(id).ok()) {
        response.headers_mut().insert(DEPLOYMENT_HEADER, value);
    }
    response
        .headers_mut()
        .insert(ATTEMPTS_HEADER, HeaderValue::from(attempts));
}

fn authorized_for_format(headers: &HeaderMap, keys: &[Arc<str>], format: InboundFormat) -> bool {
    matched_key(headers, keys, format).is_some()
}

/// Which configured client key a request presented: the index into
/// `server.client_keys` (for per-key policy) and the `key_` fingerprint that
/// attributes the request log without holding the secret.
struct MatchedKey {
    index: usize,
    fingerprint: Arc<str>,
}

/// Constant-time scan that also returns which key matched.
fn matched_key(
    headers: &HeaderMap,
    keys: &[Arc<str>],
    format: InboundFormat,
) -> Option<MatchedKey> {
    let presented: Vec<u8> = if format == InboundFormat::AnthropicMessages
        && !headers.contains_key(header::AUTHORIZATION)
    {
        let mut values = headers.get_all(ANTHROPIC_KEY_HEADER).iter();
        let first = values.next()?;
        if values.next().is_some() {
            return None;
        }
        first.as_bytes().to_vec()
    } else {
        let mut auth = headers.get_all(header::AUTHORIZATION).iter();
        let value = auth
            .next()
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.split_once(' '))?;
        if auth.next().is_some() || !value.0.eq_ignore_ascii_case("bearer") {
            return None;
        }
        value.1.trim_start_matches(' ').as_bytes().to_vec()
    };
    keys.iter()
        .position(|key| bool::from(key.as_bytes().ct_eq(&presented)))
        .map(|index| MatchedKey {
            index,
            fingerprint: key_fingerprint(keys, &keys[index]),
        })
}

fn traffic_class_map(
    server: &llmux_config::ServerConfig,
) -> std::collections::HashMap<Arc<str>, TrafficClass> {
    let mut seen = std::collections::HashSet::new();
    server
        .client_keys
        .iter()
        .enumerate()
        .filter_map(|(index, key)| {
            let fingerprint = key_fingerprint(&server.client_keys, key);
            // Duplicate key values authenticate as their first entry; later
            // copies must not overwrite that entry's accounting class.
            if !seen.insert(fingerprint.clone()) {
                return None;
            }
            let class = server
                .key_policies
                .get(index)
                .and_then(Option::as_ref)?
                .traffic_class?;
            Some((fingerprint, class))
        })
        .collect()
}

fn key_fingerprint(keys: &[Arc<str>], key: &Arc<str>) -> Arc<str> {
    // Pepper the fingerprint with a hash of the configured key set so
    // a log reader cannot confirm a guessed low-entropy key without
    // knowing every configured key. Keys are hashed sorted so a
    // reload that only reorders them keeps the same fingerprints.
    let mut ordered: Vec<&Arc<str>> = keys.iter().collect();
    ordered.sort();
    let mut pepper = Sha256::new();
    for configured in ordered {
        pepper.update(configured.as_bytes());
        pepper.update([0]);
    }
    let pepper = pepper.finalize();
    let mut hasher = Sha256::new();
    hasher.update(pepper);
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut fingerprint = String::from("key_");
    for byte in &digest[..8] {
        fingerprint.push_str(&format!("{byte:02x}"));
    }
    Arc::from(fingerprint)
}

fn without_gateway_routing_fields(body: &[u8]) -> Option<Bytes> {
    let mut fields: BTreeMap<String, &RawValue> = serde_json::from_slice(body).ok()?;
    for field in ["min_discount_percent", "zdr", "ranking"] {
        fields.remove(field);
    }
    serde_json::to_vec(&fields).ok().map(Bytes::from)
}

fn authorized(headers: &HeaderMap, keys: &[Arc<str>]) -> bool {
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let Some((scheme, value)) = auth
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
    else {
        return false;
    };
    if auth.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    matches_key(value.trim_start_matches(' ').as_bytes(), keys)
}

fn matches_key(value: &[u8], keys: &[Arc<str>]) -> bool {
    keys.iter()
        .fold(subtle::Choice::from(0), |matched, key| {
            matched | key.as_bytes().ct_eq(value)
        })
        .into()
}

fn gateway_error(err: GatewayError) -> Response {
    match err {
        GatewayError::UnknownModel => {
            error(StatusCode::NOT_FOUND, "model_not_found", "Unknown model")
        }
        GatewayError::UnsupportedStream => error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Model does not support streaming",
        ),
        GatewayError::InvalidRequest => error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Invalid or unsupported request body",
        ),
        GatewayError::ContextLengthExceeded {
            limit,
            prompt_tokens,
            max_output_tokens,
            ..
        } => {
            let output = max_output_tokens.unwrap_or(0);
            let needed = u64::from(prompt_tokens) + u64::from(output);
            error(
                StatusCode::BAD_REQUEST,
                "context_length_exceeded",
                &format!(
                    "This model's maximum context length is {limit} tokens. However, the request needs about {needed} tokens ({prompt_tokens} estimated in the prompt, {output} requested for the output). Reduce the prompt or the maximum output tokens."
                ),
            )
        }
        GatewayError::AllCandidatesExhausted { retry_after, .. } => rate_limited(retry_after),
        GatewayError::Client(UpstreamError::RateLimited { retry_after, .. }) => {
            rate_limited(retry_after)
        }
        GatewayError::Client(
            UpstreamError::BadRequest { status, body }
            | UpstreamError::ModelNotFound { status, body }
            | UpstreamError::ProviderRejected { status, body },
        ) => upstream_client_error(status, body),
        GatewayError::Client(UpstreamError::ContextLength) => error(
            StatusCode::BAD_REQUEST,
            "context_length_exceeded",
            "Request exceeds the upstream model's maximum context length",
        ),
        GatewayError::Client(UpstreamError::Timeout) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "upstream_timeout",
            "Upstream timed out",
        ),
        GatewayError::Client(_) => error(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "Upstream request failed",
        ),
        GatewayError::Internal => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Gateway could not prepare the request",
        ),
    }
}

fn rate_limited(wait: Option<Duration>) -> Response {
    let mut response = error(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_exceeded",
        "No upstream currently available",
    );
    if let Some(wait) = wait {
        let seconds = wait
            .as_secs()
            .saturating_add(u64::from(wait.subsec_nanos() > 0));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    response
}

fn upstream_client_error(status: StatusCode, body: Bytes) -> Response {
    let Ok(mut payload) = serde_json::from_slice::<Value>(&body) else {
        return error(
            status,
            "upstream_client_error",
            "Upstream rejected the request",
        );
    };
    let Some(details) = payload.get_mut("error").and_then(Value::as_object_mut) else {
        return error(
            status,
            "upstream_client_error",
            "Upstream rejected the request",
        );
    };
    let has_message = details.get("message").is_some_and(Value::is_string);
    let has_type = details.get("type").is_some_and(Value::is_string);
    if has_message && has_type && details.contains_key("param") && details.contains_key("code") {
        return json_body(status, Body::from(body));
    }
    if !has_message {
        details.insert("message".into(), json!("Upstream rejected the request"));
    }
    if !has_type {
        details.insert("type".into(), json!("invalid_request_error"));
    }
    details.entry("param").or_insert(Value::Null);
    details
        .entry("code")
        .or_insert_with(|| json!("upstream_client_error"));
    json_body(status, Body::from(payload.to_string()))
}

fn chat_bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{"message":message,"type":"invalid_request_error","code":"bad_request"}})),
    )
        .into_response()
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    let kind = match status {
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        StatusCode::UNAUTHORIZED => "authentication_error",
        status if status.is_server_error() => "server_error",
        _ => "invalid_request_error",
    };
    (
        status,
        Json(json!({
            "error": {"message": message, "type": kind, "param": null, "code": code}
        })),
    )
        .into_response()
}

fn json_body(status: StatusCode, body: Body) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Full};
    use hyper_util::{client::legacy::Client, rt::TokioExecutor};
    use llmux_testkit::TestServer;
    use std::fs;
    use tokio::time::timeout;

    #[tokio::test]
    async fn oversized_body_is_rejected_before_a_devin_catalog_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let client = dir.path().join("client");
        fs::write(&client, "client-key\n").unwrap();
        let binary = dir.path().join("devin");
        fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config = format!(
            r#"
[server]
client_keys = ["file:{}"]
max_request_bytes = 64

[[models]]
name = "retired"

[[models.deployments]]
id = "retired-devin"
auth = "none"
provider = "devin_acp"
billing = "free"
upstream_model = "swe-2-retired"
priority = 0
"#,
            client.display()
        );
        let (router, state) = app_with_state(
            RuntimeConfig::parse(&config).unwrap(),
            None,
            DevinAcpConfig {
                binary,
                home: dir.path().to_owned(),
                turn_timeout: Duration::from_secs(10),
            },
            None,
        )
        .await
        .unwrap();
        let server = TestServer::start(router).await.unwrap();
        let payload = json!({
            "model": "retired",
            "messages": [{"role": "user", "content": "Hello"}],
            "pad": "x".repeat(64)
        })
        .to_string();
        assert!(payload.len() > 64);
        let request = http::Request::post(format!("{}/v1/chat/completions", server.url()))
            .header(header::AUTHORIZATION, "Bearer client-key")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(payload)))
            .unwrap();

        let response = timeout(
            Duration::from_secs(5),
            Client::builder(TokioExecutor::new())
                .build_http()
                .request(request),
        )
        .await
        .expect("oversized request timed out")
        .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = timeout(Duration::from_secs(5), response.into_body().collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["error"]["message"], "Request body too large");
        assert_eq!(payload["error"]["code"], "invalid_request_error");
        assert!(
            !state.catalog.refresh_was_started(),
            "the size rejection must happen before a catalog refresh is scheduled"
        );
    }

    #[test]
    fn key_fingerprint_survives_key_reorder() {
        let keys: Vec<Arc<str>> = vec!["sk-alpha".into(), "sk-beta".into()];
        let mut reordered = keys.clone();
        reordered.reverse();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sk-beta"),
        );
        let before = matched_key(&headers, &keys, InboundFormat::OpenAiChat)
            .map(|matched| matched.fingerprint);
        let after = matched_key(&headers, &reordered, InboundFormat::OpenAiChat)
            .map(|matched| matched.fingerprint);
        assert_eq!(before, after);
    }

    /// `server.client_version_state_dir` places the tracker's state file:
    /// started with the directory set, the gateway reads the value that
    /// directory's file holds, not a file in the working directory.
    #[tokio::test]
    async fn a_configured_state_dir_places_the_tracker_state_and_enables_tracking() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("tracker");
        let key = dir.path().join("client-key");
        fs::write(&key, "client-key\n").unwrap();
        // The value an earlier run recorded in the configured directory.
        std::fs::create_dir_all(&state_dir).unwrap();
        llmux_providers::version_tracker::FileClientVersionTracker::persist_for_test(
            &state_dir.join("deepai_code.json"),
            "8",
        );
        let config_text = format!(
            r#"
[server]
client_keys = ["file:{}"]
listen = "127.0.0.1:8080"

[[models]]
name = "m"
[[models.deployments]]
id = "d"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "m"
"#,
            key.display()
        );
        let mut config = RuntimeConfig::parse(&config_text).expect("the config loads");
        config.server.client_version_state_dir = Some(state_dir.clone());
        let (_router, state) = app_with_state(
            config,
            None,
            DevinAcpConfig {
                binary: dir.path().join("devin"),
                home: dir.path().to_owned(),
                turn_timeout: Duration::from_secs(10),
            },
            None,
        )
        .await
        .unwrap();
        let tracker = state.tracker.clone();
        assert_eq!(
            tracker.state_path(),
            state_dir.join("deepai_code.json"),
            "the state file is the configured directory's"
        );
        assert_eq!(
            llmux_types::ClientVersionTracker::current(&*tracker).as_deref(),
            Some("8"),
            "the value the configured directory's file holds is the one sent"
        );
    }
}

#[cfg(test)]
mod build_commit;

#[cfg(test)]
mod build_commit_tests {
    use super::build_commit::{explicit_commit, explicit_commit_env, watch_target};
    use std::fs;

    #[test]
    fn explicit_commit_accepts_tokens_and_rejects_header_breaking_bytes() {
        assert_eq!(explicit_commit(None), Ok(None));
        assert_eq!(explicit_commit(Some("  ")), Ok(None));
        assert_eq!(
            explicit_commit(Some(" c46935d0e9c93be29a2a75adbaf0b4a9099c6deb\n")),
            Ok(Some("c46935d0e9c93be29a2a75adbaf0b4a9099c6deb".into()))
        );
        assert_eq!(
            explicit_commit(Some("v0.1.0-rc.1+c46935d")),
            Ok(Some("v0.1.0-rc.1+c46935d".into()))
        );
        // Colorized git output, inner whitespace, non-ASCII and oversized
        // values must fail the build rather than break /healthz.
        for bad in [
            "\u{1b}[33mc46935d\u{1b}[m",
            "c46935d dirty",
            "c46935d\u{7f}",
            "c46935dé",
            &"a".repeat(65),
        ] {
            assert!(explicit_commit(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_non_utf8_override_fails_the_build_instead_of_reading_as_unset() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        assert_eq!(explicit_commit_env(None), Ok(None));
        assert_eq!(
            explicit_commit_env(Some(OsStr::new("c46935d"))),
            Ok(Some("c46935d".into()))
        );
        // Environment values are bytes on Unix: an explicit override that is
        // not UTF-8 is still an explicit (invalid) value, never "not set".
        let error = explicit_commit_env(Some(OsStr::from_bytes(b"\xff\xfe")))
            .expect_err("a non-UTF-8 override must fail the build");
        assert!(error.contains("LLMUX_BUILD_SHA"), "{error}");
        assert!(error.contains("UTF-8"), "{error}");
    }

    #[test]
    fn watch_target_falls_back_to_the_nearest_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let heads = root.path().join("refs/heads");
        fs::create_dir_all(&heads).unwrap();
        // A packed-only branch in a nested namespace: neither the loose ref
        // nor `feat/` exists yet, so `refs/heads` is what the next commit
        // changes.
        let packed = heads.join("feat/build-sha");
        assert_eq!(watch_target(&packed), Some(heads.clone()));
        fs::create_dir_all(heads.join("feat")).unwrap();
        fs::write(&packed, "c46935d0e9c93be29a2a75adbaf0b4a9099c6deb\n").unwrap();
        assert_eq!(watch_target(&packed), Some(packed.clone()));
        // A relative path with no existing ancestor yields nothing to watch.
        assert_eq!(
            watch_target(std::path::Path::new("no-such-dir/no-such-ref")),
            None
        );
    }
}
