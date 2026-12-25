//! Priority routing, deployment limits, and HTTP execution.

pub mod budget_guard;
mod free_ledger;
mod limits;
mod machine;
mod request_log;
mod route;
mod stats;
mod trip;

#[cfg(test)]
mod tests;

use arc_swap::ArcSwap;
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use http_body_util::Full;
use hyper_util::{
    client::legacy::Client,
    rt::{TokioExecutor, TokioTimer},
};
use limits::{
    CreditLedger, DeploymentLimits, Gate, ObservedSlot, Permit, Resetless402, Window, WindowSource,
};
use llmux_config::{is_restricted_opencode_free_route, BudgetGuard, RuntimeConfig};
use llmux_types::{
    leg_state::{park_until, LegStateFile, ParkReason},
    provider, AccountIdentity, AuthMaterial, Billing, BuildError, CredentialSource, Deployment,
    DeploymentIdx, FreeQuotaLedger, GatewayRequest, GatewayResponse, InboundFormat, LegState,
    ProviderAdapter, ProviderKind, ProviderRegistry, QuotaSpec, SpooledBody, SseCommitment,
    SseEvent, Support, UpstreamError,
};
use machine::Outcome;
pub use request_log::RequestLog;
use request_log::RequestRecord;
use stats::{AttemptStats, SkipReason};
pub use stats::{CatchAllStats, DeploymentStats, FallbackStats};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
pub use trip::TripRecovery;

/// A rejected request body may be repaired and resent to the same deployment
/// at most this many times (one per removable field).
const MAX_REPAIRS: usize = 3;
use tokio::time::Instant;

#[derive(Debug, Error)]
pub enum InitError {
    #[error("no registered adapter for provider {0}")]
    UnknownProvider(Arc<str>),
    #[error("deployment has no credential source")]
    MissingCredential,
    #[error("cannot open request log: {0}")]
    RequestLog(std::io::Error),
    #[error("cannot read the leg state file: {0}")]
    LegState(String),
}

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("unknown model")]
    UnknownModel,
    #[error("model does not support streaming")]
    UnsupportedStream,
    #[error("invalid or unsupported request body")]
    InvalidRequest,
    #[error("request does not fit any deployment's context window")]
    ContextLengthExceeded {
        limit: u32,
        prompt_tokens: u32,
        max_output_tokens: Option<u32>,
        /// Whether the request or model opted into middle-out truncation.
        middle_out: bool,
    },
    #[error("all candidates are rate limited")]
    AllCandidatesExhausted {
        attempts: usize,
        retry_after: Option<Duration>,
    },
    #[error(transparent)]
    Client(UpstreamError),
    #[error("gateway configuration or adapter error")]
    Internal,
}

pub struct RoutedResponse {
    pub deployment: Arc<str>,
    pub attempts: usize,
    pub response: GatewayResponse,
    /// For a stream, settles the serving leg's spend ledger once the
    /// stream's usage is known. A complete response is settled before it
    /// leaves the route.
    pub settle: Option<limits::SettleHook>,
}

#[derive(Debug)]
pub struct RoutedError {
    pub deployment: Option<Arc<str>>,
    pub attempts: usize,
    pub error: GatewayError,
}

#[derive(Default)]
struct RouteTrace {
    last_attempted: Option<usize>,
    attempts: usize,
    /// Provider-side request id from the last attempt, for flag tracing.
    upstream_request_id: Option<Arc<str>>,
    /// Provider-native model id the adapter put on the latest upstream send.
    upstream_model: Option<Arc<str>>,
    /// Every upstream send, in send order — failover hides the losing legs
    /// from `last_attempted`, so they are kept here for the request record.
    legs: Vec<request_log::AttemptLeg>,
    /// Last upstream failure kind reached by a send, even when the terminal
    /// routing error hides it behind an aggregate kind.
    last_upstream_error_kind: Option<&'static str>,
    /// Why the adapter could not build the upstream request, when a send
    /// failed before anything went out. Collapsed into `internal` at the
    /// response surface; kept here so the log can tell a credential or
    /// conversion failure from a gateway bug.
    build_error: Option<&'static str>,
    current_leg_status: Option<u16>,
    resetless_402_generation: Option<u64>,
    candidates_total: Option<usize>,
    candidates_considered: usize,
    candidate_skip_reasons: BTreeMap<&'static str, u64>,
    candidate_retry_after: Option<Duration>,
}

impl RouteTrace {
    fn record_candidate_skip(&mut self, reason: &'static str) {
        *self.candidate_skip_reasons.entry(reason).or_insert(0) += 1;
    }
}

type HttpClient = llmux_types::HttpClient;

/// What a built attempt sends: the upstream request, the credential it
/// carries, and the sensitive header values on the wire. Both travel with
/// the request so the request log masks an error body with the secrets that
/// were actually sent: the credential's own material, and the sensitive
/// headers a deployment authenticates with when it has no credential
/// (`auth = "none"` with an `Authorization` header in `headers`).
struct BuiltRequest {
    upstream: Request<Bytes>,
    auth: AuthMaterial,
    /// The sensitive header values the adapter actually put on the wire.
    /// Read from the built request, not the config, so an adapter that adds
    /// or overwrites a header is still covered.
    sent_secrets: Vec<HeaderValue>,
}

/// The secrets an attempt put on the wire: its credential's material and
/// the sensitive header values of the built request. Kept with the attempt
/// so the request log redacts with what was sent, never a fresh read.
struct SentSecrets {
    auth: AuthMaterial,
    headers: Vec<HeaderValue>,
}

impl Default for SentSecrets {
    fn default() -> Self {
        Self {
            auth: AuthMaterial::None,
            headers: Vec::new(),
        }
    }
}

impl SentSecrets {
    /// The redaction list for text bound for the request log: each value
    /// whole and, for `<scheme> <token>`, as the bare token.
    fn secrets(&self) -> Vec<&str> {
        let mut secrets = request_log::auth_secrets(&self.auth);
        secrets.extend(request_log::header_secrets(&self.headers));
        secrets
    }
}

/// The last automatic park a leg took, kept in memory so a repeated one
/// can be told apart from the first. The upstream model names the target
/// (a leg reloaded onto another model has no history under this one), the
/// window end is the park's own deadline (`None` when it names no end) and
/// the observation is when this leg last parked automatically. A real
/// success empties the cell; a park of another model replaces it.
#[derive(Clone)]
struct AutomaticPark {
    upstream_model: Arc<str>,
    window_end: Option<SystemTime>,
    observed_at: SystemTime,
}

struct Binding {
    adapter: Arc<dyn ProviderAdapter>,
    auth: Option<Arc<dyn CredentialSource>>,
    disabled: Arc<AtomicBool>,
    /// `disabled = true` on this leg's credential in config: a person's
    /// standing decision. Kept apart from `disabled`, which the admin API
    /// and auth failures write, so the two never stand in for each other.
    config_disabled: bool,
    /// Shared with the executor's admin override for the credential.
    admin_enabled: Arc<AtomicBool>,
    /// End of a budget-guard park as nanoseconds since the Unix epoch; 0 is
    /// none. The park lapses by itself once the wall clock reaches it. Shared
    /// so a test seam can land a park at an exact point in the request.
    budget_parked_until: Arc<AtomicU64>,
    /// End of the automatic free-leg 5xx park as nanoseconds since the Unix
    /// epoch; 0 is none. Kept apart from the budget guard and free ledger:
    /// their parks belong to the generation that measured them, while this
    /// outcome belongs to the upstream leg across a rebuild.
    server_5xx_parked_until: Arc<AtomicU64>,
    /// Version of the automatic 5xx park outcome. It changes even when the
    /// new deadline is hidden by an equal or longer one, so a release can
    /// tell a newer outcome apart from the park it decided to clear.
    server_5xx_park_version: Arc<AtomicU64>,
    /// Serializes automatic 5xx park publication with file-backed release.
    /// The atomic above remains the hot-path read; this lock is held only
    /// while a park outcome or a release decision commits.
    server_5xx_park_write_lock: Arc<Mutex<()>>,
    /// Consecutive upstream 5xx this leg answered, for the automatic 5xx
    /// park of a free leg. Reset by a success or any other outcome.
    consecutive_5xx: Arc<AtomicU32>,
    /// End of the automatic free-leg missing-model park as nanoseconds since
    /// the Unix epoch; 0 is none. Kept apart from the 5xx slot: an upstream
    /// that does not know this model and a server that is failing are
    /// different facts, so one park never stands in for the other.
    model_missing_parked_until: Arc<AtomicU64>,
    /// Consecutive upstream "this model is not here" refusals this free leg
    /// answered: a plain HTTP 404 with no `model_not_found` code, which the
    /// classifier files as `provider_rejected`. Reset by a success or any
    /// other outcome.
    consecutive_model_missing: Arc<AtomicU32>,
    /// End of a quarantine as nanoseconds since the Unix epoch; 0 is none.
    /// A quarantine is the automatic missing-model park that a later
    /// automatic park repeated with no success between the two: it names no
    /// end of its own, and only a real success clears it. It keeps its own
    /// slot because a buyer must never reach this leg while the probe that
    /// can produce that success must.
    quarantine_parked_until: Arc<AtomicU64>,
    /// The last automatic park this leg took: the repeat evidence a
    /// quarantine reads, and the history a success ends. Shared across
    /// rebuilds of the same state domain, like the slots beside it.
    automatic_park: Arc<Mutex<Option<AutomaticPark>>>,
    resetless_402: Option<Arc<Resetless402>>,
    /// The park the runtime leg state file installed, as nanoseconds since
    /// the Unix epoch; 0 is none. The runtime also writes it for a cause
    /// whose row a relist clears (gone): the row and this slot are then
    /// one park until a poll no longer sees the row. Kept apart from
    /// budget_parked_until, which the budget guard, a spent balance and
    /// the free ledger write: a poll that no longer sees the file's park
    /// clears only its own.
    file_parked_until: Arc<AtomicU64>,
    /// The end of the auth park, as nanoseconds since the Unix epoch; 0 is
    /// none. Kept apart from the slots above: an auth failure is about the
    /// credential, so its park ends when an admin re-enables the credential
    /// or its row leaves the leg state file, without touching a budget,
    /// balance or check-in park on the same leg. Such a leg is closed, not
    /// waiting: it names no instant for a client to retry at.
    auth_parked_until: Arc<AtomicU64>,
    limits: Arc<DeploymentLimits>,
    /// The upstream route's provider-reported request budget.
    observed: ObservedSlot,
    /// Synthetic shared-credit budget this leg draws on, scoped like its
    /// shared-quota family.
    credit: Option<Arc<CreditLedger>>,
    /// Other routes on the same credential, cooled together when its quota runs out.
    key_peers: Arc<[Arc<DeploymentLimits>]>,
    /// Account-safety trips when the credential is an owned subscription.
    trip: Option<Arc<trip::AccountTrip>>,
    stats: Option<Arc<AttemptStats>>,
    /// A free leg's fixed token windows are ceilings; a billed leg's are
    /// soft. The windows themselves are shared across a route, so this is
    /// read per binding at admission.
    free: bool,
}

impl Binding {
    /// When this binding can take another send: the later of the provider
    /// limits, the observed upstream budget and any local park.
    fn available_at(&self, now: Instant, tokens: u64, probe: bool) -> Instant {
        let ready = self.limits.available_at(now, tokens, self.free);
        let ready = self
            .resetless_402
            .as_ref()
            .map_or(ready, |quota| ready.max(quota.available_at(now)));
        let ready = self
            .observed
            .spent_until(now)
            .map_or(ready, |reset| ready.max(reset));
        let ready = self
            .observed
            .deployment_quota_until(now)
            .map_or(ready, |reset| ready.max(reset));
        let wall = SystemTime::now();
        if let Some(until) = self.parked_until(wall, probe) {
            ready.max(now + until.duration_since(wall).unwrap_or_default())
        } else {
            ready
        }
    }

    fn admit(&self, tokens: u64) -> Result<Permit, limits::AdmissionDenial> {
        let admit = || {
            self.observed
                .admit(|| self.limits.admit_with_reason(tokens, self.free))
        };
        let admit = || match &self.credit {
            Some(credit) => credit.admit(admit),
            None => admit(),
        };
        match &self.resetless_402 {
            Some(quota) => quota.admit(admit),
            None => admit(),
        }
    }

    fn cooldown_skip(&self, now: Instant) -> Option<SkipReason> {
        if let Some(denial) = self
            .resetless_402
            .as_ref()
            .and_then(|quota| quota.denial(now))
        {
            return Some(deny_reason(denial));
        }
        if self.limits.cooldown_until(now).is_some()
            || self.observed.deployment_quota_until(now).is_some()
        {
            return Some(SkipReason::Cooldown);
        }
        None
    }

    fn quota_402_parked(&self, now: Instant) -> bool {
        self.resetless_402
            .as_ref()
            .and_then(|quota| quota.denial(now))
            == Some(limits::AdmissionDenial::Quota402Parked)
    }

    /// A repaired resend is another upstream send on the route, so it passes
    /// the same budget-park check as a first send. Without it, a park that
    /// lands after the rejection still gets up to `MAX_REPAIRS` sends.
    fn admit_repair(&self, tokens: u64, probe: bool) -> bool {
        let admit = || {
            self.observed.admit(|| {
                self.limits
                    .admit_repair(tokens)
                    .then_some(())
                    .ok_or(limits::AdmissionDenial::Cooldown)
            })
        };
        self.parked_until(SystemTime::now(), probe).is_none()
            && self.cooldown_skip(Instant::now()).is_none()
            && match &self.credit {
                Some(credit) => credit.admit(admit).is_ok(),
                None => admit().is_ok(),
            }
    }

    fn record_skip(&self, reason: SkipReason) {
        if let Some(stats) = &self.stats {
            stats.record_skip(reason);
        }
    }

    /// The park buyer traffic sees: every slot, the quarantine included.
    fn budget_parked_until(&self, now: SystemTime) -> Option<SystemTime> {
        self.parked_until(now, false)
    }

    fn parked_until(&self, now: SystemTime, probe: bool) -> Option<SystemTime> {
        // Five slots, five owners: the budget guard, a spent balance and
        // the free ledger write `budget_parked_until`; the automatic free-leg
        // 5xx path writes `server_5xx_parked_until`; the automatic free-leg
        // missing-model path writes `model_missing_parked_until`; the runtime
        // leg state file writes `file_parked_until`; a repeated automatic
        // missing-model park writes `quarantine_parked_until`. A leg is
        // parked until the latest of them, so dropping one park never ends
        // another's.
        let mut until = self
            .budget_parked_until
            .load(Ordering::Relaxed)
            .max(self.server_5xx_parked_until.load(Ordering::Relaxed))
            .max(self.model_missing_parked_until.load(Ordering::Relaxed))
            .max(self.file_parked_until.load(Ordering::Relaxed));
        if !probe {
            until = until.max(self.quarantine_parked_until.load(Ordering::Relaxed));
        }
        (until > epoch_nanos(now)).then(|| UNIX_EPOCH + Duration::from_nanos(until))
    }

    /// Whether the leg is closed by an auth park: the credential's key was
    /// refused. Reads its own slot, so it never borrows the deadline of a
    /// budget or balance park; a slot whose time has passed is no park.
    fn park_is_auth(&self) -> bool {
        self.auth_parked_until() > 0
    }

    /// The live auth park's end, as nanoseconds since the Unix epoch; 0 when
    /// the leg has none.
    fn auth_parked_until(&self) -> u64 {
        let until = self.auth_parked_until.load(Ordering::Relaxed);
        if until > 0 && until <= epoch_nanos(SystemTime::now()) {
            // The park lapsed by itself: clear it so a later park of
            // another kind is not mistaken for it.
            let _ = self.auth_parked_until.compare_exchange(
                until,
                0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            return 0;
        }
        until
    }

    /// Disabled by config, by the admin API or by an auth park, or closed
    /// by an account trip. Config stands apart: no runtime path sets or
    /// clears it, and only the admin API's explicit re-enable overrides it
    /// until the next reload.
    fn closed(&self) -> bool {
        if self.config_disabled && !self.admin_enabled.load(Ordering::Relaxed) {
            return true;
        }
        if self.park_is_auth() {
            return true;
        }
        self.disabled.load(Ordering::Relaxed)
            || self.trip.as_ref().is_some_and(|trip| trip.is_tripped())
    }

    fn skip_reason(
        &self,
        support: Support,
        fits: bool,
        output_fits: bool,
        expires_at: Option<SystemTime>,
        probe: bool,
    ) -> Option<SkipReason> {
        if self.closed() {
            Some(SkipReason::Disabled)
        } else if self.parked_until(SystemTime::now(), probe).is_some() {
            Some(SkipReason::BudgetParked)
        } else if self.limits.not_provisioned() {
            Some(SkipReason::NotProvisioned)
        } else if support == Support::No {
            Some(SkipReason::UnsupportedFormat)
        } else if expires_at.is_some_and(|end| SystemTime::now() >= end) {
            Some(SkipReason::Expired)
        } else if !fits {
            Some(SkipReason::ContextLength)
        } else if !output_fits {
            Some(SkipReason::OutputTokenLimit)
        } else {
            None
        }
    }
}

struct ModelOrder {
    next: AtomicUsize,
    /// Direct route candidates after removing restricted OpenCode free legs
    /// and billed fallbacks that could silently replace one.
    routable_deployments: Box<[DeploymentIdx]>,
    groups: Box<[Range<usize>]>,
    has_restricted_free_route: bool,
    /// Smallest deployment context window; requests within it skip per-deployment checks.
    min_context: u32,
    /// Whether any candidate is a free leg whose allowance the config does
    /// not state. Only those models pay for free-only reordering.
    has_unknown_free: bool,
}

/// Upstream ids from the last successful Devin CLI catalog. `None` means no catalog has loaded.
#[derive(Debug, Default)]
pub struct LiveModels {
    ids: RwLock<Option<Arc<HashSet<Arc<str>>>>>,
}

impl LiveModels {
    pub fn get(&self) -> Option<Arc<HashSet<Arc<str>>>> {
        self.ids
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn replace(&self, ids: impl IntoIterator<Item = Arc<str>>) {
        *self.ids.write().unwrap_or_else(|err| err.into_inner()) =
            Some(Arc::new(ids.into_iter().collect()));
    }
}

pub struct Executor {
    catch_all_stats: Option<stats::CatchAllCounter>,
    cfg: Arc<RuntimeConfig>,
    bindings: Box<[Binding]>,
    orders: Box<[ModelOrder]>,
    credentials: HashMap<Arc<str>, Arc<AtomicBool>>,
    /// Credentials an admin explicitly re-enabled since this executor was
    /// built. Kept apart from the routing flag, which auth failures also set.
    admin_enabled: HashMap<Arc<str>, Arc<AtomicBool>>,
    /// Account trips of owned subscriptions, by credential id.
    trips: HashMap<Arc<str>, Arc<trip::AccountTrip>>,
    /// Shared with the server so a refresh is visible without rebuilding the executor.
    devin_catalog: Arc<LiveModels>,
    http: HttpClient,
    request_log: Option<Arc<RequestLog>>,
    /// The runtime leg state file as last loaded or reloaded. `[[ledger]]`
    /// rows are read by G6/F4 at build; `[[leg]]` rows' free ends are read
    /// here so a reload changes expiry without a rebuild.
    leg_state_file: Arc<ArcSwap<LegStateFile>>,
    /// Where the gateway writes a park row it produces at runtime (a spent
    /// balance): the resolved leg state file, or `None` when the build was
    /// given the state directly and names no path, so nothing is written.
    leg_state_path: Option<std::path::PathBuf>,
    /// The model name each discovered leg's own answers stand for, keyed by
    /// deployment id: pinned from the leg's first readable successful answer
    /// and read back from the file beside the leg state file at build. A
    /// written leg is not here; its registered `upstream_model` is its
    /// identity.
    observed_models: Mutex<HashMap<Arc<str>, Arc<str>>>,
    /// Free-limit ledgers (G6), one per `[[ledger]]` row of the state file,
    /// in file order. A deployment is covered by the row whose `id` is its
    /// own id, else its `shared_quota` family, else its credential.
    ledgers: Box<[Arc<free_ledger::Ledger>]>,
    /// Per deployment: the index into `ledgers` that meters it, if any.
    ledger_index: Box<[Option<usize>]>,
    /// How long a `balance_402` park lasts before the legs are released for
    /// one attempt (`server.ledger_recheck_secs`, 6h by default).
    pub ledger_recheck: Duration,
    /// How long a free leg stays parked after [`FREE_5XX_PARK_AFTER`]
    /// consecutive 5xx ([`FREE_5XX_PARK_FOR`]; a test may shorten it).
    pub free_5xx_park: Duration,
    /// How long a free leg stays parked after
    /// [`FREE_MODEL_MISSING_PARK_AFTER`] consecutive missing-model refusals
    /// ([`FREE_MODEL_MISSING_PARK_FOR`]; a test may shorten it).
    pub free_model_missing_park: Duration,
}

/// Park rows one leg state file accepts while its writer is busy, before
/// further answers are dropped with a stderr line. One file has one writer
/// at a time, so this is the most that can wait for it.
pub const BALANCE_SPENT_QUEUE: usize = 64;

/// How many consecutive upstream 5xx a free leg may answer before it is
/// parked. Three is one more than the two tries a single request already
/// gives a transient failure (`max_attempts` 4 with fall back), so one bad
/// request never parks a leg; the aihorde incident ran 52 in a row, far
/// past it. A success or any other outcome resets the count.
pub const FREE_5XX_PARK_AFTER: u32 = 3;

/// How long a free leg stays parked for consecutive 5xx. Longer than a
/// provider's worst brief outage and shorter than a day, so a leg that
/// recovers is tried again the same day without a human: the aihorde
/// outage lasted about 79 hours and would have been parked for 11 of
/// these windows.
pub const FREE_5XX_PARK_FOR: Duration = Duration::from_secs(2 * 3600);

/// How many consecutive "the upstream does not know this model" refusals a
/// free leg may answer before it is parked. Three, for the reason the 5xx
/// threshold is three: one request already gives a transient failure two
/// tries, so one bad request never parks a leg. The refusal counted is a
/// plain HTTP 404 without the explicit `model_not_found` code, which the
/// classifier files as `provider_rejected`; the explicit code and 410 keep
/// their own permanent `gone` park. A success or any other outcome resets
/// the count.
pub const FREE_MODEL_MISSING_PARK_AFTER: u32 = 3;

/// How long a free leg stays parked after consecutive missing-model
/// refusals. Longer than the 5xx park because "the catalog does not serve
/// this model" changes by the hour, not by the minute; still short enough
/// that a re-listed model is tried again the same day without a human.
pub const FREE_MODEL_MISSING_PARK_FOR: Duration = Duration::from_secs(6 * 3600);

/// One park row on its way to the leg state file: the deployment id, the
/// upstream model sent, why the leg is parked, when the park ends, and the
/// credential an auth park names (`None` for every other reason and for a
/// nameless leg).
#[derive(Clone)]
struct ParkRow {
    id: String,
    upstream_model: String,
    reason: ParkReason,
    until: Option<SystemTime>,
    credential: Option<String>,
    /// When the upstream answer that caused this park was observed. An auth
    /// park decides its window from this instant, not from when the blocking
    /// writer reaches the file: a refusal queued behind other work can be
    /// written after a deadline it preceded, and that delay must not be
    /// counted as a renewal. Every other reason's row is written at the
    /// instant the blocking writer reaches it; nothing reads that instant.
    observed_at: SystemTime,
    /// This row is a quarantine (see [`Binding::quarantine_parked_until`]).
    /// It is still written without a reason: the marker is what tells it
    /// from an operator's untimed park, and a build that does not know the
    /// key reads it as that park, which keeps the dead leg out rather than
    /// letting buyers reach it.
    quarantine: bool,
}

impl ParkRow {
    fn new(
        id: &str,
        upstream_model: &str,
        reason: ParkReason,
        until: Option<SystemTime>,
        credential: Option<String>,
        observed_at: SystemTime,
    ) -> Self {
        Self {
            id: id.to_owned(),
            upstream_model: upstream_model.to_owned(),
            reason,
            until,
            credential,
            observed_at,
            quarantine: false,
        }
    }

    /// [`new`](Self::new) for a quarantine: the automatic missing-model park
    /// a later one repeated with no success between the two. It names no
    /// end, because only a real success ends it.
    fn quarantined(id: &str, upstream_model: &str, observed_at: SystemTime) -> Self {
        Self {
            quarantine: true,
            ..Self::new(
                id,
                upstream_model,
                ParkReason::ModelMissing,
                None,
                None,
                observed_at,
            )
        }
    }
}

/// Writes a park row spends on its lock before it gives up. A row that
/// loses its first write is queued once more; the second loss is final.
const PARK_WRITE_ATTEMPTS: u8 = 2;

/// One persistence operation for the leg state file. Auth clears share
/// this queue with the rows they clear, so an older queued write cannot
/// commit after the clear and recreate the park.
#[derive(Clone)]
enum ParkOperation {
    Row(ParkRow),
    ClearAuth(String),
    /// A request proved the leg's credential serves again. The writer drops
    /// the auth rows that still ended by time and were observed before this
    /// request, so a refusal after the success starts the key's first
    /// window instead of renewing a window that is over. A row waiting for
    /// its recovery signal stays: only a person ends it, and a refusal
    /// observed after this instant stays too.
    AuthRecovered {
        id: String,
        credential: Option<String>,
        served_at: SystemTime,
        /// The live auth slots of the legs the key covers, with their ids.
        /// When the write leaves no row of the key in the file, the batch
        /// end opens them: the slot is the file's recovery, so a poll that
        /// is turned off cannot leave the leg parked behind an empty file.
        slots: Vec<(String, Arc<AtomicU64>)>,
    },
    /// A real success ended this leg's automatic park of one upstream model.
    /// The writer drops that leg's reasonless row for that model: the absence
    /// of the row is the release every build understands, so a restart cannot
    /// rebuild the quarantine from it. A reasoned row is a person's decision
    /// and stays, and so does a row naming another model.
    ClearAutomatic {
        id: String,
        upstream_model: String,
    },
}

impl ParkOperation {
    fn loss_id(&self) -> &str {
        match self {
            Self::Row(row) => &row.id,
            Self::ClearAuth(credential) => credential,
            Self::AuthRecovered { id, credential, .. } => credential.as_deref().unwrap_or(id),
            Self::ClearAutomatic { id, .. } => id,
        }
    }
}

/// The key a pending auth row is tracked under: its credential when it
/// has one, else the leg itself (a nameless credential is leg-scoped).
fn auth_pending_key(id: &str, credential: Option<&str>) -> String {
    match credential {
        Some(credential) if !credential.is_empty() => format!("credential:{credential}"),
        _ => format!("leg:{id}"),
    }
}

fn auth_pending_key_for_row(row: &ParkRow) -> Option<String> {
    (row.reason == ParkReason::Auth).then(|| auth_pending_key(&row.id, row.credential.as_deref()))
}

/// Whether the file still holds a timed auth row under `key`: history a
/// success on that key has to reset.
fn auth_rows_key_is_historic(file: &LegStateFile, key: &str) -> bool {
    file.auth.iter().any(|row| {
        row.parked_until.is_some() && auth_pending_key(&row.id, row.credential.as_deref()) == key
    }) || file.leg.iter().any(|row| {
        row.state == LegState::Parked
            && row.park_reason() == Some(ParkReason::Auth)
            && row.parked_until.is_some()
            && auth_pending_key(&row.id, row.credential.as_deref()) == key
    })
}

/// Whether the file holds an auth row of `dep_id` that belongs to
/// `credential` (`None` for a key a nameless credential scopes to the leg).
/// A row with no credential (an older file) parks the leg as before.
fn file_holds_auth_row_of(file: &LegStateFile, dep_id: &str, credential: Option<&str>) -> bool {
    let owned =
        |row_credential: Option<&str>| row_credential.is_none_or(|id| Some(id) == credential);
    file.auth
        .iter()
        .any(|row| row.id == dep_id && owned(row.credential.as_deref()))
        || file.leg.iter().any(|row| {
            row.id == dep_id
                && row.state == LegState::Parked
                && row.park_reason() == Some(ParkReason::Auth)
                && owned(row.credential.as_deref())
        })
}

/// Whether an auth row for this leg state file is waiting to be written.
fn auth_write_pending(path: &std::path::Path, key: &str) -> bool {
    park_lanes().lane(path).auth_write_pending(key)
}

/// Whether an automatic 5xx park row for this leg is waiting to be written.
fn server_5xx_write_pending(path: &std::path::Path, id: &str) -> bool {
    park_lanes().lane(path).server_5xx_write_pending(id)
}

/// Whether an automatic 5xx park row for this leg reached the state file in
/// this process.
fn server_5xx_write_committed(path: &std::path::Path, id: &str) -> bool {
    park_lanes().lane(path).server_5xx_write_committed(id)
}

/// Whether the state file can own or retract the automatic 5xx park now.
/// A row still waiting in the writer is newer than the file snapshot, and
/// a row that never committed must not lose its in-memory park. Once the
/// latest row commits, the file slot is authoritative whether that row is
/// present or was dropped by hand.
fn server_5xx_file_can_release(path: &std::path::Path, id: &str) -> bool {
    !server_5xx_write_pending(path, id) && server_5xx_write_committed(path, id)
}

#[cfg(test)]
type Server5xxReleaseTestGate = (
    std::path::PathBuf,
    String,
    Arc<std::sync::Barrier>,
    Arc<std::sync::Barrier>,
);

#[cfg(test)]
static SERVER_5XX_RELEASE_TEST_GATE: std::sync::Mutex<Vec<Server5xxReleaseTestGate>> =
    std::sync::Mutex::new(Vec::new());

/// Apply the state file's authority over the automatic free-leg parks (a run
/// of 5xx and a run of missing-model refusals, which share one reasonless row
/// per leg id) inside the write critical section, as one decision with the
/// outcome version: a threshold crossing is a newer outcome even when its
/// deadline does not change the atomic because an equal or longer park is
/// already present.
/// Once the leg's latest row has committed, the file is the authority. A
/// reasonless row is that automatic park itself, so the shared slot
/// converges to the row's end: an operator shortening it is a partial
/// recovery, and a generation still serving shares the same end. The row's
/// absence is the full recovery. Any other parked row — a legacy auth row
/// or a longer manual park — can carry the automatic outcome merged under
/// its own reason, so the slot cannot converge to it and is simply kept. A row
/// still waiting in the writer, or one that never committed, is newer than
/// this snapshot and decides nothing.
fn reconcile_file_backed_server_5xx_park(
    _path: &std::path::Path,
    _id: &str,
    binding: &Binding,
    row: Option<&llmux_types::LegRow>,
) -> bool {
    let version = binding.server_5xx_park_version.load(Ordering::SeqCst);
    let _write = binding
        .server_5xx_park_write_lock
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if binding.server_5xx_park_version.load(Ordering::SeqCst) != version
        || !server_5xx_file_can_release(_path, _id)
    {
        return false;
    }
    #[cfg(test)]
    {
        let gate = SERVER_5XX_RELEASE_TEST_GATE
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .find(|(gate_path, gate_id, _, _)| gate_path == _path && gate_id == _id)
            .map(|(_, _, entered, resume)| (entered.clone(), resume.clone()));
        if let Some((entered, resume)) = gate {
            entered.wait();
            resume.wait();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if binding.server_5xx_park_version.load(Ordering::SeqCst) != version {
        return false;
    }
    let target_for = |current: u64| match row {
        // A quarantine row parks the leg until a real success, in its own
        // slot: the timed automatic parks of this leg are over. The version
        // read above is bumped by every newer timed outcome, so one that
        // landed after the quarantine stops this decision instead of being
        // zeroed by it.
        Some(row) if row.quarantine => 0,
        // A reasonless row is the automatic park itself: converge to its end.
        Some(row) if row.state == LegState::Parked && row.park_reason().is_none() => {
            epoch_nanos(park_until(row.parked_until))
        }
        // Any other parked row can carry the automatic outcome merged under
        // its own reason and longer end — the file merge rule keeps the
        // longer park's reason, so the reasonless outcome is invisible in
        // it. The slot can only converge down toward such a row's end: the
        // end may be longer because of the other cause, which the file slot
        // already covers, so it never raises the automatic outcome. An
        // operator shortening the merged row below the automatic deadline
        // is a partial recovery, while clearing the slot would release a
        // serving replacement whose own file slot has not applied the row.
        // Only the row's absence — or a row no longer parked — is the full
        // manual recovery.
        Some(row) if row.state == LegState::Parked => {
            current.min(epoch_nanos(park_until(row.parked_until)))
        }
        _ => 0,
    };
    // Both automatic free-leg parks hold one reasonless row per leg id, so the
    // file decides both slots: each converges from its own deadline, and the
    // row's absence releases both. Convergence never raises a slot, so one
    // park's outcome cannot be read as the other's.
    let current = binding.server_5xx_parked_until.load(Ordering::Relaxed);
    let target = target_for(current);
    let current_missing = binding.model_missing_parked_until.load(Ordering::Relaxed);
    let target_missing = target_for(current_missing);
    let five = binding
        .server_5xx_parked_until
        .swap(target, Ordering::Relaxed)
        != target;
    let missing_changed = binding
        .model_missing_parked_until
        .swap(target_missing, Ordering::Relaxed)
        != target_missing;
    five || missing_changed
}

/// Whether an auth clear for this credential is waiting to be written.
fn auth_clear_pending(path: &std::path::Path, credential: &str) -> bool {
    let key = auth_pending_key("", Some(credential));
    park_lanes().lane(path).auth_clear_pending(&key)
}

/// The model names discovered legs answered under, read from the file beside
/// the leg state file at `leg_state` (see `llmux_types::observed_models`).
/// No path is no memory on disk; the names are then pinned per process.
fn observed_models_from(leg_state: Option<&std::path::Path>) -> Mutex<HashMap<Arc<str>, Arc<str>>> {
    let remembered = leg_state.map(|path| {
        llmux_types::observed_models::read(&llmux_types::observed_models::path_for(path))
    });
    Mutex::new(
        remembered
            .unwrap_or_default()
            .into_iter()
            .map(|(id, model)| (Arc::from(id.as_str()), Arc::from(model.as_str())))
            .collect(),
    )
}

/// A queued park row with the number of writes it has lost. A row gets
/// one retry: the second loss is reported.
struct QueuedPark {
    operation: ParkOperation,
    /// The auth slot of the leg this row parks, when the caller has one.
    /// The writer applies the end the file's merge produced to this slot, so
    /// a park that stops ending by time closes the running leg too, even
    /// when the file poll is turned off (`leg_state_poll_interval_secs = 0`).
    auth_slot: Option<Arc<AtomicU64>>,
    /// The lane sequence at submit time. A clear fences older auth rows,
    /// so a retry requeued behind it cannot recreate a cleared park.
    seq: u64,
    attempts: u8,
}

/// The spent-balance writers of the process, one lane per leg state file:
/// a bounded queue and at most one blocking task draining it. Without it
/// every concurrent 402 adds a blocking task polling the same file lock,
/// with no bound on how many wait (AGENTS.md: no unbounded work). Process
/// wide: a reload rebuilds the `Executor`, and two executors naming one
/// file still share one lane.
#[derive(Default)]
struct ParkLanes {
    lanes: Mutex<HashMap<std::path::PathBuf, Arc<ParkLane>>>,
}

static PARK_LANES: std::sync::OnceLock<Arc<ParkLanes>> = std::sync::OnceLock::new();

fn park_lanes() -> Arc<ParkLanes> {
    Arc::clone(PARK_LANES.get_or_init(|| Arc::new(ParkLanes::default())))
}

/// A park row that will not reach the leg state file, as the stderr line
/// of [`ParkLane::report_loss`] names it.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParkLoss {
    id: String,
    reason: String,
}

struct ParkLane {
    sender: tokio::sync::mpsc::Sender<QueuedPark>,
    /// The receiving end, taken by the task that drains the lane.
    receiver: Mutex<Option<tokio::sync::mpsc::Receiver<QueuedPark>>>,
    /// Set under the same lock as the final empty check, so a row queued
    /// just before the task exits is never left for a task that never comes.
    draining: Mutex<bool>,
    /// Auth rows queued or being written, by credential or leg key. A poll
    /// uses this to tell "not committed yet" apart from "committed, then
    /// removed".
    auth_pending: Mutex<HashMap<String, usize>>,
    /// Automatic 5xx rows queued or being written, by leg id. A reload uses
    /// this to tell "not committed yet" apart from "committed, then removed
    /// by hand".
    server_5xx_pending: Mutex<HashMap<String, usize>>,
    /// The latest automatic 5xx row sequence submitted for each leg.
    server_5xx_submitted: Mutex<HashMap<String, u64>>,
    /// The latest automatic 5xx row sequence committed for each leg. When
    /// it matches the submitted sequence, an empty file is a later manual
    /// removal rather than a row whose write never landed.
    server_5xx_committed: Mutex<HashMap<String, u64>>,
    /// Auth clears queued or being written, by credential key. A poll uses
    /// this to keep an admin re-enable in force while the rows it clears are
    /// still in the file.
    auth_clear_pending: Mutex<HashMap<String, usize>>,
    /// The next queue sequence number. Numbers are lane-wide, not per
    /// credential, so a clear can fence every row submitted before it.
    next_seq: AtomicU64,
    /// The sequence of the latest successful auth clear, by credential key.
    auth_cleared: Mutex<HashMap<String, u64>>,
    /// Credential keys this process knows hold an auth park row that ends
    /// by time, so a success on that key has history to reset. Set when the
    /// row is submitted or read from the file, cleared when the recovery
    /// write removes the rows; a success on a key without it costs no write.
    auth_history: Mutex<HashSet<String>>,
    /// The sequence of the latest clear of a credential this process
    /// decided, whether its file removal has committed yet. A refusal row
    /// decided before that clear is stale: the removal deletes it, so it
    /// must not write or publish its park.
    auth_clear_decided: Mutex<HashMap<String, u64>>,
    /// Taken while a batch reads the clear fence and publishes a park, and
    /// while a clear records that it was decided. An admin re-enable
    /// releases the live slots after its clear is decided, so a batch on
    /// either side of that release sees the other's decision: one that
    /// published before is released by the re-enable, and one that runs
    /// after is fenced by the clear.
    slot_fence: Mutex<()>,
    /// Every row this lane reported lost, for tests: stderr cannot be
    /// read back under the test harness.
    #[cfg(test)]
    lost: Mutex<Vec<ParkLoss>>,
}

impl ParkLanes {
    fn lane(self: &Arc<Self>, path: &std::path::Path) -> Arc<ParkLane> {
        let mut lanes = self.lanes.lock().unwrap_or_else(|err| err.into_inner());
        Arc::clone(lanes.entry(path.to_path_buf()).or_insert_with(|| {
            let (sender, receiver) = tokio::sync::mpsc::channel(BALANCE_SPENT_QUEUE);
            Arc::new(ParkLane {
                sender,
                receiver: Mutex::new(Some(receiver)),
                draining: Mutex::new(false),
                auth_pending: Mutex::new(HashMap::new()),
                server_5xx_pending: Mutex::new(HashMap::new()),
                server_5xx_submitted: Mutex::new(HashMap::new()),
                server_5xx_committed: Mutex::new(HashMap::new()),
                auth_clear_pending: Mutex::new(HashMap::new()),
                next_seq: AtomicU64::new(1),
                auth_cleared: Mutex::new(HashMap::new()),
                auth_history: Mutex::new(HashSet::new()),
                auth_clear_decided: Mutex::new(HashMap::new()),
                slot_fence: Mutex::new(()),
                #[cfg(test)]
                lost: Mutex::new(Vec::new()),
            })
        }))
    }
}

impl ParkLane {
    /// Queue the row and make sure one task drains the lane. Never blocks:
    /// a full queue drops the row and says so on stderr, since the request
    /// already has its answer and the next 402 for that leg records the
    /// park again. Returns whether the row was queued.
    fn submit(
        self: &Arc<Self>,
        path: &std::path::Path,
        operation: ParkOperation,
        auth_slot: Option<Arc<AtomicU64>>,
    ) -> bool {
        let pending_key = match &operation {
            ParkOperation::Row(row) => auth_pending_key_for_row(row),
            ParkOperation::ClearAuth(_)
            | ParkOperation::AuthRecovered { .. }
            | ParkOperation::ClearAutomatic { .. } => None,
        };
        let clear_key = match &operation {
            ParkOperation::Row(_)
            | ParkOperation::AuthRecovered { .. }
            | ParkOperation::ClearAutomatic { .. } => None,
            ParkOperation::ClearAuth(credential) => Some(auth_pending_key("", Some(credential))),
        };
        let server_5xx_key = match &operation {
            // The automatic free-leg parks — a run of 5xx and a run of
            // missing-model refusals — share one handoff per leg id: the row
            // they write is reasonless the same way, and the file owns
            // whichever end it holds once it has committed.
            ParkOperation::Row(row)
                if matches!(row.reason, ParkReason::Server5xx | ParkReason::ModelMissing) =>
            {
                Some(row.id.clone())
            }
            // The success that releases a quarantine is the newer decision
            // for the same row a poll would still read: a poll that runs
            // before this removal commits must not take the row it is
            // replacing for the current outcome.
            ParkOperation::ClearAutomatic { id, .. } => Some(id.clone()),
            _ => None,
        };
        // Count each auth operation before it can be written. The drain task
        // may receive, write and untrack it before a later increment runs;
        // an untrack of a count that does not exist is a no-op, and the
        // later increment would leave the key pending forever. The count is
        // rolled back when the send fails and the operation never reaches the
        // writer.
        if let Some(key) = &pending_key {
            Self::count_pending(&self.auth_pending, key);
        }
        if let Some(key) = &clear_key {
            Self::count_pending(&self.auth_clear_pending, key);
        }
        if let Some(key) = &server_5xx_key {
            Self::count_pending(&self.server_5xx_pending, key);
        }
        // A row that ends by time is history a later success must reset; a
        // row waiting for its recovery signal is a person's call and stays.
        // An admin clear drops every row of its credential, so no success
        // has anything left to reset there.
        match &operation {
            ParkOperation::Row(row) if row.reason == ParkReason::Auth && row.until.is_some() => {
                if let Some(key) = auth_pending_key_for_row(row) {
                    self.mark_auth_history(&key);
                }
            }
            ParkOperation::ClearAuth(credential) => {
                self.clear_auth_history(&auth_pending_key("", Some(credential)));
            }
            _ => {}
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(key) = &server_5xx_key {
            self.server_5xx_submitted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .insert(key.clone(), seq);
        }
        // A clear that reaches the writer is decided now, not when its
        // removal runs: its decision is recorded under the fence a batch
        // takes to publish, so no park can land on the far side of the
        // admin's re-enable. A clear the queue drops decided nothing, so
        // its sequence is recorded only on a successful send.
        let slot_fence = clear_key.as_ref().map(|_| {
            self.slot_fence
                .lock()
                .unwrap_or_else(|err| err.into_inner())
        });
        if let Err(err) = self.sender.try_send(QueuedPark {
            operation,
            auth_slot,
            seq,
            attempts: 0,
        }) {
            if let Some(key) = &pending_key {
                Self::untrack_pending(&self.auth_pending, key);
            }
            if let Some(key) = &clear_key {
                Self::untrack_pending(&self.auth_clear_pending, key);
            }
            if let Some(key) = &server_5xx_key {
                Self::untrack_pending(&self.server_5xx_pending, key);
            }
            let (id, reason) = match err {
                tokio::sync::mpsc::error::TrySendError::Full(queued) => (
                    queued.operation.loss_id().to_owned(),
                    format!("dropped: {BALANCE_SPENT_QUEUE} park rows already waiting"),
                ),
                tokio::sync::mpsc::error::TrySendError::Closed(queued) => (
                    queued.operation.loss_id().to_owned(),
                    "lost: the park lane's writer is closed".to_owned(),
                ),
            };
            self.report_loss(path, &id, &reason, None);
            return false;
        }
        if let (Some(key), Some(_fence)) = (&clear_key, &slot_fence) {
            self.mark_auth_clear_decided(key, seq);
        }
        drop(slot_fence);
        let mut draining = self.draining.lock().unwrap_or_else(|err| err.into_inner());
        if *draining {
            return true;
        }
        let Some(receiver) = self
            .receiver
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        else {
            return true;
        };
        *draining = true;
        let lane = Arc::clone(self);
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || lane.drain(path, receiver));
        true
    }

    fn count_pending(pending: &Mutex<HashMap<String, usize>>, key: &str) {
        *pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .entry(key.to_owned())
            .or_insert(0) += 1;
    }

    fn untrack_pending(pending: &Mutex<HashMap<String, usize>>, key: &str) {
        let mut pending = pending.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(count) = pending.get_mut(key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(key);
            }
        }
    }

    fn untrack_operation(&self, operation: &ParkOperation) {
        match operation {
            ParkOperation::Row(row) => {
                if let Some(key) = auth_pending_key_for_row(row) {
                    Self::untrack_pending(&self.auth_pending, &key);
                }
                if matches!(row.reason, ParkReason::Server5xx | ParkReason::ModelMissing) {
                    Self::untrack_pending(&self.server_5xx_pending, &row.id);
                }
            }
            ParkOperation::ClearAuth(credential) => {
                let key = auth_pending_key("", Some(credential));
                Self::untrack_pending(&self.auth_clear_pending, &key);
            }
            ParkOperation::AuthRecovered { .. } => {}
            ParkOperation::ClearAutomatic { id, .. } => {
                Self::untrack_pending(&self.server_5xx_pending, id);
            }
        }
    }

    fn auth_cleared_at(&self, key: &str) -> Option<u64> {
        self.auth_cleared
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(key)
            .copied()
    }

    fn mark_auth_clear_decided(&self, key: &str, seq: u64) {
        let mut decided = self
            .auth_clear_decided
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let previous = decided.get(key).copied().unwrap_or(0);
        decided.insert(key.to_owned(), seq.max(previous));
    }

    fn auth_clear_decided(&self, key: &str) -> Option<u64> {
        self.auth_clear_decided
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(key)
            .copied()
    }

    /// The sequence of the latest clear of `key` this process decided:
    /// committed, or still waiting in the writer. Every auth row decided
    /// before it is stale, because the clear's removal deletes that row.
    fn auth_clear_fence(&self, key: &str) -> Option<u64> {
        match (self.auth_cleared_at(key), self.auth_clear_decided(key)) {
            (Some(committed), Some(decided)) => Some(committed.max(decided)),
            (committed, decided) => committed.or(decided),
        }
    }

    fn mark_auth_cleared(&self, credential: &str, seq: u64) {
        let key = auth_pending_key("", Some(credential));
        let mut cleared = self
            .auth_cleared
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let previous = cleared.get(&key).copied().unwrap_or(0);
        cleared.insert(key, seq.max(previous));
    }

    fn mark_auth_history(&self, key: &str) {
        self.auth_history
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(key.to_owned());
    }

    fn clear_auth_history(&self, key: &str) {
        self.auth_history
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(key);
    }

    fn auth_history(&self, key: &str) -> bool {
        self.auth_history
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains(key)
    }

    fn auth_write_pending(&self, key: &str) -> bool {
        self.auth_pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(key)
            .is_some_and(|count| *count > 0)
    }

    fn server_5xx_write_pending(&self, id: &str) -> bool {
        self.server_5xx_pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(id)
            .is_some_and(|count| *count > 0)
    }

    fn server_5xx_write_committed(&self, id: &str) -> bool {
        let committed = self
            .server_5xx_committed
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(id)
            .copied();
        committed.is_some()
            && committed
                == self
                    .server_5xx_submitted
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .get(id)
                    .copied()
    }

    fn mark_server_5xx_committed(&self, operation: &ParkOperation, seq: u64) {
        let ParkOperation::Row(row) = operation else {
            return;
        };
        if !matches!(row.reason, ParkReason::Server5xx | ParkReason::ModelMissing) {
            return;
        }
        self.server_5xx_committed
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(row.id.clone(), seq);
    }

    fn auth_clear_pending(&self, key: &str) -> bool {
        self.auth_clear_pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(key)
            .is_some_and(|count| *count > 0)
    }

    /// Name one park row that will not reach the leg state file: one
    /// stderr line with the leg id, the reason and, when a write failed,
    /// the error. The same report goes to the lane's test record.
    fn report_loss(
        &self,
        path: &std::path::Path,
        id: &str,
        reason: &str,
        err: Option<&std::io::Error>,
    ) {
        let err = err.map(|err| format!(" ({err}, {:?})", err.kind()));
        eprintln!(
            "llmux: leg state file {} park row for {id} {reason}{}",
            path.display(),
            err.as_deref().unwrap_or("")
        );
        #[cfg(test)]
        self.lost
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(ParkLoss {
                id: id.to_owned(),
                reason: reason.to_owned(),
            });
    }

    /// After a failed write: a row that has lost fewer than
    /// [`PARK_WRITE_ATTEMPTS`] writes goes back on the queue, with the
    /// new rows if any, for its retry; the drain task is the one holding
    /// the receiver, so the retried rows are its next batch. A row whose
    /// retry cannot wait because the queue is full, and a row that has
    /// now lost every attempt, is reported: one stderr line each.
    fn requeue_or_report(
        &self,
        path: &std::path::Path,
        batch: Vec<QueuedPark>,
        err: &std::io::Error,
    ) {
        for queued in batch {
            let id = queued.operation.loss_id().to_owned();
            if queued.attempts + 1 < PARK_WRITE_ATTEMPTS {
                let retry = QueuedPark {
                    operation: queued.operation.clone(),
                    auth_slot: queued.auth_slot.clone(),
                    seq: queued.seq,
                    attempts: queued.attempts + 1,
                };
                if self.sender.try_send(retry).is_err() {
                    self.untrack_operation(&queued.operation);
                    self.report_loss(
                        path,
                        &id,
                        "lost: the park queue is full, so its retry could not wait",
                        Some(err),
                    );
                }
            } else {
                self.untrack_operation(&queued.operation);
                self.report_loss(
                    path,
                    &id,
                    "lost: the write failed again after one retry",
                    Some(err),
                );
            }
        }
    }

    /// Write every queued row until the queue is empty, then let the lane
    /// go idle. `draining` is held across the empty check and the hand-back
    /// of the receiver: a `submit` in the meantime waits for that lock,
    /// then sees the lane idle and starts its own task for its row.
    fn drain(
        &self,
        path: std::path::PathBuf,
        mut receiver: tokio::sync::mpsc::Receiver<QueuedPark>,
    ) {
        let writer = BalanceSpentWriter {
            path: path.clone(),
            lanes: park_lanes(),
        };
        loop {
            let Some(first) = receiver.blocking_recv() else {
                return;
            };
            // Everything queued so far goes under one lock: the file is
            // read and written once per batch, not once per answer.
            let mut batch = vec![first];
            while let Ok(row) = receiver.try_recv() {
                batch.push(row);
            }
            match writer.write_batch(&batch) {
                Ok(()) => {
                    for queued in &batch {
                        self.mark_server_5xx_committed(&queued.operation, queued.seq);
                        self.untrack_operation(&queued.operation);
                    }
                }
                Err(err) => self.requeue_or_report(&path, batch, &err),
            }
            let mut draining = self.draining.lock().unwrap_or_else(|err| err.into_inner());
            if receiver.is_empty() {
                *self.receiver.lock().unwrap_or_else(|err| err.into_inner()) = Some(receiver);
                *draining = false;
                return;
            }
        }
    }
}

/// How long [`park_writes_idle`] waits for the writer before it panics.
/// The writer's own bound is one `PARK_LOCK_WAIT` (2 s) per write and a
/// row gets one retry, so two per row, plus the file work; a wait longer
/// than this means the writer is stuck. (`PARK_LOCK_WAIT * 2 + 3 s`.)
pub const PARK_WRITES_IDLE_WAIT: Duration = Duration::from_secs(7);

/// Resolves when no park row for the leg state file at `path` is waiting
/// or being written: the queue for that file is empty and the drain task
/// has finished its current write. Every row queued before this call is
/// then in the file, or was dropped or given up after its retry (each is
/// reported on stderr). Waits at most [`PARK_WRITES_IDLE_WAIT`], then panics.
///
/// Test and diagnostic use only. The request path never calls it:
/// `record` stays fire-and-forget. Nothing in the crate calls it outside
/// its own tests; the server tests reach it because it is `pub`.
#[doc(hidden)]
pub async fn park_writes_idle(path: &std::path::Path) {
    let lanes = park_lanes();
    let lane = lanes.lane(path);
    let deadline = tokio::time::Instant::now() + PARK_WRITES_IDLE_WAIT;
    loop {
        {
            let draining = lane.draining.lock().unwrap_or_else(|err| err.into_inner());
            let idle = !*draining
                && lane
                    .receiver
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .is_some();
            if idle {
                // `draining` is still held, so no `submit` can start a task
                // before this check is done.
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "park rows for {} still not written after {PARK_WRITES_IDLE_WAIT:?}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Writes a spent-balance park row to one leg state file. Owned by a
/// request's stream so the write needs no borrow of the executor.
#[derive(Clone)]
struct BalanceSpentWriter {
    path: std::path::PathBuf,
    lanes: Arc<ParkLanes>,
}

impl BalanceSpentWriter {
    /// Queue the park row for this leg state file. Never blocks and never
    /// waits: the lock, the read and the two fsyncs run on the one blocking
    /// task that drains the file's lane, so neither the routing error path
    /// nor a committed stream's poll waits on the file, and a cancelled
    /// request does not cancel or stall the write. A write that fails is
    /// retried once; a row given up after that is reported on stderr by
    /// that task, one line per row.
    ///
    /// The reason is written with the row, except for a 5xx park (see
    /// Queue the reset a request proved: the request on `id` served, so
    /// the credential's auth rows that still end by time are history of a
    /// window that is over. A refusal after this instant starts a first
    /// window instead of renewing one. Only a key this process knows holds
    /// such a row pays for the write; a success on a key never refused
    /// queues nothing.
    fn record_auth_recovery_if_historic(
        &self,
        id: &str,
        credential: &str,
        slots: Vec<(String, Arc<AtomicU64>)>,
    ) -> bool {
        let lane = self.lanes.lane(&self.path);
        let credential = (!credential.is_empty()).then_some(credential);
        let key = auth_pending_key(id, credential);
        if !lane.auth_history(&key) {
            return false;
        }
        lane.submit(
            &self.path,
            ParkOperation::AuthRecovered {
                id: id.to_owned(),
                credential: credential.map(str::to_owned),
                served_at: SystemTime::now(),
                slots,
            },
            None,
        )
    }

    /// [`write_batch`](Self::write_batch)).
    fn record(
        &self,
        id: &str,
        upstream_model: &str,
        reason: ParkReason,
        until: Option<SystemTime>,
    ) {
        self.record_credential(id, upstream_model, reason, until, None, None);
    }

    /// [`record`](Self::record) with the credential an auth park names and
    /// the leg's auth slot when the caller has one.
    fn record_credential(
        &self,
        id: &str,
        upstream_model: &str,
        reason: ParkReason,
        until: Option<SystemTime>,
        credential: Option<String>,
        auth_slot: Option<Arc<AtomicU64>>,
    ) {
        self.record_credential_at(
            id,
            upstream_model,
            reason,
            until,
            credential,
            auth_slot,
            SystemTime::now(),
        );
    }

    /// [`record_credential`](Self::record_credential) with the instant the
    /// refusal was observed. The auth park's deadline is derived from that
    /// same instant by the caller, so the row's window and its recorded
    /// observation can never straddle the deadline: the queue may hold the
    /// write past the end of the window, and the merge must not take that
    /// delay for a fresh refusal.
    #[allow(clippy::too_many_arguments)]
    fn record_credential_at(
        &self,
        id: &str,
        upstream_model: &str,
        reason: ParkReason,
        until: Option<SystemTime>,
        credential: Option<String>,
        auth_slot: Option<Arc<AtomicU64>>,
        observed_at: SystemTime,
    ) {
        self.lanes.lane(&self.path).submit(
            &self.path,
            ParkOperation::Row(ParkRow::new(
                id,
                upstream_model,
                reason,
                until,
                credential,
                observed_at,
            )),
            auth_slot,
        );
    }

    /// Queue a quarantine row: the automatic missing-model park a later one
    /// repeated, written with its marker and with no end. The row is
    /// registered before the in-memory slot is published, so a reload sees
    /// the write as pending rather than reading a stale file as recovery.
    fn record_quarantine(&self, id: &str, upstream_model: &str) {
        self.lanes.lane(&self.path).submit(
            &self.path,
            ParkOperation::Row(ParkRow::quarantined(id, upstream_model, SystemTime::now())),
            None,
        );
    }

    /// Queue the removal of a leg's automatic row for one upstream model,
    /// behind every park row already queued for the same file: the success
    /// is never older than the parks it answers.
    fn clear_automatic(&self, id: &str, upstream_model: &str) {
        self.lanes.lane(&self.path).submit(
            &self.path,
            ParkOperation::ClearAutomatic {
                id: id.to_owned(),
                upstream_model: upstream_model.to_owned(),
            },
            None,
        );
    }

    /// Queue the removal of a credential's auth rows behind every park
    /// row already queued for the same file.
    fn clear_auth(&self, credential: &str) {
        self.lanes.lane(&self.path).submit(
            &self.path,
            ParkOperation::ClearAuth(credential.to_owned()),
            None,
        );
    }

    /// The file work of [`record`](Self::record), on a blocking thread:
    /// every operation of the batch in the lane's sequence order, which is
    /// the order its rows were submitted in. Contiguous rows share one
    /// write when possible; a clear is flushed after the rows before it and
    /// before the rows after it. The order is restored here, not read off
    /// the batch: a failed write puts its rows back on the queue behind
    /// rows submitted after it, so a batch can arrive later than the lane's
    /// sequence. Applying the batch in sequence order keeps the file's
    /// operations in the order they were decided: a retried clear is
    /// written before the newer auth row it was submitted ahead of, instead
    /// of after it, where it would erase that row. On a failure the caller
    /// retries the batch once; every operation is idempotent.
    fn write_batch(&self, batch: &[QueuedPark]) -> std::io::Result<()> {
        // One auth row on its way to the file: the merged row it becomes,
        // the leg's slot when the caller has one, and its sequence.
        type PendingAuth = (llmux_types::leg_state::AuthRow, Option<Arc<AtomicU64>>, u64);

        // One committed recovery: the lane key it cleared, the credential
        // the key names, and the live slots of the legs it covers.
        type RecoveredKey = (String, Option<String>, Vec<(String, Arc<AtomicU64>)>);

        fn flush(
            path: &std::path::Path,
            leg_rows: &mut Vec<llmux_types::LegRow>,
            auth_rows: &mut Vec<PendingAuth>,
            slots: &mut Vec<(u64, Arc<AtomicU64>, llmux_types::leg_state::AuthRow)>,
        ) -> std::io::Result<()> {
            if !leg_rows.is_empty() {
                llmux_types::LegStateFile::extend_park_all(path, std::mem::take(leg_rows))?;
            }
            if !auth_rows.is_empty() {
                let pending = std::mem::take(auth_rows);
                let merged = llmux_types::LegStateFile::extend_auth_park_all(
                    path,
                    pending.iter().map(|(row, _, _)| row.clone()).collect(),
                )?;
                for ((_, slot, seq), row) in pending.into_iter().zip(merged) {
                    if let Some(slot) = slot {
                        slots.push((seq, slot, row));
                    }
                }
            }
            Ok(())
        }

        let lane = self.lanes.lane(&self.path);
        let mut ordered: Vec<&QueuedPark> = batch.iter().collect();
        ordered.sort_by_key(|queued| queued.seq);
        let mut leg_rows = Vec::new();
        let mut auth_rows: Vec<PendingAuth> = Vec::new();
        let mut slots: Vec<(u64, Arc<AtomicU64>, llmux_types::leg_state::AuthRow)> = Vec::new();
        // The recoveries this batch commits, settled once at its end: the
        // file that remains decides each key's history and each slot.
        let mut recovered: Vec<RecoveredKey> = Vec::new();
        for queued in ordered {
            match &queued.operation {
                ParkOperation::Row(row) => {
                    if row.reason == ParkReason::Auth {
                        let key = auth_pending_key(&row.id, row.credential.as_deref());
                        // A clear decided after this refusal deletes the row
                        // this write would add, so the write is skipped: a
                        // removal already queued is a decision, not a
                        // snapshot the file has yet to take.
                        if lane
                            .auth_clear_fence(&key)
                            .is_some_and(|cleared| queued.seq < cleared)
                        {
                            continue;
                        }
                        // The auth row carries the refusal's own instant. The
                        // merge counts a renewal from when the refusal was
                        // observed, so a write the queue delayed past the
                        // window's end still repeats that window instead of
                        // renewing it. A leg row keeps the write instant: no
                        // merge reads it.
                        let mut park = llmux_types::leg_state::AuthRow::parked(
                            &row.id,
                            row.until,
                            row.observed_at,
                        );
                        park.credential = row.credential.clone();
                        park.upstream_model = Some(row.upstream_model.clone());
                        auth_rows.push((park, queued.auth_slot.clone(), queued.seq));
                    } else {
                        let mut park = llmux_types::LegRow::parked(
                            &row.id,
                            row.reason,
                            row.until,
                            SystemTime::now(),
                        );
                        park.credential = row.credential.clone();
                        // A 5xx or missing-model park is written without a
                        // reason. The row's `state` and `parked_until` alone
                        // park the leg until the same instant in every build:
                        // an older binary, whose `ParkReason` has neither
                        // `server_5xx` nor `model_missing`, would refuse the
                        // whole file on a value it cannot parse and fail to
                        // start after a rollback. An absent reason is a park
                        // that ends by itself; nothing else revives it.
                        if matches!(row.reason, ParkReason::Server5xx | ParkReason::ModelMissing) {
                            park.reason = None;
                        }
                        // The two automatic families commit one shape here, so
                        // the row names the family that wrote it: the reader
                        // that turns it back into repeat evidence must not
                        // take a transient 5xx park for a model the upstream
                        // does not know. A quarantine is its own marker.
                        park.missing_model_park =
                            !row.quarantine && row.reason == ParkReason::ModelMissing;
                        park.upstream_model = Some(row.upstream_model.clone());
                        park.quarantine = row.quarantine;
                        leg_rows.push(park);
                    }
                }
                ParkOperation::ClearAuth(credential) => {
                    flush(&self.path, &mut leg_rows, &mut auth_rows, &mut slots)?;
                    llmux_types::LegStateFile::drop_auth_rows_of(&self.path, credential)?;
                    lane.mark_auth_cleared(credential, queued.seq);
                }
                ParkOperation::ClearAutomatic { id, upstream_model } => {
                    // Rows queued before the success are flushed first: they
                    // are older outcomes, and the removal was decided after
                    // them. A row queued after stays, because it is newer.
                    flush(&self.path, &mut leg_rows, &mut auth_rows, &mut slots)?;
                    llmux_types::LegStateFile::drop_automatic_row_of(
                        &self.path,
                        id,
                        upstream_model,
                    )?;
                }
                ParkOperation::AuthRecovered {
                    id,
                    credential,
                    served_at,
                    slots: recovery_slots,
                } => {
                    // The success is newer than every refusal this batch
                    // holds: its row is written first, then removed as the
                    // stale window it is. A refusal queued after the success
                    // is a later row, written after this clear.
                    flush(&self.path, &mut leg_rows, &mut auth_rows, &mut slots)?;
                    llmux_types::LegStateFile::drop_lapsed_auth_rows_of(
                        &self.path,
                        id,
                        credential.as_deref(),
                        *served_at,
                    )?;
                    // The marker and the slots are settled from the file at
                    // the batch end, not here: a refusal this batch still
                    // holds is a later observation whose timed row is
                    // history again, and its row is in the file by then.
                    recovered.push((
                        auth_pending_key(id, credential.as_deref()),
                        credential.clone(),
                        recovery_slots.clone(),
                    ));
                }
            }
        }
        flush(&self.path, &mut leg_rows, &mut auth_rows, &mut slots)?;
        // Every park above is in the file. The running process honors the
        // merged end now, without waiting for a poll that may be turned off:
        // a row with no end closes the leg until its removal instead of
        // leaving the last re-check window in the slot. A clear submitted
        // after this row wins: the admin re-enable must not be undone by a
        // row that was queued before it.
        for (seq, slot, row) in slots {
            // A row with a credential is fenced by that credential's latest
            // clear. The fence is read and acted on under the lock an admin
            // clear takes to record its decision, so the two cannot land on
            // the far side of each other: a park published before the clear
            // is released when the re-enable zeroes the slot, and one that
            // runs after the decision is skipped here.
            if let Some(credential) = row.credential.as_deref() {
                let key = auth_pending_key("", Some(credential));
                let _fence = lane
                    .slot_fence
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                if lane
                    .auth_clear_fence(&key)
                    .is_some_and(|cleared| seq < cleared)
                {
                    continue;
                }
                slot.fetch_max(epoch_nanos(park_until(row.parked_until)), Ordering::Relaxed);
                continue;
            }
            slot.fetch_max(epoch_nanos(park_until(row.parked_until)), Ordering::Relaxed);
        }
        // One place turns the file each recovery batch leaves into what the
        // lane knows: a timed row of the key is history a later success
        // resets, and a leg with no row of the key is open.
        if recovered.is_empty() {
            return Ok(());
        }
        let Ok(file) = llmux_types::LegStateFile::load(&self.path) else {
            return Ok(());
        };
        for (key, credential, recovery_slots) in &recovered {
            // A row of this key still queued is a later observation that
            // decides both when it commits; it is not this batch's file.
            if lane.auth_write_pending(key) {
                continue;
            }
            if auth_rows_key_is_historic(&file, key) {
                lane.mark_auth_history(key);
            } else {
                lane.clear_auth_history(key);
            }
            let _settle = lane
                .slot_fence
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            for (dep_id, slot) in recovery_slots {
                if !file_holds_auth_row_of(&file, dep_id, credential.as_deref()) {
                    slot.store(0, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }
}

/// Shared, process-lived reservation state for credit pools. A config
/// reload rebuilds the `Executor`, but a pool whose trusted input did not
/// change must keep its reservations: otherwise an unchanged `/admin/reload`
/// would hand back a budget the account has already spent.
#[derive(Default)]
pub struct CreditLedgers {
    pools: Mutex<CreditLedgerTable>,
}

/// Reservations by account scope and pool name.
type CreditLedgerTable = HashMap<(String, Arc<str>), Arc<CreditLedger>>;

impl CreditLedgers {
    pub fn new() -> Self {
        Self::default()
    }

    /// The ledger for `dep`'s pool, carried over from the previous executor
    /// when the pool's trusted input is unchanged. Changed input starts a
    /// fresh ledger: a raised budget or a later reset is a new operator
    /// statement, not a reservation to keep.
    fn ledger(&self, scope: &str, pool: &llmux_config::CreditPool) -> Arc<CreditLedger> {
        let mut pools = self.pools.lock().unwrap_or_else(|err| err.into_inner());
        let key = (scope.to_owned(), pool.name.clone());
        if let Some(ledger) = pools.get(&key) {
            if ledger.pool() == pool {
                return ledger.clone();
            }
        }
        let ledger = Arc::new(CreditLedger::new(pool.clone()));
        pools.insert(key, ledger.clone());
        ledger
    }
}

/// An owned subscription's shared request windows and concurrency gate.
type AccountGuard = (Vec<Arc<Window>>, Arc<Gate>);

/// Config-wide lookups every binding's limits are built against: the
/// shared quota groups.
#[derive(Clone, Copy)]
struct SharedQuotaGroups<'a> {
    quotas: &'a HashMap<Arc<str>, QuotaSpec>,
    credits: &'a HashMap<Arc<str>, llmux_config::CreditPool>,
}

fn fits_context(dep: &Deployment, needed: u64) -> bool {
    dep.max_context
        .is_none_or(|limit| needed <= u64::from(limit))
}

/// A leg whose upstream deterministically rejects non-stream requests above
/// an output-token cap is skipped only for those requests: streaming and
/// uncapped asks never hit the cap.
fn fits_output(dep: &Deployment, stream: bool, max_output_tokens: Option<u32>) -> bool {
    stream
        || dep
            .nonstream_max_output_tokens
            .is_none_or(|limit| max_output_tokens.is_none_or(|asked| asked <= limit))
}

/// The account a binding's credential speaks for, when it can name one now: a
/// credential that cannot name its account is not provably the account it was,
/// so it never stands in for another.
fn account_identity(binding: &Binding) -> Option<AccountIdentity> {
    binding
        .auth
        .as_ref()
        .and_then(|source| source.account_identity())
}

/// Whether two base URLs name the same endpoint. The adapters join their path
/// suffix onto `base.path().trim_end_matches('/')`, so a trailing slash reaches
/// the same endpoint and must not read as a new account. Nothing else is
/// normalized: a different scheme, host, port, query or spelling is a
/// different upstream.
fn same_base_endpoint(left: &Uri, right: &Uri) -> bool {
    left.scheme_str() == right.scheme_str()
        && left.authority() == right.authority()
        && left.path().trim_end_matches('/') == right.path().trim_end_matches('/')
        && left.query() == right.query()
}

/// The facts about one deployment that decide whether a rebuilt leg still
/// stands for the same upstream account as the leg it replaces. A discovered
/// leg's id comes from the catalog prefix and alias and never changes with the
/// account behind it, so carrying usage on the id alone would hand a new
/// account the spend of the old one. The leg id itself is compared by the
/// caller, which owns the discovered-leg scope.
struct UpstreamAccount<'a> {
    credential: &'a str,
    provider: &'a ProviderKind,
    base_url: &'a Uri,
    headers: &'a http::HeaderMap,
    identity: Option<AccountIdentity>,
}

/// Whether two optional account identities stand for one account. Two absent
/// identities are equal, as before; a present one is asked whether it names
/// the same account, which for a rotating login also checks the token lineage.
fn same_identity(left: &Option<AccountIdentity>, right: &Option<AccountIdentity>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.same_account(right),
        _ => left == right,
    }
}

/// All static headers as one ordering-independent comparison key. Headers can
/// select the upstream account even when they are not credential material —
/// an organization is the common case — and config maps do not promise a
/// stable insertion order.
fn headers_key(headers: &http::HeaderMap) -> Vec<(&str, &[u8])> {
    let mut key: Vec<_> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    key.sort_unstable();
    key
}

impl UpstreamAccount<'_> {
    fn same_as(&self, previous: &Self) -> bool {
        self.credential == previous.credential
            && self.provider == previous.provider
            && same_base_endpoint(self.base_url, previous.base_url)
            && headers_key(self.headers) == headers_key(previous.headers)
            && same_identity(&self.identity, &previous.identity)
    }
}

fn upstream_account<'a>(dep: &'a Deployment, binding: &Binding) -> UpstreamAccount<'a> {
    UpstreamAccount {
        credential: &dep.credential,
        provider: &dep.provider,
        base_url: &dep.base_url,
        headers: &dep.headers,
        identity: account_identity(binding),
    }
}

impl Executor {
    pub fn validate(
        cfg: &RuntimeConfig,
        registry: &ProviderRegistry,
        credentials: &HashSet<Arc<str>>,
    ) -> Result<(), InitError> {
        for dep in &cfg.deployments {
            if registry.get(&dep.provider).is_none() {
                return Err(InitError::UnknownProvider(dep.provider.0.clone()));
            }
            if !dep.credential.is_empty() && !credentials.contains(&dep.credential) {
                return Err(InitError::MissingCredential);
            }
        }
        Ok(())
    }

    fn shared_limits<'a>(
        shared: &mut Vec<(&'a Deployment, Arc<DeploymentLimits>)>,
        shared_caps: &mut Vec<(&'a Deployment, Vec<Arc<Window>>)>,
        local_windows: &mut Vec<(&'a Deployment, Vec<Arc<Window>>)>,
        groups: SharedQuotaGroups<'_>,
        key_windows: &HashMap<Arc<str>, Vec<Arc<Window>>>,
        guards: &HashMap<Arc<str>, AccountGuard>,
        dep: &'a Deployment,
    ) -> Arc<DeploymentLimits> {
        // Legs that authenticate only through different static credential
        // headers are different upstream accounts, so each spends its own
        // windows. They are still one route for everything that describes
        // the upstream rather than the account — a cooldown, a strike or
        // the in-flight count on one is the route's. A non-credential
        // header (an organization) is no account.
        let same_account = |other: &&Deployment| {
            request_log::account_key(&other.headers) == request_log::account_key(&dep.headers)
        };
        let same_route = |other: &&Deployment| {
            other.provider == dep.provider
                && other.credential == dep.credential
                && other.base_url == dep.base_url
                && other.upstream_model == dep.upstream_model
                && other.quota == dep.quota
                && other.shared_quota == dep.shared_quota
        };
        let route = shared
            .iter()
            .find(|(other, _)| same_route(other))
            .map(|(_, limits)| limits);
        // The same account on this route: one limit set outright.
        if let Some((_, limits)) = shared
            .iter()
            .find(|(other, _)| same_route(other) && same_account(other))
        {
            return limits.clone();
        }
        let key = key_windows
            .get(&dep.credential)
            .map_or(&[][..], Vec::as_slice);
        // Route-local quota budgets the route, not each binding variant:
        // siblings differing only in `shared_quota` draw on one local window
        // set — separate windows would double the route's allowance. Billing
        // is no part of the key either: the windows are shared, and the
        // free-leg ceiling is read per binding (`Binding::free`). The family
        // windows below stay per-binding by contrast.
        let same_local_route = |other: &&Deployment| {
            other.provider == dep.provider
                && other.credential == dep.credential
                && other.base_url == dep.base_url
                && other.upstream_model == dep.upstream_model
                && other.quota == dep.quota
                && same_account(other)
        };
        let local = match local_windows
            .iter()
            .find(|(other, _)| same_local_route(other))
        {
            Some((_, windows)) => windows.clone(),
            None => {
                // A free leg's fixed token windows are ceilings; see
                // `Window::for_leg` and `Binding::free`.
                let windows = Window::for_leg(dep.quota.clone(), true);
                local_windows.push((dep, windows.clone()));
                windows
            }
        };
        // A named shared quota is one account-wide window set: legs that bind
        // to the same group draw on it even when they serve different upstream
        // models (a provider's documented free allowance is per account, not
        // per model). Scope is the credential — or, for anonymous legs, the
        // provider plus base URL, approximating a per-IP allowance. Only the
        // windows are shared: cooldowns, strikes and inflight stay
        // per-deployment.
        let shared_group = dep.shared_quota.as_ref().map(|group| {
            let same_scope = |other: &&Deployment| {
                other.shared_quota.as_ref() == Some(group)
                    && if dep.credential.is_empty() {
                        other.credential.is_empty()
                            && other.provider == dep.provider
                            && other.base_url == dep.base_url
                    } else {
                        other.credential == dep.credential
                    }
            };
            match shared_caps.iter().find(|(other, _)| same_scope(other)) {
                Some((_, windows)) => windows.clone(),
                None => {
                    // Parse rejects dangling `shared_quota` names; a hand-built
                    // RuntimeConfig must still fail closed, never unlimited.
                    // Family caps are account-wide ceilings, so they use the
                    // hard credential variant — soft windows would admit one
                    // oversized request to an idle scope and blow the cap.
                    let windows = match groups.quotas.get(group) {
                        Some(spec) => Window::for_credential(spec.clone()),
                        // A credit pool is the whole shared constraint for
                        // its name: it has no request/token window to charge.
                        None if groups.credits.contains_key(group) => Vec::new(),
                        None => {
                            debug_assert!(
                                false,
                                "shared_quota group `{group}` missing from shared_quotas"
                            );
                            Window::for_credential(llmux_types::QuotaSpec {
                                rpm: Some(0),
                                rpd: Some(0),
                                tpm: Some(0),
                                tpd: Some(0),
                                concurrent: None,
                                fixed: vec![],
                                ..QuotaSpec::default()
                            })
                        }
                    };
                    shared_caps.push((dep, windows.clone()));
                    windows
                }
            }
        });
        // The leg's own windows lead `windows`; the rest are scopes it
        // shares, which a rebuild must not carry.
        let local_len = local.len();
        let mut windows = local;
        windows.extend(key.iter().cloned());
        if let Some(family) = shared_group {
            windows.extend(family);
        }
        // An owned subscription's guard binds every leg on its credential,
        // whatever the leg's own billing: the account is one person's. The
        // in-flight cap likewise binds every leg, whether it came from the
        // guard or a credential quota.
        let guard = guards.get(&dep.credential);
        if let Some((guard_windows, _)) = guard {
            windows.extend(guard_windows.iter().cloned());
        }
        let gate = guard.map(|(_, gate)| gate.clone());
        // The route-local windows were built once above and deduped by
        // route, so they are handed over as built; `local_len` records that
        // they, and not the shared scopes after them, are the leg's own.
        let limits = Arc::new(match route {
            // Another account's leg of a route already seen: the route's
            // cooldowns, strikes and in-flight count, this account's windows.
            Some(route) => route.on_route_of(windows, local_len, dep.quota.concurrent),
            None => DeploymentLimits::with_scoped_windows(
                windows,
                local_len,
                dep.quota.concurrent,
                gate,
            ),
        });
        shared.push((dep, limits.clone()));
        limits
    }

    fn credit_scope(dep: &Deployment) -> String {
        if dep.credential.is_empty() {
            format!("{}|{}", dep.provider.0, dep.base_url)
        } else {
            dep.credential.to_string()
        }
    }

    fn credit_ledger<'a>(
        ledgers: &mut Vec<(&'a Deployment, Arc<CreditLedger>)>,
        shared: Option<&CreditLedgers>,
        dep: &'a Deployment,
        pool: llmux_config::CreditPool,
    ) -> Arc<CreditLedger> {
        if let Some((_, ledger)) = ledgers.iter().find(|(other, _)| {
            other.shared_quota == dep.shared_quota
                && Self::credit_scope(other) == Self::credit_scope(dep)
        }) {
            return ledger.clone();
        }
        let ledger = match shared {
            Some(shared) => shared.ledger(&Self::credit_scope(dep), &pool),
            None => Arc::new(CreditLedger::new(pool)),
        };
        ledgers.push((dep, ledger.clone()));
        ledger
    }

    /// The provider reports its budget per upstream account and model, so
    /// config variants of a route (quota, shared_quota) draw on one observed
    /// window. Static headers join the identity: they can select the account
    /// (`Authorization` without a credential) or a budget under one
    /// (`OpenAI-Organization`). Splitting too finely only costs a 429 the
    /// gateway then parks on; sharing too broadly blocks an account.
    fn observed_slot<'a>(
        slots: &mut Vec<(&'a Deployment, ObservedSlot)>,
        dep: &'a Deployment,
    ) -> ObservedSlot {
        let same_upstream_route = |other: &&Deployment| {
            other.provider == dep.provider
                && other.credential == dep.credential
                && other.headers == dep.headers
                && other.base_url == dep.base_url
                && other.upstream_model == dep.upstream_model
        };
        if let Some((_, slot)) = slots.iter().find(|(other, _)| same_upstream_route(other)) {
            return slot.clone();
        }
        let slot = ObservedSlot::default();
        slots.push((dep, slot.clone()));
        slot
    }

    /// `request_log` must already be open: the server opens it before starting
    /// credential sources so a bad path fails the build before they can rotate
    /// refresh tokens.
    pub fn new(
        cfg: Arc<RuntimeConfig>,
        registry: &ProviderRegistry,
        credentials: &HashMap<Arc<str>, Arc<dyn CredentialSource>>,
        request_log: Option<RequestLog>,
    ) -> Result<Self, InitError> {
        Self::with_credit_ledgers(cfg, registry, credentials, request_log, None)
    }

    pub fn with_credit_ledgers(
        cfg: Arc<RuntimeConfig>,
        registry: &ProviderRegistry,
        credentials: &HashMap<Arc<str>, Arc<dyn CredentialSource>>,
        request_log: Option<RequestLog>,
        ledgers: Option<&CreditLedgers>,
    ) -> Result<Self, InitError> {
        Self::with_leg_state(cfg, registry, credentials, request_log, ledgers, None)
    }

    /// Like [`Executor::with_credit_ledgers`], but seeds each leg's park
    /// from `leg_state`: a `[[leg]]` row with `state = "parked"` parks its
    /// deployment until `parked_until`, or until its recovery signal when
    /// omitted. `state = "candidate"` rows are not parks and never route.
    /// `None` loads the file from the config's `leg_state_path` when one is
    /// set; a missing file is no park.
    pub fn with_leg_state(
        cfg: Arc<RuntimeConfig>,
        registry: &ProviderRegistry,
        credentials: &HashMap<Arc<str>, Arc<dyn CredentialSource>>,
        request_log: Option<RequestLog>,
        ledgers: Option<&CreditLedgers>,
        leg_state: Option<LegStateFile>,
    ) -> Result<Self, InitError> {
        // Reading from `leg_state_path` refuses what the server refuses: a
        // malformed file is an error, never a silent "no park". A missing
        // file is still no park. Unknown keys are tolerated; the server
        // reads the file itself first and reports them, so this path has
        // no one to report them to and drops them.
        let leg_state_file = match leg_state {
            Some(file) => file,
            None => match cfg.server.leg_state_path.as_deref() {
                Some(path) => LegStateFile::read_strict(path)
                    .map(|(file, _)| file)
                    .map_err(InitError::LegState)?,
                None => LegStateFile::default(),
            },
        };
        Self::validate(&cfg, registry, &credentials.keys().cloned().collect())?;
        let mut disabled = HashMap::<Arc<str>, Arc<AtomicBool>>::new();
        let mut admin_flags = HashMap::<Arc<str>, Arc<AtomicBool>>::new();
        // Deployments that reach the same upstream route draw on one provider limit.
        let mut shared_limits = Vec::<(&Deployment, Arc<DeploymentLimits>)>::new();
        // Legs bound to one named shared quota draw on one set of windows.
        let mut shared_caps = Vec::<(&Deployment, Vec<Arc<Window>>)>::new();
        // Route-local quota windows are shared across bindings on one route.
        let mut local_windows = Vec::<(&Deployment, Vec<Arc<Window>>)>::new();
        let mut observed_slots = Vec::new();
        let mut credit_ledgers = Vec::new();
        // A credential's quota is one set of windows shared by all of its deployments.
        let key_windows: HashMap<Arc<str>, Vec<Arc<Window>>> = cfg
            .credential_quotas
            .iter()
            .map(|(id, quota)| (id.clone(), Window::for_credential(quota.clone())))
            .collect();
        let mut guards: HashMap<Arc<str>, AccountGuard> = cfg
            .subscription_guards
            .iter()
            .map(|(id, guard)| {
                (
                    id.clone(),
                    (
                        Window::for_subscription_guard(guard),
                        Arc::new(Gate::new(guard.concurrent)),
                    ),
                )
            })
            .collect();
        // A credential quota's `concurrent` is one in-flight cap for the
        // account, shared by every deployment on the credential like an owned
        // subscription's gate: providers that limit concurrent requests per
        // account (for example freemodel.in) cannot be overspent by spreading
        // traffic across the account's models. Where a subscription guard
        // already caps the credential the tighter of the two applies.
        for (id, quota) in &cfg.credential_quotas {
            if let Some(cap) = quota.concurrent {
                match guards.get_mut(id) {
                    Some((_, gate)) => {
                        *gate = Arc::new(Gate::new(gate.max().min(cap)));
                    }
                    None => {
                        guards.insert(id.clone(), (Vec::new(), Arc::new(Gate::new(cap))));
                    }
                }
            }
        }
        let trips: HashMap<Arc<str>, Arc<trip::AccountTrip>> = cfg
            .subscription_guards
            .iter()
            .map(|(id, guard)| {
                (
                    id.clone(),
                    Arc::new(trip::AccountTrip::new(id.clone(), guard)),
                )
            })
            .collect();
        // A credential starts disabled when its owned subscription's trip
        // file survives from an earlier trip. A config `disabled = true` is
        // not seeded here: it is read from `config_disabled` on every check,
        // so no later write to the flag can stand in for it.
        let starts_disabled = |id: &Arc<str>| {
            cfg.subscription_guards
                .get(id)
                .is_some_and(|guard| guard.tripped())
        };
        let mut bindings = cfg
            .deployments
            .iter()
            .map(|dep| {
                let adapter = registry
                    .get(&dep.provider)
                    .ok_or_else(|| InitError::UnknownProvider(dep.provider.0.clone()))?
                    .clone();
                let credential = (!dep.credential.is_empty()).then_some(&dep.credential);
                let auth = credential
                    .map(|id| {
                        credentials
                            .get(id)
                            .cloned()
                            .ok_or(InitError::MissingCredential)
                    })
                    .transpose()?;
                let disabled = credential.map_or_else(
                    || Arc::new(AtomicBool::new(false)),
                    |id| {
                        disabled
                            .entry(id.clone())
                            .or_insert_with(|| Arc::new(AtomicBool::new(starts_disabled(id))))
                            .clone()
                    },
                );
                Ok(Binding {
                    adapter,
                    auth,
                    disabled,
                    config_disabled: credential
                        .is_some_and(|id| cfg.credential_disabled.contains(id)),
                    admin_enabled: credential.map_or_else(
                        || Arc::new(AtomicBool::new(false)),
                        |id| {
                            admin_flags
                                .entry(id.clone())
                                .or_insert_with(|| Arc::new(AtomicBool::new(false)))
                                .clone()
                        },
                    ),
                    budget_parked_until: Arc::new(AtomicU64::new(0)),
                    server_5xx_parked_until: Arc::new(AtomicU64::new(0)),
                    server_5xx_park_version: Arc::new(AtomicU64::new(0)),
                    server_5xx_park_write_lock: Arc::new(Mutex::new(())),
                    consecutive_5xx: Arc::new(AtomicU32::new(0)),
                    model_missing_parked_until: Arc::new(AtomicU64::new(0)),
                    consecutive_model_missing: Arc::new(AtomicU32::new(0)),
                    quarantine_parked_until: Arc::new(AtomicU64::new(0)),
                    automatic_park: Arc::new(Mutex::new(None)),
                    resetless_402: (matches!(dep.billing, Billing::Free | Billing::Included)
                        && !is_restricted_opencode_free_route(
                            &dep.provider,
                            dep.billing,
                            &dep.base_url,
                        ))
                    .then(Arc::default),
                    file_parked_until: Arc::new(AtomicU64::new(0)),
                    auth_parked_until: Arc::new(AtomicU64::new(0)),
                    limits: Self::shared_limits(
                        &mut shared_limits,
                        &mut shared_caps,
                        &mut local_windows,
                        SharedQuotaGroups {
                            quotas: &cfg.shared_quotas,
                            credits: &cfg.credit_pools,
                        },
                        &key_windows,
                        &guards,
                        dep,
                    ),
                    observed: Self::observed_slot(&mut observed_slots, dep),
                    credit: dep.shared_quota.as_ref().and_then(|group| {
                        cfg.credit_pools.get(group).cloned().map(|pool| {
                            Self::credit_ledger(&mut credit_ledgers, ledgers, dep, pool)
                        })
                    }),
                    key_peers: Arc::default(),
                    trip: trips.get(&dep.credential).cloned(),
                    stats: cfg.server.dashboard_key.is_some().then(Arc::default),
                    free: dep.billing == Billing::Free
                        && !is_restricted_opencode_free_route(
                            &dep.provider,
                            dep.billing,
                            &dep.base_url,
                        ),
                })
            })
            .collect::<Result<Box<[_]>, _>>()?;
        let mut by_key = HashMap::<&str, Vec<Arc<DeploymentLimits>>>::new();
        for (dep, binding) in cfg.deployments.iter().zip(bindings.iter()) {
            if !dep.credential.is_empty() {
                let peers = by_key.entry(&dep.credential).or_default();
                if !peers.iter().any(|peer| Arc::ptr_eq(peer, &binding.limits)) {
                    peers.push(binding.limits.clone());
                }
            }
        }
        for (dep, binding) in cfg.deployments.iter().zip(bindings.iter_mut()) {
            if let Some(peers) = by_key.get(&*dep.credential) {
                binding.key_peers = peers
                    .iter()
                    .filter(|peer| !Arc::ptr_eq(peer, &binding.limits))
                    .cloned()
                    .collect();
            }
        }
        // One park representation: the state file's parked rows land in
        // the same slot `park_budget_guard` and `budget_parked_until`
        // use, so routing and `deployment_available` agree.
        Self::install_file_parks(
            &bindings,
            &cfg.deployments,
            &leg_state_file,
            cfg.server.leg_state_path.as_deref(),
        );
        // Free-limit ledgers (G6): one per `[[ledger]]` row. A deployment
        // draws on the row naming it, else its `shared_quota` family (the
        // existing grouping key: no second one), else its credential.
        let ledgers: Box<[Arc<free_ledger::Ledger>]> = leg_state_file
            .ledger
            .iter()
            .map(|row| {
                Arc::new(free_ledger::Ledger::at(
                    row.id.as_str(),
                    &row.ledger,
                    row.used,
                    cfg.server.ledger_recheck,
                    row.window_start,
                    row.checked_in_window,
                    SystemTime::now(),
                ))
            })
            .collect();
        let ledger_of: Box<[Option<usize>]> = cfg
            .deployments
            .iter()
            .map(|dep| {
                ledgers
                    .iter()
                    .position(|ledger| ledger.scope.as_str() == dep.id.as_ref())
                    .or_else(|| {
                        dep.shared_quota.as_ref().and_then(|family| {
                            ledgers
                                .iter()
                                .position(|ledger| family.as_ref() == ledger.scope)
                        })
                    })
                    .or_else(|| {
                        (!dep.credential.is_empty()).then(|| {
                            ledgers
                                .iter()
                                .position(|ledger| dep.credential.as_ref() == ledger.scope)
                        })?
                    })
            })
            .collect();
        // Each ledger parks its legs through their own park slots.
        for (idx, meter) in ledger_of.iter().enumerate() {
            if let Some(meter) = meter {
                ledgers[*meter].cover(
                    Arc::clone(&bindings[idx].budget_parked_until),
                    &cfg.deployments[idx].id,
                );
            }
        }
        // A leg parked at 90% whose ledger is still past the line stays
        // parked across a restart: the park is re-seeded to the reset that
        // ends the window the file's `used` belongs to (`window_start`), and
        // usage before that reset is the file's `used`. A window whose
        // reset has passed is over: the park then lasts one re-check
        // interval and the first tick releases it. A `[[leg]]` row parked
        // for a longer time is kept.
        for ledger in ledgers.iter() {
            if ledger.at_park() {
                ledger.reseed_park(SystemTime::now());
            }
        }
        // A credential without deployments is still manageable: keep a
        // flag for every configured credential, not only deployed ones.
        for id in credentials.keys() {
            disabled
                .entry(id.clone())
                .or_insert_with(|| Arc::new(AtomicBool::new(starts_disabled(id))));
        }

        let orders = cfg
            .models
            .iter()
            .enumerate()
            .map(|(model_idx, model)| {
                let has_restricted_free_route = cfg.deployment_candidates(model_idx).any(|idx| {
                    let dep = &cfg.deployments[idx.0 as usize];
                    is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
                });
                let routable_deployments: Vec<DeploymentIdx> = model
                    .deployments
                    .iter()
                    .copied()
                    .filter(|idx| {
                        let dep = &cfg.deployments[idx.0 as usize];
                        !is_restricted_opencode_free_route(
                            &dep.provider,
                            dep.billing,
                            &dep.base_url,
                        ) && !(has_restricted_free_route
                            && dep.fallback
                            && dep.billing == Billing::Billed)
                    })
                    .collect();
                let mut start = 0;
                let groups = routable_deployments
                    .chunk_by(|a, b| {
                        cfg.deployments[a.0 as usize].priority
                            == cfg.deployments[b.0 as usize].priority
                    })
                    .map(|group| {
                        let end = start + group.len();
                        let range = start..end;
                        start = end;
                        range
                    })
                    .collect();
                ModelOrder {
                    next: AtomicUsize::new(0),
                    routable_deployments: routable_deployments.into_boxed_slice(),
                    groups,
                    has_restricted_free_route,
                    min_context: cfg
                        .deployment_candidates(model_idx)
                        .filter_map(|idx| cfg.deployments[idx.0 as usize].max_context)
                        .min()
                        .unwrap_or(u32::MAX),
                    has_unknown_free: cfg.deployment_candidates(model_idx).any(|idx| {
                        let dep = &cfg.deployments[idx.0 as usize];
                        dep.billing == Billing::Free
                            && !is_restricted_opencode_free_route(
                                &dep.provider,
                                dep.billing,
                                &dep.base_url,
                            )
                            && !free_allowance_stated_for(&cfg, dep)
                    }),
                }
            })
            .collect();

        let connector = llmux_types::https_connector();
        let mut builder = Client::builder(TokioExecutor::new());
        builder
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .retry_canceled_requests(false);
        let leg_state_path = cfg.server.leg_state_path.clone();
        let observed_models = observed_models_from(leg_state_path.as_deref());
        // Read before `cfg` moves into the struct.
        let ledger_recheck = cfg.server.ledger_recheck;
        Ok(Self {
            catch_all_stats: cfg.server.dashboard_key.is_some().then(Default::default),
            cfg,
            bindings,
            orders,
            admin_enabled: admin_flags,
            credentials: disabled,
            trips,
            devin_catalog: Arc::new(LiveModels::default()),
            http: builder.build(connector),
            request_log: request_log.map(Arc::new),
            leg_state_file: Arc::new(ArcSwap::from_pointee(leg_state_file)),
            leg_state_path,
            observed_models,
            ledgers,
            ledger_index: ledger_of,
            ledger_recheck,
            free_5xx_park: FREE_5XX_PARK_FOR,
            free_model_missing_park: FREE_MODEL_MISSING_PARK_FOR,
        })
    }

    /// Use the process catalog. A loaded catalog skips a `devin_acp` deployment
    /// whose upstream id is absent, the same way a cooldown does.
    pub fn set_devin_catalog(&mut self, catalog: Arc<LiveModels>) {
        self.devin_catalog = catalog;
    }

    /// The resolved leg state file the gateway writes runtime park rows to.
    /// The server sets it because it owns the default (next to the config
    /// file); `None` writes nothing. The names discovered legs answered
    /// under are remembered beside it, so setting the path re-reads them.
    pub fn set_leg_state_path(&mut self, path: std::path::PathBuf) {
        self.observed_models = observed_models_from(Some(&path));
        // The build may have read the file before the path had a name (the
        // server's default path): seed the history from the file the build
        // holds, now that this process knows which file it writes to. A
        // success before the first poll then resets the lapsed window it
        // proves stale instead of renewing it.
        let file = self.leg_state_file.load_full();
        Self::seed_auth_history(&file, &path);
        self.leg_state_path = Some(path);
    }

    /// Carry runtime usage from the executor a reload replaces onto the one
    /// it builds: the spent fixed-window budget of catalog-discovered legs,
    /// the consecutive 5xx streak of free and included legs, and the live
    /// auth park of the same leg, credential and state file. A catalog
    /// re-poll or an operator reload rebuilds both from the config, but the
    /// rebuild itself is not an upstream outcome: without the carry, a
    /// package that states a daily cap hands out a fresh allowance on every
    /// rebuild, and a repeatedly failing free leg can escape its automatic
    /// park whenever routing rebuilds before the streak reaches its
    /// threshold. Only legs the new config marks as catalog-discovered carry
    /// window usage, so a written leg keeps today's behaviour; the windows
    /// themselves decide whether the cap, anchor and window index still
    /// match.
    ///
    /// A discovered leg's id is built from the catalog prefix and alias, so it
    /// survives an account swap: an operator who points the same catalog at
    /// another credential reloads onto the same leg id, and the previous
    /// account's usage belongs to it. The carry therefore also requires the
    /// same upstream account — credential name, account identity, provider and
    /// the endpoint the base URL reaches — and, for a 5xx streak, the same
    /// upstream model; a leg that names a different one starts fresh.
    pub fn adopt_runtime_usage(&mut self, previous: &Executor) {
        let now = Instant::now();
        // The rebuilt executor starts from the state file its build read.
        // Before adopting the prior in-memory automatic slots, confirm the
        // file again under its writer lock: a row absent there was either
        // never committed or dropped by hand. The lock also keeps a queued
        // commit from landing between this read and the decision.
        // Both automatic free-leg parks (a run of 5xx and a run of
        // missing-model refusals) commit through the file, so a live deadline
        // in either slot owes the file the same confirmation before the carry.
        let has_automatic_park = previous.bindings.iter().any(|binding| {
            binding.server_5xx_parked_until.load(Ordering::Relaxed) != 0
                || binding.model_missing_parked_until.load(Ordering::Relaxed) != 0
                || binding.quarantine_parked_until.load(Ordering::Relaxed) != 0
                || binding
                    .automatic_park
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .is_some()
        });
        // The automatic channels are handed off through one state file: the
        // streak's park commits there, and that file's rows own its recovery.
        // A reload pointing at another file must not inherit it — none of the
        // first file's rows committed there, so the carried park could be
        // neither owned nor released. Both executors having no state file is
        // the memory-only channel this carry exists for.
        let same_state_domain = self.leg_state_path == previous.leg_state_path;
        let same_state_path =
            has_automatic_park && self.leg_state_path.is_some() && same_state_domain;
        let mut confirmed_file = None;
        let _adopt_lock = if same_state_path {
            let path = self.leg_state_path.as_deref().expect("checked above");
            match llmux_types::leg_state::leg_state_read_lock(path) {
                Ok(Some(lock)) => {
                    if let Ok((fresh, _)) = LegStateFile::read_strict(path) {
                        confirmed_file = Some(fresh);
                    }
                    Some(lock)
                }
                _ => None,
            }
        } else {
            None
        };
        for (dep, binding) in self.cfg.deployments.iter().zip(self.bindings.iter_mut()) {
            let Some(index) = previous
                .cfg
                .deployments
                .iter()
                .position(|other| other.id == dep.id)
            else {
                continue;
            };
            let Some(previous_binding) = previous.bindings.get(index) else {
                continue;
            };
            let previous_dep = &previous.cfg.deployments[index];
            if !upstream_account(dep, binding)
                .same_as(&upstream_account(previous_dep, previous_binding))
            {
                continue;
            }
            if self.cfg.is_discovered_leg(&dep.id) {
                binding
                    .limits
                    .adopt_fixed_usage(&previous_binding.limits, now);
            }
            if same_state_domain {
                // The auth park is the credential's live outcome, not one
                // routing generation's. A request already in flight through
                // the rebuild can observe a fatal refusal after the reload's
                // read and commit a row only this process's writer sees; with
                // polling off nothing later reads the file. Sharing the slot
                // lets that commit close the serving generation too, the way
                // the 5xx slot is shared. The file stays the authority: the
                // reload's own apply reconciles the shared slot with its rows,
                // so a park the file no longer holds is released, and a write
                // still queued in the lane is kept.
                let shared = Arc::clone(&previous_binding.auth_parked_until);
                shared.fetch_max(
                    binding.auth_parked_until.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                binding.auth_parked_until = shared;
            }
            if same_state_domain
                && matches!(dep.billing, Billing::Free | Billing::Included)
                && matches!(previous_dep.billing, Billing::Free | Billing::Included)
                && dep.upstream_model == previous_dep.upstream_model
            {
                // The streak and the park it trips are facts of the upstream
                // leg, not of one routing generation. Share only that outcome
                // channel: a budget guard or free-ledger park belongs to the
                // generation that measured it. Then a request already in
                // flight through the rebuild still resets or extends the
                // count — and parks the serving generation when it crosses
                // the threshold — when it lands on the prior executor.
                binding.consecutive_5xx = Arc::clone(&previous_binding.consecutive_5xx);
                binding.server_5xx_parked_until =
                    Arc::clone(&previous_binding.server_5xx_parked_until);
                binding.consecutive_model_missing =
                    Arc::clone(&previous_binding.consecutive_model_missing);
                binding.model_missing_parked_until =
                    Arc::clone(&previous_binding.model_missing_parked_until);
                binding.server_5xx_park_version =
                    Arc::clone(&previous_binding.server_5xx_park_version);
                binding.server_5xx_park_write_lock =
                    Arc::clone(&previous_binding.server_5xx_park_write_lock);
                // The quarantine and its repeat evidence are outcomes of the
                // same leg, so they are shared like the slots above: a
                // request in flight through the rebuild still quarantines the
                // serving generation, and its success still releases it.
                let shared = Arc::clone(&previous_binding.quarantine_parked_until);
                shared.fetch_max(
                    binding.quarantine_parked_until.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                binding.quarantine_parked_until = shared;
                binding.automatic_park = Arc::clone(&previous_binding.automatic_park);
                if let (Some(path), Some(file)) =
                    (self.leg_state_path.as_deref(), confirmed_file.as_ref())
                {
                    // A reasonless row that names another upstream model is
                    // the retired target's park, exactly as it is for the
                    // build and for a poll: this confirmation must not resign
                    // it onto the corrected leg.
                    let row = file
                        .leg(dep.id.as_ref())
                        .filter(|row| Self::automatic_park_applies(row, dep));
                    // The file confirmed here is newer than the build's: a
                    // quarantine it now holds is installed, unless this
                    // process's writer still owes the file a row.
                    if !server_5xx_write_pending(path, dep.id.as_ref()) {
                        let quarantine = row
                            .filter(|row| row.quarantine)
                            .map_or(0, |_| epoch_nanos(park_until(None)));
                        binding
                            .quarantine_parked_until
                            .store(quarantine, Ordering::Relaxed);
                    }
                    if let Some(row) = row.filter(|row| row.park_reason().is_none()) {
                        Self::seed_automatic_park(binding, row, dep);
                    }
                    // The shared slot is the handoff for outcomes not yet
                    // represented in the file. Once the latest row has
                    // committed the file is the authority: the slot
                    // converges to a reasonless row's end, a legacy auth
                    // row keeps it, and its absence is the recovery. Keep
                    // the shared Arc either way so a later outcome on the
                    // retired executor still parks this generation.
                    reconcile_file_backed_server_5xx_park(path, dep.id.as_ref(), binding, row);
                }
            }
        }
    }

    /// Record a spent balance on a leg in the runtime leg state file: a
    /// `parked` row with reason `balance_402`, keyed by the deployment id
    /// and carrying the upstream model id, ending when the cooldown the
    /// gateway applied ends. No path writes nothing; a file that cannot be
    /// read or written is reported, never fatal to the request, which
    /// already has its answer. The row's end only ever moves later.
    fn record_balance_spent(&self, id: &str, upstream_model: &str, until: Option<SystemTime>) {
        self.record_park(id, upstream_model, ParkReason::Balance402, until);
    }

    /// Write one park row through the runtime writer, under the merge rule
    /// that a shorter park never replaces a longer one already in the file.
    fn record_park(
        &self,
        id: &str,
        upstream_model: &str,
        reason: ParkReason,
        until: Option<SystemTime>,
    ) {
        if let Some(writer) = self.balance_spent_writer() {
            writer.record(id, upstream_model, reason, until);
        }
    }

    /// Park one leg after a 402 whose body carries the free-tier quota
    /// metric: the free tier does not serve this model on this key, or its
    /// free allowance is spent. Only this leg parks, for a re-check; the
    /// credential's other legs are untouched. The ledger's reason record
    /// is kept so the doctor can show why, and it is the free-tier reason,
    /// not a spent balance, so the two are told apart in the state file.
    pub fn park_free_tier_refused(&self, dep: &llmux_types::Deployment, upstream_model: &str) {
        let now = SystemTime::now();
        let until = Some(now + self.ledger_recheck);
        self.park_deployment(&dep.id, ParkReason::FreeTierRefused, until);
        self.record_park(&dep.id, upstream_model, ParkReason::FreeTierRefused, until);
        if let Some(idx) = self
            .cfg
            .deployments
            .iter()
            .position(|other| other.id == dep.id)
        {
            if let Some(meter) = self.ledger_index[idx] {
                self.ledgers[meter].set_reason(dep.id.as_ref(), ParkReason::FreeTierRefused, now);
            }
        }
    }

    /// Record a 5xx park of a free leg in the runtime leg state file: a
    /// `parked` row with reason `server_5xx`, ending when the park ends.
    /// Same writer and same merge rule as the spent-balance row: a shorter
    /// park never replaces a longer one already in the file.
    fn record_5xx_park(&self, id: &str, upstream_model: &str, until: SystemTime) {
        if let Some(writer) = self.balance_spent_writer() {
            writer.record(id, upstream_model, ParkReason::Server5xx, Some(until));
        }
    }

    /// Record a missing-model park of a free leg in the runtime leg state
    /// file: a `parked` row ending when the park ends, written without the
    /// reason like the 5xx row (see `write_batch`), so its `state` and
    /// `parked_until` alone park the leg until the same instant in every
    /// build. Same writer and same merge rule as the
    /// spent-balance row: a shorter park never replaces a longer one already
    /// in the file.
    fn record_model_missing_park(&self, id: &str, upstream_model: &str, until: SystemTime) {
        if let Some(writer) = self.balance_spent_writer() {
            writer.record(id, upstream_model, ParkReason::ModelMissing, Some(until));
        }
    }

    /// Record a quarantine of a free leg in the runtime leg state file: the
    /// automatic missing-model park a later one repeated, with the marker
    /// and with no end. Registered before the in-memory slot is published,
    /// as the timed automatic parks are.
    fn record_quarantine_park(&self, id: &str, upstream_model: &str) {
        if let Some(writer) = self.balance_spent_writer() {
            writer.record_quarantine(id, upstream_model);
        }
    }

    /// Whether this leg's last automatic park was on the same upstream model
    /// and its own window has already run out. A new automatic park now
    /// would be the second one with no success between the two, which is
    /// what a quarantine records. The window condition keeps two threshold
    /// crossings that land in the same millisecond a first park and a timed
    /// one, so concurrent attempts cannot quarantine a leg whose window was
    /// never actually waited out.
    pub fn automatic_park_repeats(&self, dep: &Deployment, now: SystemTime) -> bool {
        let Some(idx) = self.binding_index(dep.id.as_ref()) else {
            return false;
        };
        let cell = self.bindings[idx]
            .automatic_park
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        cell.as_ref().is_some_and(|park| {
            park.upstream_model.as_ref() == dep.upstream_model.as_ref()
                && park.window_end.is_none_or(|end| now >= end)
        })
    }

    /// Record a leg whose upstream says its model is gone (HTTP 410, or an
    /// answer the provider states is model_not_found) in the runtime leg
    /// state file: a parked row with reason gone and no end, because only
    /// a catalog relist (or an operator dropping the row) revives it.
    fn record_gone(&self, id: &str, upstream_model: &str) {
        self.record_operator_park(id, upstream_model, ParkReason::Gone);
    }

    /// Record a leg whose only recovery is an operator in the runtime leg
    /// state file: a parked row with `reason` and no end, because no timer
    /// and no provider signal revives it. The in-memory park goes in the
    /// file's slot, the same one a poll clears when the row leaves the
    /// file: the budget guard's slot would keep the leg parked for the
    /// life of the process, which is the one thing the row's recovery
    /// signal cannot end. Same writer and same merge rule as the
    /// spent-balance row: a park already in the file with a later end is
    /// never shortened.
    fn record_operator_park(&self, id: &str, upstream_model: &str, reason: ParkReason) {
        if let Some(idx) = self.binding_index(id) {
            self.bindings[idx]
                .file_parked_until
                .fetch_max(epoch_nanos(park_until(None)), Ordering::Relaxed);
        }
        if let Some(writer) = self.balance_spent_writer() {
            writer.record(id, upstream_model, reason, None);
        }
    }

    /// Judge a successful free leg's own answer. The leg stands for the one
    /// upstream model id it is registered as: an answer that reports a
    /// different model means the alias now serves something else, so the
    /// leg parks until an operator reviews it (fail-closed). Only a
    /// readable report counts: absent, empty, non-string or unparseable
    /// evidence parks nothing. A catch-all (`upstream_model = "*"`) and a
    /// billed or included leg are not judged, and the buyer's answer is
    /// never changed.
    fn note_reported_model(&self, dep: &Deployment, reported: Option<&str>) {
        if dep.billing != Billing::Free || dep.upstream_model.as_ref() == "*" {
            return;
        }
        let Some(reported) = reported else {
            return;
        };
        // A discovered leg is registered under a catalog alias, and no
        // catalog publishes the name the upstream answers under: its own
        // first success is that evidence. The name is remembered (on disk
        // too) and every later answer is judged against it, so the first
        // success cannot park the leg while a name that changes later still
        // does. A written leg keeps the id in its config as its identity.
        let discovered = self
            .cfg
            .is_discovered_leg(dep.id.as_ref())
            .then(|| self.pin_observed_model(dep.id.as_ref(), reported));
        let registered = discovered.as_deref().unwrap_or(dep.upstream_model.as_ref());
        if names_registered_model(registered, reported) {
            return;
        }
        self.record_operator_park(
            dep.id.as_ref(),
            dep.upstream_model.as_ref(),
            ParkReason::CanonicalDrift,
        );
    }

    /// The name a discovered leg's answers stand for: the remembered one
    /// when the leg was seen before, else the name this answer reports,
    /// remembered now. The file beside the leg state file is the memory that
    /// outlives the process; one bounded read-and-write per leg, once, on
    /// its first readable answer. A file that cannot be written falls back
    /// to the process's own memory and says so, never parking the leg for
    /// it: the next run pins again.
    fn pin_observed_model(&self, id: &str, reported: &str) -> Arc<str> {
        {
            let pins = self
                .observed_models
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(pin) = pins.get(id) {
                return Arc::clone(pin);
            }
        }
        let model = match self
            .leg_state_path
            .as_deref()
            .map(llmux_types::observed_models::path_for)
        {
            Some(path) => match llmux_types::observed_models::remember(&path, id, reported) {
                Ok(model) => model,
                Err(err) => {
                    eprintln!(
                        "llmux: could not remember the model {id} answered under in {} ({err})",
                        path.display()
                    );
                    reported.to_owned()
                }
            },
            None => reported.to_owned(),
        };
        let mut pins = self
            .observed_models
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        Arc::clone(
            pins.entry(Arc::from(id))
                .or_insert_with(|| Arc::from(model.as_str())),
        )
    }

    /// The writer for a spent balance, owned by a stream that outlives the
    /// executor borrow; `None` when the build names no file.
    fn balance_spent_writer(&self) -> Option<BalanceSpentWriter> {
        self.leg_state_path.clone().map(|path| BalanceSpentWriter {
            path,
            lanes: park_lanes(),
        })
    }

    /// Queue the recovery a success on `id`'s `credential` proved: the write
    /// drops the key's lapsed rows and opens the live auth slots of every
    /// leg the key covers when no row remains, so the routing process does
    /// not wait for a poll that may be turned off. Only a key this process
    /// knows holds a timed row pays for the write.
    fn record_auth_recovery_if_historic(&self, id: &str, credential: &str) -> bool {
        let Some(writer) = self.balance_spent_writer() else {
            return false;
        };
        let slots = self
            .cfg
            .deployments
            .iter()
            .enumerate()
            .filter(|(_, dep)| dep.credential.as_ref() == credential)
            .map(|(idx, dep)| {
                (
                    dep.id.to_string(),
                    Arc::clone(&self.bindings[idx].auth_parked_until),
                )
            })
            .collect();
        writer.record_auth_recovery_if_historic(id, credential, slots)
    }

    fn devin_upstream_missing(&self, dep: &Deployment) -> bool {
        dep.provider.0.as_ref() == provider::DEVIN_ACP
            && self
                .devin_catalog
                .get()
                .is_some_and(|ids| !ids.contains(dep.upstream_model.as_ref()))
    }

    /// Whether a deployment can admit a request costing `needed` in `format`
    /// right now, applying the same disabled, parked, expired,
    /// Whether a free leg's allowance is stated well enough to rank it in
    /// the stated tier for free-only traffic: a token or priced spend cap
    /// counted on the leg, its credential, or its shared group, or a credit
    /// pool with a budget the leg draws on, no expiry already passed, and,
    /// on a leg a ledger meters, an account confirmed to qualify for the offer.
    pub fn free_allowance_known(&self, idx: DeploymentIdx, now: SystemTime) -> bool {
        let idx = index(idx);
        let dep = &self.cfg.deployments[idx];
        dep.billing == Billing::Free
            && !is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
            && llmux_types::effective_expiry(dep).is_none_or(|end| now < end)
            && self.free_allowance_stated_for(dep)
            // A leg a ledger meters lends free-only traffic an allowance
            // only while the account is confirmed to meet the offer's
            // terms: an unconfirmed, or refused, account has no free
            // offer to lend, whatever the leg's config says.
            && self
                .ledger_of(dep.id.as_ref())
                .is_none_or(|ledger| ledger.account_qualifies())
    }

    fn free_allowance_stated_for(&self, dep: &Deployment) -> bool {
        free_allowance_stated_for(&self.cfg, dep)
    }

    /// Whether a free leg's ledger confirms that its account qualifies for
    /// the offer. A leg without a ledger has no account requirement to
    /// confirm; a non-free leg does not use the free-offer check.
    pub fn free_account_qualifies(&self, idx: DeploymentIdx) -> bool {
        let dep = &self.cfg.deployments[index(idx)];
        dep.billing != Billing::Free
            || self
                .ledger_of(dep.id.as_ref())
                .is_none_or(|ledger| ledger.account_qualifies())
    }

    /// stale-upstream, context-fit, cooldown, quota, credit, concurrency, and
    /// format gates routing applies before `Send`. The probe is read-only: it
    /// charges no quota, reserves no credit, and takes no concurrency permit.
    pub fn deployment_available(
        &self,
        idx: DeploymentIdx,
        format: InboundFormat,
        needed: u64,
    ) -> bool {
        self.deployment_available_for(idx, format, needed, false)
    }

    /// [`deployment_available`](Self::deployment_available) for one view:
    /// buyer traffic reads every park, and probe traffic is exempt from the
    /// quarantine alone, so a quarantined leg is still swept and the sweep's
    /// success can release it.
    pub fn deployment_available_for(
        &self,
        idx: DeploymentIdx,
        format: InboundFormat,
        needed: u64,
        probe: bool,
    ) -> bool {
        let idx = index(idx);
        let dep = &self.cfg.deployments[idx];
        let binding = &self.bindings[idx];
        if binding.closed()
            || binding
                .credit
                .as_ref()
                .is_some_and(|credit| credit.denial().is_some())
            || binding.parked_until(SystemTime::now(), probe).is_some()
            || binding.limits.not_provisioned()
            || binding.adapter.supports(format) == Support::No
            || self
                .leg_expiry(dep)
                .is_some_and(|end| SystemTime::now() >= end)
            || self.devin_upstream_missing(dep)
            || !fits_context(dep, needed)
        {
            return false;
        }
        let now = Instant::now();
        binding.available_at(now, needed, probe) == now
    }

    /// Park every deployment on the guard's credential plus its listed extra
    /// deployments until `until`. Returns how many deployments the call
    /// covers. A later reset never shortens an existing park; a park until a
    /// real instant lapses on its own once `until` passes, while the
    /// closed-until-read park leaves only through `release_budget_guard`.
    pub fn park_budget_guard(&self, guard: &BudgetGuard, until: SystemTime) -> usize {
        let until = epoch_nanos(until);
        let mut parked = 0;
        for (dep, binding) in self.cfg.deployments.iter().zip(self.bindings.iter()) {
            if dep.credential == guard.credential || guard.deployments.contains(&dep.id) {
                binding
                    .budget_parked_until
                    .fetch_max(until, Ordering::Relaxed);
                parked += 1;
            }
        }
        parked
    }

    /// Replace the closed-until-read park on the guard's deployments with
    /// `until` (zero opens them), once a read succeeded. Only the park a
    /// failed or missing read installed is replaced; a park until a real
    /// instant, decided by this or another guard on the same deployments,
    /// stays unless it ends no later than `until`. Returns how many
    /// deployments changed.
    pub fn release_budget_guard(&self, guard: &BudgetGuard, until: SystemTime) -> usize {
        let until = epoch_nanos(until);
        let closed = epoch_nanos(crate::budget_guard::closed_until_read());
        let mut released = 0;
        for (dep, binding) in self.cfg.deployments.iter().zip(self.bindings.iter()) {
            if dep.credential == guard.credential || guard.deployments.contains(&dep.id) {
                let current = binding.budget_parked_until.load(Ordering::Relaxed);
                let replaceable = current == closed || (current > 0 && current <= until);
                if replaceable
                    && binding
                        .budget_parked_until
                        .compare_exchange(current, until, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    released += 1;
                }
            }
        }
        released
    }

    /// When the deployment's budget park ends, if one is active at `now`.
    pub fn budget_parked_until(&self, deployment: &str, now: SystemTime) -> Option<SystemTime> {
        self.cfg
            .deployments
            .iter()
            .position(|dep| dep.id.as_ref() == deployment)
            .and_then(|idx| self.bindings[idx].budget_parked_until(now))
    }

    /// Park one deployment until `until`, or until its recovery signal when
    /// `until` is `None`. The reason chooses the owner's slot: auth, the
    /// automatic free-leg 5xx park, or the shared budget slot. Every slot is
    /// part of the instant `budget_parked_until` reports.
    /// A later call never shortens a park already set for longer. Returns
    /// false for an unknown deployment id, and for a candidate marker
    /// (`CorrectionToFree`, `OutOfSubstitutionRange`): a candidate is not a
    /// park, in every build, so the slot is left untouched.
    pub fn park_deployment(&self, id: &str, reason: ParkReason, until: Option<SystemTime>) -> bool {
        if matches!(
            reason,
            ParkReason::CorrectionToFree | ParkReason::OutOfSubstitutionRange
        ) {
            return false;
        }
        let until = park_until(until);
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                if reason == ParkReason::Server5xx {
                    // Publication and file-backed release share one critical
                    // section. The version increments for every threshold
                    // outcome, even when `fetch_max` leaves the deadline
                    // unchanged because the prior park ends later.
                    let _write = binding
                        .server_5xx_park_write_lock
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    binding
                        .server_5xx_park_version
                        .fetch_add(1, Ordering::SeqCst);
                    binding
                        .server_5xx_parked_until
                        .fetch_max(epoch_nanos(until), Ordering::Relaxed);
                    return true;
                }
                if reason == ParkReason::ModelMissing {
                    // The missing-model park shares the automatic parks'
                    // write critical section and outcome version with the 5xx
                    // path: a file-backed release must never clear an outcome
                    // it has not seen, and the file holds one reasonless row
                    // per leg whichever automatic park wrote it last.
                    let _write = binding
                        .server_5xx_park_write_lock
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    binding
                        .server_5xx_park_version
                        .fetch_add(1, Ordering::SeqCst);
                    binding
                        .model_missing_parked_until
                        .fetch_max(epoch_nanos(until), Ordering::Relaxed);
                    Self::note_automatic_park(binding, &self.cfg.deployments[idx], Some(until));
                    return true;
                }
                // An auth park is about the credential and has its own
                // slot: it ends when an admin re-enables the credential or
                // its row leaves the file, and never shortens or extends a
                // budget, balance or check-in park on the same leg.
                let slot = match reason {
                    ParkReason::Auth => &binding.auth_parked_until,
                    _ => &binding.budget_parked_until,
                };
                slot.fetch_max(epoch_nanos(until), Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Quarantine a leg: the automatic missing-model park that a later one
    /// repeated with no success between the two. Buyers stop reaching the
    /// leg until a real success releases it (see the `Effect::Respond`
    /// branch), while probe traffic still does, so that success can arrive.
    /// The park lives in its own slot and names no end; the timed automatic
    /// slots are left to their own outcomes. Returns false for an unknown
    /// deployment.
    pub fn quarantine_deployment(&self, id: &str) -> bool {
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                let dep = &self.cfg.deployments[idx];
                // Publication shares the timed automatic parks' critical
                // section and outcome version: the file holds one reasonless
                // row per leg, and a file-backed release must never clear an
                // outcome it has not seen.
                let _write = binding
                    .server_5xx_park_write_lock
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                binding
                    .server_5xx_park_version
                    .fetch_add(1, Ordering::SeqCst);
                binding
                    .quarantine_parked_until
                    .store(epoch_nanos(park_until(None)), Ordering::Relaxed);
                Self::note_automatic_park(binding, dep, None);
                true
            }
            None => false,
        }
    }

    /// A real success on this leg ends its quarantine and the automatic park
    /// history behind it: the slots are cleared now and the removal of the
    /// leg's automatic row for this model is queued, so a restart cannot
    /// rebuild a quarantine from a row the success already answered. The
    /// success is the only release; a reasoned row (a person's decision) and
    /// another model's row are not touched. Costs nothing on a leg that
    /// never parked automatically.
    fn release_quarantine(&self, dep: &Deployment, binding: &Binding) {
        let quarantine = binding.quarantine_parked_until.load(Ordering::Relaxed);
        let evidence = binding
            .automatic_park
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
            .is_some();
        if quarantine == 0 && !evidence {
            return;
        }
        if quarantine != 0 {
            // The timed automatic slots hold older evidence of the same leg,
            // which this success answers too. The critical section is the one
            // their publication shares, so a threshold crossing that lands
            // after this decision is not erased by it: it bumps the version
            // and re-parks the leg.
            let _write = binding
                .server_5xx_park_write_lock
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            binding
                .server_5xx_park_version
                .fetch_add(1, Ordering::SeqCst);
            binding.quarantine_parked_until.store(0, Ordering::Relaxed);
            binding.server_5xx_parked_until.store(0, Ordering::Relaxed);
            binding
                .model_missing_parked_until
                .store(0, Ordering::Relaxed);
        }
        if let Some(writer) = self.balance_spent_writer() {
            writer.clear_automatic(dep.id.as_ref(), dep.upstream_model.as_ref());
        }
    }

    /// Clear every park on a deployment, the file's and the budget
    /// guard's, the ledger's and a spent balance's alike: its recovery
    /// signal arrived, or an operator revived it by hand. Config
    /// `disabled = true` is not a park and is never touched, so the state
    /// file can never enable what the config disables: on a
    /// config-disabled (or tripped, or expired) leg the park slots are
    /// cleared but the call returns false, because nothing revived. Returns
    /// false when the deployment is unknown or was not parked.
    pub fn recover_deployment(&self, id: &str) -> bool {
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                let was = binding.budget_parked_until.swap(0, Ordering::Relaxed);
                // The two automatic free-leg parks share one write critical
                // section with their file-backed release, so one recovery
                // clears both outcomes as one decision.
                let (server_5xx, model_missing, quarantine) = {
                    let _write = binding
                        .server_5xx_park_write_lock
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    (
                        binding.server_5xx_parked_until.swap(0, Ordering::Relaxed),
                        binding
                            .model_missing_parked_until
                            .swap(0, Ordering::Relaxed),
                        binding.quarantine_parked_until.swap(0, Ordering::Relaxed),
                    )
                };
                binding
                    .automatic_park
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .take();
                let file = binding.file_parked_until.swap(0, Ordering::Relaxed);
                let auth = binding.auth_parked_until.swap(0, Ordering::Relaxed);
                (was > 0
                    || server_5xx > 0
                    || model_missing > 0
                    || quarantine > 0
                    || file > 0
                    || auth > 0)
                    && !binding.closed()
            }
            None => false,
        }
    }

    /// When this leg's free offer ends: the config's `free_until` or
    /// `expires_at` (the earlier), else the `free_until` of its leg state
    /// row, which the discovery overlay writes from the provider's own
    /// `expiration_date`. `None` when neither is known.
    ///
    /// One reader for routing, `deployment_available`, `leg_state` and the
    /// trip observer, so they all close the leg at the same instant.
    pub fn leg_expiry(&self, dep: &Deployment) -> Option<SystemTime> {
        let state_file = self.leg_state_file.load();
        llmux_types::leg_free_until(dep, state_file.leg(&dep.id))
            .map(|free_until| match dep.expires_at {
                Some(expires_at) => expires_at.min(free_until),
                None => free_until,
            })
            .or(dep.expires_at)
    }

    /// Whether a file row's park belongs to the leg as it is configured now.
    /// A reasonless row is the automatic free-leg park (a run of 5xx, or a run
    /// of missing-model refusals), and it records the upstream model that
    /// produced it. A leg reloaded onto another upstream model is another
    /// target, so the retired target's park is not its own. Any other parked
    /// row carries its own reason (operator, auth, balance, drift, free-tier)
    /// and is matched by leg id alone, as before.
    fn automatic_park_applies(row: &llmux_types::LegRow, dep: &Deployment) -> bool {
        // A quarantine is one upstream target's evidence and it names no
        // end: a leg reloaded onto another target is another leg for it, so
        // the corrected configuration is the recovery. That is the same rule
        // a timed automatic row gets below; only a reasonless untimed row
        // without the marker stays an operator's decision about the leg.
        if row.quarantine {
            return row
                .upstream_model
                .as_deref()
                .is_none_or(|model| model == dep.upstream_model.as_ref());
        }
        // A row with no end parks until its recovery signal. That is an
        // operator's decision about the leg, not an outcome of one upstream
        // target, so a model change cannot read it as the retired target's
        // timed park and resume routing.
        row.park_reason().is_some()
            || row.parked_until.is_none()
            || row
                .upstream_model
                .as_deref()
                .is_none_or(|model| model == dep.upstream_model.as_ref())
    }

    /// Park every leg the file marks `parked`, and clear the file's park on
    /// every other leg the file names. Only the park this file installed is
    /// cleared: a budget-guard or spent-balance park on the same leg stays.
    /// `state_path` is the file these rows were read from, when the build
    /// names one; its timed auth rows are the history a later success resets.
    fn install_file_parks(
        bindings: &[Binding],
        deployments: &[Deployment],
        file: &LegStateFile,
        state_path: Option<&std::path::Path>,
    ) {
        for row in &file.leg {
            let Some(idx) = deployments.iter().position(|dep| dep.id.as_ref() == row.id) else {
                continue;
            };
            let binding = &bindings[idx];
            // A credentialless leg's id is the empty string; it has no
            // credential an auth row could belong to.
            let credential = deployments[idx].credential.as_ref();
            if row.state != LegState::Parked {
                Self::set_file_park(binding, 0);
                continue;
            }
            let until = epoch_nanos(park_until(row.parked_until));
            if row.park_reason() == Some(ParkReason::Auth) {
                // An auth park row belongs to the credential it names: a
                // redeploy that put another credential on the same leg id
                // must not inherit it. A row with no credential (an older
                // file) parks the leg as before. The runtime's own auth
                // park goes to its slot, not the file's.
                let other = row.credential.as_deref().is_some_and(|id| id != credential);
                if !other {
                    binding
                        .auth_parked_until
                        .fetch_max(until, Ordering::Relaxed);
                }
                // The row's park lives in the auth slot alone: a later
                // park of another cause must not inherit its deadline.
                Self::set_file_park(binding, 0);
                continue;
            }
            if !Self::automatic_park_applies(row, &deployments[idx]) {
                // The row parks an upstream model this leg no longer sends
                // under: the corrected configuration is the recovery, so the
                // retired target's automatic park is not installed.
                Self::set_file_park(binding, 0);
                continue;
            }
            if row.quarantine {
                // A quarantine parks buyers until a real success, and the
                // open end that says so is what its slot gets. The row's own
                // end, when it has one, is a refused probe's: taking it here
                // would lift the buyers' block without a success. That end is
                // the probe's gate alone, in the file's timed slot, exactly as
                // a poll applies it.
                binding
                    .quarantine_parked_until
                    .store(epoch_nanos(park_until(None)), Ordering::Relaxed);
                let refused_probe_window = if row.park_reason().is_some() {
                    until
                } else {
                    0
                };
                Self::set_file_park(binding, refused_probe_window);
                Self::seed_automatic_park(binding, row, &deployments[idx]);
                continue;
            }
            Self::set_file_park(binding, until);
            Self::seed_automatic_park(binding, row, &deployments[idx]);
        }
        for row in &file.auth {
            let Some(idx) = deployments.iter().position(|dep| dep.id.as_ref() == row.id) else {
                continue;
            };
            let credential = deployments[idx].credential.as_ref();
            let other = row.credential.as_deref().is_some_and(|id| id != credential);
            if !other {
                bindings[idx]
                    .auth_parked_until
                    .fetch_max(epoch_nanos(park_until(row.parked_until)), Ordering::Relaxed);
            }
        }
        if let Some(path) = state_path {
            Self::seed_auth_history(file, path);
        }
    }

    /// Remember which keys hold an auth row that still ends by time: a
    /// success on one of them has a streak to reset. A row waiting for its
    /// recovery signal is a person's call and is not history. The rows are
    /// the file's, so one seed covers a build, a path named after the build
    /// and a poll.
    fn seed_auth_history(file: &LegStateFile, path: &std::path::Path) {
        let lane = park_lanes().lane(path);
        for row in &file.auth {
            if row.parked_until.is_some() {
                lane.mark_auth_history(&auth_pending_key(&row.id, row.credential.as_deref()));
            }
        }
        for row in &file.leg {
            if row.parked_until.is_some() && row.park_reason() == Some(ParkReason::Auth) {
                lane.mark_auth_history(&auth_pending_key(&row.id, row.credential.as_deref()));
            }
        }
    }

    /// Read the repeat evidence out of the file's automatic row: the row
    /// says the leg's last automatic park was on this upstream model, and
    /// that no success has removed it since. A build, a reload and a poll
    /// all read it, so the evidence outlives the process that wrote it.
    /// Only a process that already saw a newer automatic park keeps its own;
    /// a reasonless untimed row without the marker is an operator's park and
    /// seeds nothing, because it is not an upstream outcome.
    ///
    /// A timed row only counts when it names the missing-model family. Its
    /// 5xx sibling is the same shape in the file, and the poll reads it back
    /// within a minute: without the family the first group of plain 404s
    /// after one transient upstream failure would quarantine a live leg.
    fn seed_automatic_park(binding: &Binding, row: &llmux_types::LegRow, dep: &Deployment) {
        if row.state != LegState::Parked
            || row.park_reason().is_some()
            || !(row.missing_model_park || row.quarantine)
            || (row.parked_until.is_none() && !row.quarantine)
            || row
                .upstream_model
                .as_deref()
                .is_none_or(|model| model != dep.upstream_model.as_ref())
        {
            return;
        }
        let mut cell = binding
            .automatic_park
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if cell
            .as_ref()
            .is_some_and(|park| park.observed_at > row.observed_at)
        {
            return;
        }
        *cell = Some(AutomaticPark {
            upstream_model: Arc::clone(&dep.upstream_model),
            window_end: row.parked_until,
            observed_at: row.observed_at,
        });
    }

    /// Record that this leg parked automatically: the repeat evidence a
    /// quarantine reads, and the history a success ends. Every other park
    /// is a decision about the leg, not an outcome of one target, so only
    /// the two automatic causes are noted.
    fn note_automatic_park(binding: &Binding, dep: &Deployment, window_end: Option<SystemTime>) {
        *binding
            .automatic_park
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(AutomaticPark {
            upstream_model: Arc::clone(&dep.upstream_model),
            window_end,
            observed_at: SystemTime::now(),
        });
    }

    fn set_file_park(binding: &Binding, until: u64) {
        // Only the file's own slot: the budget guard, a spent balance and
        // the free ledger write `budget_parked_until`, and a park of
        // theirs that outlives the file's must survive the file's park
        // being lowered or dropped. The effective park is the later of
        // the two (`Binding::budget_parked_until`).
        binding.file_parked_until.store(until, Ordering::Relaxed);
    }

    /// Apply a changed runtime leg state file to the running routes: a park
    /// or a recovery written since the last read changes routing now, with
    /// no rebuild. Ledger rows and candidate markers are not applied here
    /// (a ledger is read at build; a candidate is not a park). Returns how
    /// many legs changed.
    pub fn sync_leg_state(&self, file: &LegStateFile) -> usize {
        // A poll reads the file and then applies it, in two steps. A write
        // that commits between them is a newer decision than this snapshot,
        // so this input may be older than the file: applying it would
        // reinstall an auth park an admin re-enable cleared, or erase an
        // auth park a refusal just committed. The writer holds the file's
        // lock through its commit, so read the file again under that lock
        // and apply the state no commit can be newer than. When the lock
        // cannot be confirmed within its bound, or the locked read fails,
        // the older input is not a fallback: this apply changes nothing.
        let (file, _read_lock) = match self.leg_state_path.as_deref() {
            Some(path) => {
                let lock = match llmux_types::leg_state::leg_state_read_lock(path) {
                    Ok(Some(lock)) => lock,
                    Ok(None) => {
                        eprintln!(
                            "llmux: leg state file {} writer lock timed out; nothing applied",
                            path.display()
                        );
                        return 0;
                    }
                    Err(err) => {
                        eprintln!(
                            "llmux: leg state file {} writer lock failed; nothing applied: {err}",
                            path.display()
                        );
                        return 0;
                    }
                };
                match LegStateFile::read_strict(path) {
                    Ok((fresh, _)) => (fresh, Some(lock)),
                    Err(err) => {
                        eprintln!(
                            "llmux: leg state file {} re-read failed; nothing applied: {err}",
                            path.display()
                        );
                        return 0;
                    }
                }
            }
            None => (file.clone(), None),
        };
        let mut changed = 0;
        for (idx, binding) in self.bindings.iter().enumerate() {
            let id = self.cfg.deployments[idx].id.as_ref();
            let row = file.leg.iter().find(|row| row.id == id);
            let parked = row.is_some_and(|row| row.state == LegState::Parked);
            let legacy_auth_row =
                parked && row.is_some_and(|row| row.park_reason() == Some(ParkReason::Auth));
            let dep = &self.cfg.deployments[idx];
            // A reasonless automatic park row records the upstream model it
            // was observed on: a reload onto another model is another target,
            // so the retired target's row parks nothing here. A row that
            // names its own reason is matched by leg id alone.
            let row_applies = row.is_some_and(|row| Self::automatic_park_applies(row, dep));
            let credential = dep.credential.as_ref();
            let clear_pending = self
                .leg_state_path
                .as_ref()
                .is_some_and(|path| auth_clear_pending(path, credential));
            // An auth row belongs to the credential it names: one that
            // names another credential parks nothing on this leg. Current
            // files keep it in `[[auth]]`; rows in `[[leg]]` are the older
            // spelling and are read for rollback compatibility. While the
            // credential's clear is still queued, a row the poll can still
            // read is stale input: the admin re-enable stays in force.
            let own_legacy_auth_row = legacy_auth_row
                && !clear_pending
                && row
                    .is_none_or(|row| row.credential.as_deref().is_none_or(|id| id == credential));
            let legacy_auth_until = if own_legacy_auth_row {
                epoch_nanos(park_until(row.and_then(|row| row.parked_until)))
            } else {
                0
            };
            let auth_until = if clear_pending {
                0
            } else {
                file.auth
                    .iter()
                    .find(|auth| auth.id == id)
                    .filter(|auth| {
                        auth.credential
                            .as_deref()
                            .is_none_or(|row| row == credential)
                    })
                    .map_or(legacy_auth_until, |auth| {
                        legacy_auth_until.max(epoch_nanos(park_until(auth.parked_until)))
                    })
            };
            // The file's auth park and the runtime's share the auth slot:
            // an auth row that left the file, or that names another
            // credential now, releases the leg. Dropping the row is the
            // recovery. A runtime row still waiting in this process's
            // writer is not a removal: the poll merely ran before the
            // writer committed it.
            let live = binding.auth_parked_until.load(Ordering::Relaxed);
            let pending = self.leg_state_path.as_ref().is_some_and(|path| {
                auth_write_pending(path, &auth_pending_key(&dep.id, Some(credential)))
            });
            let target = if pending && live > auth_until {
                live
            } else {
                auth_until
            };
            if live != target {
                binding.auth_parked_until.store(target, Ordering::Relaxed);
                changed += 1;
            }
            // An auth row's park is in the auth slot, never the file's. A
            // leg the file no longer names, or names without a park, is
            // released from the file's park: dropping the row is the
            // recovery.
            // A quarantine row parks buyers until a real success, in its own
            // slot: it must not fill the file's timed slot, which the probe
            // that can produce that success has to pass.
            let quarantined = row.is_some_and(|row| row.quarantine);
            // A quarantine names no end, so nothing may fill the file's timed
            // slot: that slot is the probe's own gate, and the probe is the
            // only traffic that can produce the success ending the
            // quarantine. A quarantine that also carries a reasoned park's
            // end is the one row that keeps it: the probe is gated for that
            // refusal's lifetime, and buyers stay blocked by the quarantine
            // slot either way.
            let reasoned = row.is_some_and(|row| row.park_reason().is_some());
            let until = if parked && !legacy_auth_row && row_applies && (!quarantined || reasoned) {
                epoch_nanos(park_until(row.and_then(|row| row.parked_until)))
            } else {
                0
            };
            if binding.file_parked_until.load(Ordering::Relaxed) != until {
                Self::set_file_park(binding, until);
                changed += 1;
            }
            // The quarantine slot converges to the file's marker row the way
            // the auth slot does: the row's presence is the quarantine and
            // its absence is the release. A row or a removal still queued in
            // this process's writer is a newer decision than this snapshot,
            // so the live slot stands until that write lands.
            let quarantine = if parked && row_applies && quarantined {
                epoch_nanos(park_until(None))
            } else {
                0
            };
            let live = binding.quarantine_parked_until.load(Ordering::Relaxed);
            let pending = self
                .leg_state_path
                .as_ref()
                .is_some_and(|path| server_5xx_write_pending(path, &self.cfg.deployments[idx].id));
            let target = if pending { live } else { quarantine };
            if live != target {
                binding
                    .quarantine_parked_until
                    .store(target, Ordering::Relaxed);
                changed += 1;
            }
            if parked && row_applies && row.is_some_and(|row| row.park_reason().is_none()) {
                Self::seed_automatic_park(binding, row.expect("checked above"), dep);
            }
            // The automatic 5xx slot is the handoff until every generation
            // sharing it has had a chance to apply the file-backed row. A
            // reasonless row is that automatic park; a legacy auth row can
            // also have merged it. Once the row has committed the file is
            // the authority, so the slot converges to the row's end rather
            // than being cleared — this executor may be retired, and its
            // own file slot does not park the serving replacement. The
            // committed row's absence is the recovery. A write still queued
            // in this process is neither.
            if let Some(path) = self.leg_state_path.as_deref() {
                // A row that parks another target than this leg now sends
                // under is the row's absence for these slots: the correction
                // is the recovery of both automatic parks.
                let reconciled_row = row.filter(|_| row_applies);
                if reconcile_file_backed_server_5xx_park(path, id, binding, reconciled_row) {
                    changed += 1;
                }
            }
        }
        // Remember which keys hold an auth row that still ends by time: a
        // success on one of them has a streak to reset. The rows are the
        // file's, so this covers a restart and a poll, and a row still
        // waiting in this process's writer is marked at submit instead.
        if let Some(path) = self.leg_state_path.as_deref() {
            Self::seed_auth_history(&file, path);
        }
        // Park slots are only half of the file's routing input: its
        // `free_until` rows gate expiry too. Keep the rows the expiry
        // reader sees at this reload, even when no park bit changed.
        self.leg_state_file.store(Arc::new(file.clone()));
        changed
    }

    /// The leg's routing state: config-disabled and tripped legs are never
    /// `Active` regardless of the state file.
    pub fn leg_state(&self, id: &str) -> Option<LegState> {
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                // Closed by config or a trip, parked (state file, budget
                // guard or `park_deployment`), or expired by config: never
                // selected either way, the same three checks
                // `deployment_available` and `skip_reason` apply.
                let dep = &self.cfg.deployments[idx];
                let expired = self
                    .leg_expiry(dep)
                    .is_some_and(|end| SystemTime::now() >= end);
                let state = if binding.closed()
                    || binding.parked_until(SystemTime::now(), false).is_some()
                    || binding.auth_parked_until() > 0
                    || expired
                    || binding.quota_402_parked(Instant::now())
                {
                    LegState::Parked
                } else {
                    LegState::Active
                };
                Some(state)
            }
            None => None,
        }
    }

    fn binding_index(&self, id: &str) -> Option<usize> {
        self.cfg
            .deployments
            .iter()
            .position(|dep| dep.id.as_ref() == id)
    }

    /// Whether the state file's `[[ledger]]` rows name this deployment.
    pub fn leg_ledger(&self, id: &str) -> Option<FreeQuotaLedger> {
        self.leg_state_file
            .load()
            .ledger
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.ledger.clone())
    }

    /// The ledger that meters `id`, if any: its scope, used and cap.
    pub fn ledger_of(&self, id: &str) -> Option<&free_ledger::Ledger> {
        self.binding_index(id)
            .and_then(|idx| self.ledger_index[idx])
            .map(|ledger| self.ledgers[ledger].as_ref())
    }

    /// The ledger that meters `id`, shared, for a stream wrapper that must
    /// outlive this borrow.
    fn shared_ledger_of(&self, id: &str) -> Option<Arc<free_ledger::Ledger>> {
        self.binding_index(id)
            .and_then(|idx| self.ledger_index[idx])
            .map(|ledger| Arc::clone(&self.ledgers[ledger]))
    }

    /// Why the free-limit ledger parks `id`, when it does: `quota_90`,
    /// `balance_402` or `subscription_only`. `None` for a leg the ledger
    /// did not park (active, or parked by the budget guard, config, trip or
    /// the state file).
    pub fn ledger_park_reason(&self, id: &str) -> Option<ParkReason> {
        self.ledger_of(id)?.reason_on(id, SystemTime::now())
    }

    /// Charge one completed request of `tokens` tokens to `id`'s ledger and
    /// park the ledger's legs at 90% of the cap with `quota_90`, until the
    /// ledger's next reset. A request ledger charges one per request. A leg
    /// the config disables gets the park slot but stays disabled: the ledger
    /// never enables anything. Returns true when the legs are parked.
    pub fn charge_ledger(&self, id: &str, tokens: u64) -> bool {
        let Some(ledger) = self.ledger_of(id) else {
            return false;
        };
        ledger.charge_and_park(
            free_ledger::charge_amount(ledger.unit, tokens),
            SystemTime::now(),
        )
    }

    /// Park every leg on `credential` after its key was refused: a fatal
    /// auth answer on one leg says the credential, not the leg, is closed.
    /// The park lives in the leg state file with reason `auth` and ends at a
    /// re-check (`ledger_recheck`, 6h by default), so a redeploy starts with
    /// the credential still parked. A refusal in later windows renews the
    /// row (see `merge_auth_park`), and at the limit the row is written with
    /// no end: only the admin re-enable of the credential, or an operator
    /// removing the row, releases it then. A credential the config disables,
    /// which no admin re-enabled, gets no row: it never runs, so there is
    /// nothing to record. Returns how many legs the park covers.
    pub fn park_credential_auth(&self, credential: &str) -> usize {
        // Every nameless leg shares the empty credential id, whatever its
        // upstream: a park by that id would close them all. The caller
        // parks the leg that failed (`park_deployment`).
        if credential.is_empty() {
            return 0;
        }
        if self.cfg.credential_disabled.contains(credential)
            && !self.credential_admin_enabled(credential)
        {
            return 0;
        }
        // One instant for the deadline and for the row: the window a
        // refusal belongs to is decided by when it was observed.
        let now = SystemTime::now();
        let until = now + self.ledger_recheck;
        let writer = self.balance_spent_writer();
        let mut parked = 0;
        for (idx, dep) in self.cfg.deployments.iter().enumerate() {
            if dep.credential.as_ref() != credential {
                continue;
            }
            self.park_deployment(&dep.id, ParkReason::Auth, Some(until));
            if let Some(writer) = &writer {
                // The configured model when it names one; a catch-all leg
                // (`*`) records none rather than the literal `*`. The row
                // names the credential the park is about, so a redeploy
                // that puts another credential on the same leg id does not
                // inherit it.
                let model = match dep.upstream_model.as_ref() {
                    "*" => "",
                    model => model,
                };
                writer.record_credential_at(
                    &dep.id,
                    model,
                    ParkReason::Auth,
                    Some(until),
                    Some(credential.to_owned()),
                    // The writer applies the merged end to this slot, so a
                    // park with no end closes the running leg even when the
                    // file poll is turned off.
                    Some(Arc::clone(&self.bindings[idx].auth_parked_until)),
                    now,
                );
            }
            parked += 1;
        }
        parked
    }

    /// Park one leg after its key was refused: the leg of a nameless
    /// credential, which has no credential to close. The park ends at a
    /// re-check like a credential's, and its row names no credential.
    fn park_auth_leg(&self, dep: &Deployment) {
        // One instant for the deadline and for the row, as for a credential.
        let now = SystemTime::now();
        let until = now + self.ledger_recheck;
        self.park_deployment(&dep.id, ParkReason::Auth, Some(until));
        if let Some(writer) = self.balance_spent_writer() {
            // The configured model when it names one; a catch-all leg
            // (`*`) records none rather than the literal `*`.
            let model = match dep.upstream_model.as_ref() {
                "*" => "",
                model => model,
            };
            writer.record_credential_at(
                &dep.id,
                model,
                ParkReason::Auth,
                Some(until),
                None,
                self.binding_index(&dep.id)
                    .map(|idx| Arc::clone(&self.bindings[idx].auth_parked_until)),
                now,
            );
        }
    }

    /// End the auth park on every leg of `credential`: an admin re-enabled
    /// the credential, a person's decision that outranks the park the key's
    /// refusal wrote. Only the auth slot is touched: a budget, balance or
    /// check-in park on the same leg stays. The credential's auth rows
    /// leave the leg state file too, so a redeploy does not park it again.
    /// Returns how many legs were released.
    fn clear_auth_park(&self, credential: &str) -> usize {
        // Decide the clear before releasing the live slots. A refusal the
        // writer is publishing right now either got its park in before this
        // decision, and the release below undoes it, or it publishes after
        // the decision and the fence skips it. Releasing first would leave
        // a window in which a queued refusal could park the leg again after
        // the admin opened it, and with polling off nothing reopens it.
        if let Some(writer) = self.balance_spent_writer() {
            writer.clear_auth(credential);
        }
        let mut released = 0;
        for (idx, binding) in self.bindings.iter().enumerate() {
            if self.cfg.deployments[idx].credential.as_ref() != credential {
                continue;
            }
            if binding.auth_parked_until.swap(0, Ordering::Relaxed) > 0 {
                released += 1;
            }
        }
        released
    }

    /// Park every leg on `credential` after a 402. Without a subscription
    /// marker the legs park with `balance_402` for `ledger_recheck` (6h by
    /// default): the park lapses by itself then, which releases the legs for
    /// one attempt, and the next 402 parks them again. A subscription-only
    /// 402 parks with `subscription_only` until an operator acts; the timer
    /// never revives it. Legs on a ledger keep its reason record so the
    /// doctor can show why. Returns how many legs the park covers.
    pub fn park_balance_spent(&self, credential: &str, subscription_only: bool) -> usize {
        let now = SystemTime::now();
        let reason = if subscription_only {
            ParkReason::SubscriptionOnly
        } else {
            ParkReason::Balance402
        };
        let until = (!subscription_only).then(|| now + self.ledger_recheck);
        let mut parked = 0;
        for (idx, dep) in self.cfg.deployments.iter().enumerate() {
            if dep.credential.as_ref() != credential {
                continue;
            }
            self.park_deployment(&dep.id, reason, until);
            // The ledger's reason record is only for legs it meters; other
            // legs carry the park without one.
            if let Some(meter) = self.ledger_index[idx] {
                self.ledgers[meter].set_reason(dep.id.as_ref(), reason, now);
            }
            parked += 1;
        }
        parked
    }

    /// The ledger's clock tick at `now`: each ledger whose reset instant has
    /// passed starts a new window, so usage goes back to zero. A `quota_90`
    /// park is timed to that same reset and lapses with it, which is the
    /// leg's recovery. Returns how many ledgers started a new window.
    pub fn ledger_tick(&self, now: SystemTime) -> usize {
        let moved = self
            .ledgers
            .iter()
            .filter(|ledger| ledger.tick(now))
            .count();
        // A ledger whose account owes today's check-in parks its legs until
        // the check-in is confirmed. The park has no end of its own: one
        // that ended at the day's midnight would let the legs out after
        // midnight and before the first tick of the new day, while that
        // day's check-in is still owed. Each tick parks them again while it
        // is, and only the check-in releases them.
        for ledger in self.ledgers.iter() {
            if ledger.needs_checkin() {
                ledger.park_all(ParkReason::CheckinRequired, None, ledger.window_start());
            }
        }
        moved
    }

    /// Confirm the account's check-in for the ledger's current day and
    /// release the legs parked for it. `None` for an unknown scope.
    pub fn confirm_checkin(&self, scope: &str) -> Option<bool> {
        let ledger = self.ledgers.iter().find(|ledger| ledger.scope() == scope)?;
        ledger.confirm_checkin();
        Some(ledger.needs_checkin())
    }

    /// Whether the credential is closed in routing: by config, by the
    /// admin API or by an account trip. `None` for unknown ids. An auth
    /// failure closes the credential's legs through their auth park, not
    /// through this flag. This is one answer about routing and does not say
    /// which of those closed it; `credential_config_disabled` and
    /// `credential_admin_enabled` do.
    pub fn credential_disabled(&self, id: &str) -> Option<bool> {
        let flag = self.credentials.get(id)?;
        Some(
            self.cfg.credential_disabled.contains(id) && !self.credential_admin_enabled(id)
                || flag.load(Ordering::Relaxed),
        )
    }

    /// Whether config says `disabled = true` for the credential: a person's
    /// standing decision, which no runtime path revokes.
    pub fn credential_config_disabled(&self, id: &str) -> bool {
        self.cfg.credential_disabled.contains(id)
    }

    /// Whether the admin API re-enabled this credential since load and has
    /// not disabled it again; a later auth-failure park does not clear it.
    pub fn credential_admin_enabled(&self, id: &str) -> bool {
        self.admin_enabled
            .get(id)
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// React to an answer from an owned subscription that speaks about the
    /// account: trip it on a 403, a failed refresh or an account warning, and
    /// park it for a day once its rate limits within a day reach the guard's
    /// `trip_429s`.
    fn account_signal(
        &self,
        trip: &trip::AccountTrip,
        binding: &Binding,
        dep: &Deployment,
        outcome: Outcome,
        result: &Result<GatewayResponse, GatewayError>,
    ) {
        let error = match result {
            Err(GatewayError::Client(error)) => Some(error),
            _ => None,
        };
        // An expired deployment's auth failure says nothing about the account.
        let auth_fatal = outcome == Outcome::AuthFatal;
        if trip.observe(&binding.disabled, error, auth_fatal, self.leg_expiry(dep)) {
            park_account(&binding.limits, &binding.key_peers);
        }
    }

    /// How an owned subscription's credential closed by an account trip
    /// reopens, or `None` when it is not tripped; the admin API must not
    /// reopen it while the trip stands.
    pub fn credential_tripped(&self, id: &str) -> Option<TripRecovery> {
        self.trips
            .get(id)
            .filter(|trip| trip.is_tripped())
            .map(|trip| trip.recovery())
    }

    /// Enable or disable every deployment drawing on this credential.
    /// Returns false for unknown credential ids.
    pub fn set_credential_disabled(&self, id: &str, disabled: bool) -> bool {
        match self.credentials.get(id) {
            Some(flag) => {
                flag.store(disabled, Ordering::Relaxed);
                if let Some(admin) = self.admin_enabled.get(id) {
                    admin.store(!disabled, Ordering::Relaxed);
                }
                if !disabled {
                    self.clear_auth_park(id);
                }
                true
            }
            None => false,
        }
    }

    pub fn deployment_stats(&self) -> Vec<DeploymentStats<'_>> {
        let now = Instant::now();
        self.cfg
            .models
            .iter()
            .flat_map(|model| {
                model.deployments.iter().filter_map(move |&idx| {
                    let dep = &self.cfg.deployments[index(idx)];
                    let binding = &self.bindings[index(idx)];
                    let local_cooldown = binding
                        .resetless_402
                        .as_ref()
                        .and_then(|quota| quota.cooldown_until(now));
                    let upstream_cooldown = binding.limits.cooldown_until(now);
                    // A shared supply-unit park can be the only reason an
                    // alias is skipped, so the snapshot must report it too.
                    let supply_cooldown = binding.observed.deployment_quota_until(now);
                    let cooldown_end = local_cooldown.max(upstream_cooldown).max(supply_cooldown);
                    Some(
                        binding.stats.as_ref()?.snapshot(
                            &model.name,
                            dep,
                            stats::LiveState {
                                disabled: binding.closed(),
                                not_provisioned: binding.limits.not_provisioned(),
                                credential_disabled_in_config: self
                                    .credential_config_disabled(dep.credential.as_ref()),
                                credential_admin_enabled: self
                                    .credential_admin_enabled(dep.credential.as_ref()),
                                cooldown_ms: cooldown_end
                                    .map(|end| (end.duration_since(now).as_millis() as u64).max(1)),
                                cooldown_scope: if supply_cooldown.max(local_cooldown)
                                    > upstream_cooldown
                                {
                                    Some("deployment")
                                } else {
                                    binding.limits.cooldown_scope(now)
                                },
                                in_flight: binding.limits.inflight(),
                                quota_windows: binding.limits.window_snapshots(now),
                            },
                        ),
                    )
                })
            })
            .collect()
    }

    pub fn catch_all_stats(&self) -> CatchAllStats {
        self.catch_all_stats
            .as_ref()
            .map(|stats| stats.lock().unwrap().clone())
            .unwrap_or_default()
    }

    pub async fn execute(&self, req: GatewayRequest) -> Result<RoutedResponse, GatewayError> {
        self.execute_attributed(req)
            .await
            .map_err(|failure| failure.error)
    }

    pub async fn execute_attributed(
        &self,
        req: GatewayRequest,
    ) -> Result<RoutedResponse, RoutedError> {
        self.execute_attributed_with_replay(req, None).await
    }

    /// Logs a request the server refused before routing, so the request log
    /// keeps demand for names a key is not offered.
    pub fn record_refusal(&self, req: &GatewayRequest, error: &GatewayError) {
        if let Some(log) = &self.request_log {
            log.record(&RequestRecord {
                ts_ms: request_log::now_ms(),
                request_id: &req.request_id.0,
                model: &req.model,
                deployment: None,
                provider: None,
                upstream_model: None,
                client_key: req.client_key.as_deref(),
                image_count: req.image_count,
                upstream_request_id: None,
                attempts: 0,
                legs: Vec::new(),
                latency_ms: 0,
                outcome: "error",
                error_kind: Some(request_log::error_kind(error)),
                last_upstream_error_kind: None,
                build_error: None,
                candidate_selection: self.refusal_selection(req),
                quota_remaining: None,
                usage: None,
            });
        }
    }

    /// Executes a request whose canonical ingress body may live in a spool.
    /// Each deployment candidate receives a freshly materialized copy; the
    /// copy is dropped when that candidate is done so retry memory is not cumulative.
    pub async fn execute_attributed_with_replay(
        &self,
        req: GatewayRequest,
        replay: Option<Arc<SpooledBody>>,
    ) -> Result<RoutedResponse, RoutedError> {
        self.execute_attributed_with_billing(req, replay, false)
            .await
    }

    /// Like `execute_attributed_with_replay`, with a model-specific billed
    /// exception from the authenticated key policy.
    pub async fn execute_attributed_with_billing(
        &self,
        req: GatewayRequest,
        replay: Option<Arc<SpooledBody>>,
        billed_allowed: bool,
    ) -> Result<RoutedResponse, RoutedError> {
        let mut trace = RouteTrace::default();
        let started = Instant::now();
        let request_id = req.request_id.0.clone();
        let model = req.model.clone();
        let client_key = req.client_key.clone();
        let image_count = req.image_count;
        let free_only = req.free_only;
        let mut result = self.route(req, replay, billed_allowed, &mut trace).await;
        // A middle-out context rejection is a probe: the server truncates and
        // retries under the same request ID, so logging it would double-count
        // one client request.
        let preliminary = matches!(
            result,
            Err(GatewayError::ContextLengthExceeded {
                middle_out: true,
                ..
            })
        );
        // Free-limit ledger (G6): a completed request charges the ledger of
        // the leg that served it. A complete response carries its usage in
        // the body; a stream's arrives in its events, so the stream is
        // wrapped to charge as the events flow.
        if !preliminary {
            match &mut result {
                Ok(RoutedResponse {
                    deployment,
                    response: GatewayResponse::Complete { body, .. },
                    ..
                }) => {
                    if let Some(tokens) =
                        request_log::usage_from_body(body).and_then(|usage| usage.total_tokens())
                    {
                        self.charge_ledger(deployment, tokens);
                    }
                }
                Ok(RoutedResponse {
                    deployment,
                    response: GatewayResponse::Stream(events),
                    ..
                }) => {
                    if let Some(ledger) = self.shared_ledger_of(deployment) {
                        let inner = std::mem::replace(events, Box::pin(stream::empty()));
                        *events = Box::pin(LedgerChargeStream {
                            inner,
                            ledger,
                            charged: false,
                        });
                    }
                }
                Err(_) => {}
            }
        }
        if let Some(log) = self.request_log.as_ref().filter(|_| !preliminary) {
            let dep = trace.last_attempted.map(|idx| &self.cfg.deployments[idx]);
            let latency_ms = started.elapsed().as_millis() as u64;
            let quota_remaining = trace
                .last_attempted
                .map(|idx| self.bindings[idx].limits.remaining(Instant::now()));
            let candidate_selection =
                trace
                    .candidates_total
                    .map(|total| request_log::CandidateSelection {
                        total,
                        considered: trace.candidates_considered,
                        max_attempts: self.cfg.routing.max_attempts,
                        free_only,
                        retry_after_ms: trace
                            .candidate_retry_after
                            .map(|wait| wait.as_millis() as u64),
                        skip_reasons: trace.candidate_skip_reasons,
                    });
            if let Ok(RoutedResponse {
                response: GatewayResponse::Stream(events),
                settle,
                ..
            }) = &mut result
            {
                // A stream's usage arrives in its events, so its record is
                // written at end-of-stream, first upstream error, or drop.
                let pending = request_log::PendingStreamRecord {
                    log: Arc::clone(log),
                    ts_ms: request_log::now_ms(),
                    request_id: request_id.as_ref().into(),
                    model: model.as_ref().into(),
                    deployment: dep.map(|dep| dep.id.as_ref().into()),
                    provider: dep.map(|dep| dep.provider.0.as_ref().into()),
                    upstream_model: trace
                        .upstream_model
                        .as_ref()
                        .map(|model| model.as_ref().into()),
                    client_key: client_key.as_deref().map(Into::into),
                    image_count,
                    upstream_request_id: trace.upstream_request_id.as_deref().map(Into::into),
                    attempts: trace.attempts,
                    legs: trace.legs,
                    latency_ms,
                    candidate_selection,
                    quota_remaining,
                    settle: settle.take(),
                };
                let inner = std::mem::replace(events, Box::pin(stream::empty()));
                *events = Box::pin(request_log::UsageCaptureStream::new(inner, pending));
            } else {
                let usage = match &result {
                    Ok(RoutedResponse {
                        response: GatewayResponse::Complete { body, .. },
                        ..
                    }) => request_log::usage_from_body(body),
                    _ => None,
                };
                log.record(&RequestRecord {
                    ts_ms: request_log::now_ms(),
                    request_id: &request_id,
                    model: &model,
                    deployment: dep.map(|dep| dep.id.as_ref()),
                    provider: dep.map(|dep| dep.provider.0.as_ref()),
                    upstream_model: trace.upstream_model.as_deref(),
                    client_key: client_key.as_deref(),
                    image_count,
                    upstream_request_id: trace.upstream_request_id.as_deref(),
                    attempts: trace.attempts,
                    legs: trace.legs,
                    latency_ms,
                    outcome: if result.is_ok() { "routed" } else { "error" },
                    error_kind: result.as_ref().err().map(request_log::error_kind),
                    last_upstream_error_kind: if result.is_err() {
                        trace.last_upstream_error_kind
                    } else {
                        None
                    },
                    build_error: if result.is_err() {
                        trace.build_error
                    } else {
                        None
                    },
                    candidate_selection,
                    quota_remaining,
                    usage: usage.as_ref(),
                });
            }
        }
        // With logging off the stream still settles its admission estimate
        // against the usage it reports; nothing else consumes the hook.
        if let Ok(RoutedResponse {
            response: GatewayResponse::Stream(events),
            settle,
            ..
        }) = &mut result
        {
            if let Some(settle) = settle.take() {
                let inner = std::mem::replace(events, Box::pin(stream::empty()));
                *events = Box::pin(request_log::SettleStream::new(inner, Some(settle)));
            }
        }
        result.map_err(|error| RoutedError {
            deployment: trace
                .last_attempted
                .map(|idx| self.cfg.deployments[idx].id.clone()),
            attempts: trace.attempts,
            error,
        })
    }

    /// Builds the upstream request together with the credential it was
    /// built with. The caller keeps that material for the request log's
    /// redaction: an error body is masked with the secrets that were sent,
    /// not with whatever the credential source answers later.
    async fn build_request(
        req: &GatewayRequest,
        dep: &Deployment,
        binding: &Binding,
    ) -> Result<BuiltRequest, BuildError> {
        let auth = binding
            .auth
            .as_ref()
            .map_or(Ok(AuthMaterial::None), |source| source.current())
            .map_err(|_| BuildError::InvalidAuth)?;
        let upstream = binding.adapter.build_request(req, dep, &auth).await?;
        // Capture what went on the wire, not what the config says: an
        // adapter may add or overwrite headers on its own.
        let sent_secrets = upstream
            .headers()
            .values()
            .filter(|value| value.is_sensitive())
            .cloned()
            .collect();
        Ok(BuiltRequest {
            upstream,
            auth,
            sent_secrets,
        })
    }

    /// A provider id found only in an error body still gets recorded, so a
    /// flag matched by `request_id` works for rejected requests too.
    fn record_error_request_id(
        adapter: &dyn ProviderAdapter,
        error: &UpstreamError,
        trace: &mut RouteTrace,
    ) {
        let body = match error {
            UpstreamError::BadRequest { body, .. }
            | UpstreamError::ModelNotFound { body, .. }
            | UpstreamError::ProviderRejected { body, .. } => body,
            _ => return,
        };
        // The response header id stays authoritative: a provider can place a
        // different id in an error body, and lookups search the header id.
        if trace.upstream_request_id.is_none() {
            trace.upstream_request_id = adapter.upstream_request_id(&HeaderMap::new(), Some(body));
        }
    }

    async fn attempt(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        binding: &Binding,
        built: BuiltRequest,
        needed: u64,
        trace: &mut RouteTrace,
    ) -> Result<GatewayResponse, GatewayError> {
        let BuiltRequest {
            upstream,
            auth,
            sent_secrets,
        } = built;
        let sent = SentSecrets {
            auth,
            headers: sent_secrets,
        };
        trace.upstream_request_id = None;
        trace.current_leg_status = None;
        let response = match binding.adapter.invoke(req, dep).await {
            Some(local) => local.map_err(GatewayError::Client)?,
            None => {
                let mut upstream = upstream;
                let mut repairs = 0;
                loop {
                    let (parts, body) = upstream.into_parts();
                    let response = self
                        .http
                        .request(Request::from_parts(parts.clone(), Full::new(body.clone())))
                        .await
                        .map_err(|_| GatewayError::Client(UpstreamError::Connect))?;
                    if let Some(observed) = response
                        .status()
                        .is_success()
                        .then(|| binding.adapter.observe_limits(response.headers()))
                        .flatten()
                    {
                        binding
                            .limits
                            .observe(observed, self.cfg.cooldown.quota_max);
                        if dep.upstream_model.as_ref() != "*" {
                            binding
                                .observed
                                .observe(observed, self.cfg.cooldown.quota_max);
                        }
                    }
                    let upstream_status = response.status().as_u16();
                    trace.current_leg_status = Some(upstream_status);
                    trace.upstream_request_id = binding
                        .adapter
                        .upstream_request_id(response.headers(), None);
                    match binding.adapter.parse_response(req, dep, response).await {
                        Err(error) => {
                            Self::record_error_request_id(&*binding.adapter, &error, trace);
                            if repairs >= MAX_REPAIRS {
                                return Err(GatewayError::Client(error));
                            }
                            let Some(repaired) = binding.adapter.repair_rejected(&body, &error)
                            else {
                                return Err(GatewayError::Client(error));
                            };
                            if !binding.admit_repair(needed, req.probe) {
                                return Err(GatewayError::Client(error));
                            }
                            // The rejected send already reached upstream; the
                            // resend's own leg is recorded when it finishes.
                            trace.legs.push(request_log::AttemptLeg {
                                deployment: dep.id.as_ref().into(),
                                provider: dep.provider.0.as_ref().into(),
                                upstream_model: trace
                                    .upstream_model
                                    .as_ref()
                                    .expect("attempt model before send")
                                    .as_ref()
                                    .into(),
                                outcome: request_log::upstream_error_kind(&error),
                                status: Some(upstream_status),
                                error_detail: request_log::upstream_error_detail(&error),
                                error_summary: request_log::UpstreamErrorSummary::from_error(
                                    &error,
                                    &sent.secrets(),
                                    Some(upstream_status),
                                ),
                                upstream_request_id: trace
                                    .upstream_request_id
                                    .as_deref()
                                    .map(Into::into),
                                provider_error_code: binding
                                    .adapter
                                    .provider_error_code(dep, &error),
                            });
                            upstream = Request::from_parts(parts, repaired);
                            repairs += 1;
                        }
                        parsed => break parsed.map_err(GatewayError::Client)?,
                    }
                }
            }
        };

        // The model the upstream reported, read before the rewrite below:
        // `restore_response_model` (main) would otherwise hide what the leg
        // actually served. The judgement is about the upstream's model, not
        // the SKU the buyer asked for.
        let reported_before_rewrite = match &response {
            GatewayResponse::Complete { status, body, .. } if status.is_success() => {
                reported_model(body).map(str::to_owned)
            }
            _ => None,
        };
        let response = restore_response_model(req, response);
        let response = match response {
            GatewayResponse::Complete { .. } if !req.stream => {
                if let GatewayResponse::Complete {
                    status,
                    headers,
                    body,
                } = &response
                {
                    if status.is_success() {
                        self.note_reported_model(dep, reported_before_rewrite.as_deref());
                    }
                    if let Some(id) = binding.adapter.upstream_request_id(headers, Some(body)) {
                        trace.upstream_request_id = Some(id);
                    }
                }
                return Ok(response);
            }
            GatewayResponse::Stream(mut events) if req.stream => {
                let mut preamble = None;
                let first = loop {
                    match events.next().await {
                        Some(Ok(event)) => match event.commitment() {
                            SseCommitment::Keepalive => {}
                            SseCommitment::RolePreamble => {
                                preamble.get_or_insert(event);
                            }
                            SseCommitment::Commit => break event,
                        },
                        Some(Err(err)) => return Err(GatewayError::Client(err)),
                        None => {
                            return Err(GatewayError::Client(UpstreamError::StreamBroken {
                                bytes_sent: 0,
                            }))
                        }
                    }
                };
                // The commit frame opens the answer: its own model report is
                // the evidence this response carries before bytes reach the
                // buyer, and the buyer's stream is passed through unchanged.
                self.note_reported_model(dep, reported_model(first.data.as_bytes()));
                let idle_timeout = self.cfg.server.request_timeout.min(dep.timeout);
                let cooldown = (
                    self.cfg.cooldown.default,
                    self.cfg.cooldown.max,
                    self.cfg.cooldown.quota_max,
                );
                let billing = dep.billing;
                let supply_scoped_model = binding.adapter.deployment_quota_parks_supply_unit(dep);
                let resetless_402 = binding
                    .resetless_402
                    .as_ref()
                    .zip(trace.resetless_402_generation)
                    .map(|(quota, generation)| (quota.clone(), generation));
                let events = stream::unfold(
                    Some((
                        events,
                        binding.stats.clone(),
                        binding.limits.clone(),
                        resetless_402,
                        binding.observed.clone(),
                        binding.key_peers.clone(),
                        Box::pin(tokio::time::sleep(idle_timeout)),
                        binding.trip.clone().map(|trip| {
                            (
                                trip,
                                binding.disabled.clone(),
                                self.leg_state_file.clone(),
                                dep.id.clone(),
                                dep.free_until,
                                dep.expires_at,
                                dep.billing,
                            )
                        }),
                        self.balance_spent_writer(),
                        // The model of the attempt, not the configured one:
                        // a catch-all deployment names `*`, the adapter
                        // resolves it (the same value the request log records).
                        (
                            dep.id.clone(),
                            trace
                                .upstream_model
                                .clone()
                                .expect("attempt model before send"),
                        ),
                        self.ledger_recheck,
                    )),
                    move |state| async move {
                        let (
                            mut events,
                            stats,
                            limits,
                            resetless_402,
                            observed,
                            key_peers,
                            mut idle,
                            trip,
                            writer,
                            ids,
                            recheck,
                        ) = state?;
                        // Measure idle from each poll, not from the last event: a
                        // downstream pause must not eat into the upstream idle window.
                        idle.as_mut().reset(Instant::now() + idle_timeout);
                        let error = tokio::select! {
                            next = events.next() => match next {
                                Some(Ok(event)) => {
                                    return Some((
                                        Ok(event),
                                        Some((
                                            events,
                                            stats,
                                            limits,
                                            resetless_402,
                                            observed,
                                            key_peers,
                                            idle,
                                            trip,
                                            writer,
                                            ids,
                                            recheck,
                                        )),
                                    ));
                                }
                                Some(Err(err)) => err,
                                None => {
                                    limits.succeeded();
                                    if let Some((quota, generation)) = &resetless_402 {
                                        quota.reset(*generation);
                                    }
                                    return None;
                                }
                            },
                            () = &mut idle => UpstreamError::Timeout,
                        };
                        if let Some((quota, generation)) = &resetless_402 {
                            quota.reset(*generation);
                        }
                        if let Some(stats) = &stats {
                            stats.record_stream_error(error.kind());
                        }
                        match &error {
                            UpstreamError::RateLimited { retry_after, .. } => {
                                // Committed bytes are never replayed, but the
                                // account still has to stop taking requests.
                                rate_limited(billing, &limits, &key_peers, *retry_after, cooldown);
                            }
                            UpstreamError::DeploymentQuotaExhausted { reset_at, .. } => {
                                cool_deployment(
                                    &limits,
                                    &observed,
                                    supply_scoped_model,
                                    *reset_at,
                                    cooldown.0,
                                    cooldown.1,
                                    cooldown.2,
                                );
                            }
                            UpstreamError::QuotaExhausted { reset_at, .. } => {
                                cool_credential(
                                    &limits, &observed, &key_peers, *reset_at, cooldown.0,
                                    cooldown.1, cooldown.2,
                                );
                            }
                            UpstreamError::BalanceSpent {
                                subscription_only, ..
                            } => {
                                // The stream already opened: the leg cannot
                                // move. The spent balance is still recorded
                                // in the leg state file, as on the complete
                                // path; a subscription-only 402 is not.
                                if let (Some(writer), false) = (&writer, subscription_only) {
                                    writer.record(
                                        &ids.0,
                                        &ids.1,
                                        ParkReason::Balance402,
                                        Some(SystemTime::now() + recheck),
                                    );
                                }
                            }
                            UpstreamError::NotProvisioned { .. } | UpstreamError::ClientVersion => {
                                limits.mark_not_provisioned();
                            }
                            _ => {}
                        }
                        // A committed stream can outlive a leg-state
                        // reload. Judge its fatal error with the expiry
                        // visible now, not the snapshot from stream start.
                        if let Some((
                            trip,
                            disabled,
                            state_file,
                            id,
                            free_until,
                            expires_at,
                            billing,
                        )) = &trip
                        {
                            let live_file = state_file.load();
                            let free = llmux_types::leg_free_until_parts(
                                *billing,
                                *free_until,
                                live_file.leg(id.as_ref()).and_then(|row| row.free_until),
                            );
                            let live_expiry = match (*expires_at, free) {
                                (Some(a), Some(b)) => Some(a.min(b)),
                                (Some(a), None) => Some(a),
                                (None, Some(b)) => Some(b),
                                (None, None) => None,
                            };
                            let auth_fatal =
                                matches!(error, UpstreamError::Auth { refreshable: false });
                            if trip.observe(disabled, Some(&error), auth_fatal, live_expiry) {
                                park_account(&limits, &key_peers);
                            }
                        }
                        Some((Err(error), None))
                    },
                );
                Ok(GatewayResponse::Stream(Box::pin(
                    stream::iter(preamble.into_iter().chain([first]).map(Ok)).chain(events),
                )))
            }
            _ => Err(GatewayError::Client(UpstreamError::Server {
                status: StatusCode::BAD_GATEWAY,
                body: Bytes::new(),
            })),
        };
        response
    }
}

/// A stream that charges the serving leg's free-limit ledger once its
/// first usage-bearing event arrives. Events pass through unchanged; the
/// charge is at most one per stream, from the first usage seen. It holds
/// the ledger by `Arc`, so it needs no borrow of the executor.
struct LedgerChargeStream {
    inner: std::pin::Pin<Box<dyn Stream<Item = Result<SseEvent, UpstreamError>> + Send>>,
    ledger: Arc<free_ledger::Ledger>,
    charged: bool,
}

impl Stream for LedgerChargeStream {
    type Item = Result<SseEvent, UpstreamError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = &mut *self;
        let poll = std::pin::Pin::as_mut(&mut this.inner).poll_next(cx);
        if let std::task::Poll::Ready(Some(Ok(event))) = &poll {
            if !this.charged && event.data.contains("\"usage\"") {
                if let Some(tokens) = serde_json::from_str::<serde_json::Value>(&event.data)
                    .ok()
                    .as_ref()
                    .and_then(request_log::usage_from_json)
                    .and_then(|usage| usage.total_tokens())
                {
                    this.charged = true;
                    this.ledger.charge_and_park(
                        free_ledger::charge_amount(this.ledger.unit, tokens),
                        SystemTime::now(),
                    );
                }
            }
        }
        poll
    }
}

fn skip_reason_log_key(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::Disabled => "disabled",
        SkipReason::UnsupportedFormat => "unsupported_format",
        SkipReason::ContextLength => "context_length",
        SkipReason::Cooldown => "cooldown",
        SkipReason::AdmissionLimited => "admission_limited",
        SkipReason::UnsupportedConversion => "unsupported_conversion",
        SkipReason::UpstreamUnavailable => "upstream_unavailable",
        SkipReason::Expired => "expired",
        SkipReason::NotProvisioned => "not_provisioned",
        SkipReason::OutputTokenLimit => "output_token_limit",
        SkipReason::BudgetParked => "budget_parked",
        SkipReason::Quota402Parked => "quota_402_parked",
    }
}

/// Nanoseconds since the Unix epoch, saturating; pre-epoch times are 0.
fn epoch_nanos(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
    })
}

/// The model id an answer reports, when it names one: the `model` field of a
/// complete body or a stream's first commit frame, and only when it is a
/// non-empty string. An absent, empty, non-string or unparseable value is
/// not evidence of a different model, and parks nothing.
fn reported_model(body: &[u8]) -> Option<&str> {
    #[derive(serde::Deserialize)]
    struct Answer<'a> {
        #[serde(default)]
        model: Option<&'a str>,
    }
    serde_json::from_slice::<Answer<'_>>(body)
        .ok()?
        .model
        .filter(|model| !model.is_empty())
}

/// Whether `reported` names the registered `upstream` model under the config's
/// identity rules: another case or separator, the provider-qualified form, the
/// `:free` price suffix, a `-fast`-style serving variant, and the approved eco
/// pair all name one model. The normalization lives in `llmux-config` so the
/// probe classifier, the config and this judgement cannot drift apart.
fn names_registered_model(upstream: &str, reported: &str) -> bool {
    llmux_config::same_serving_model(upstream, reported)
}

/// A refused admission is a cooldown when the deployment is cooling — even
/// one that landed after the caller's own check — and a quota or concurrency
/// limit otherwise.
fn deny_reason(denial: limits::AdmissionDenial) -> SkipReason {
    match denial {
        limits::AdmissionDenial::Cooldown => SkipReason::Cooldown,
        limits::AdmissionDenial::Quota402Parked => SkipReason::Quota402Parked,
        _ => SkipReason::AdmissionLimited,
    }
}

/// A 429 from a leg, before or after its response committed. On an owned
/// subscription it is an account signal: every leg on the account parks until
/// the provider's `Retry-After` (capped by `quota_max`) or, without a hint,
/// the strike backoff (capped by `max`), so no sibling model bursts retries
/// at it. Any other leg cools down alone.
fn rate_limited(
    billing: Billing,
    limits: &DeploymentLimits,
    peers: &[Arc<DeploymentLimits>],
    retry_after: Option<Duration>,
    (default, max, quota_max): (Duration, Duration, Duration),
) {
    if billing == Billing::OwnedSubscription {
        park_credential(
            peers,
            retry_after,
            |hint| limits.limited_credential(hint, default, max, quota_max),
            quota_max,
        );
    } else {
        limits.limited(retry_after, default, max);
    }
}

/// Whether a free leg's allowance is stated: a token or priced spend cap
/// counted on the leg, its credential or its shared group, or a credit
/// pool with a budget the leg draws on. A pool without one blocks the
/// request before the upstream and states no allowance. Expiry is the
/// caller's: [`Executor::free_allowance_known`] compares it first.
pub fn free_allowance_stated_for(config: &RuntimeConfig, dep: &Deployment) -> bool {
    llmux_types::leg_states_an_allowance(llmux_types::AllowanceSources {
        leg: &dep.quota,
        credential: config.credential_quotas.get(dep.credential.as_ref()),
        shared: dep
            .shared_quota
            .as_ref()
            .and_then(|group| config.shared_quotas.get(group)),
        pool_budget: dep
            .shared_quota
            .as_ref()
            .and_then(|group| config.credit_pools.get(group))
            .map(|pool| pool.budget_micros.is_some()),
    })
}

/// Park every leg on an owned subscription's account for a day.
fn park_account(limits: &DeploymentLimits, peers: &[Arc<DeploymentLimits>]) {
    limits.cool_down_credential(trip::DAY);
    for peer in peers {
        peer.cool_down_credential(trip::DAY);
    }
}

fn cool_deployment(
    limits: &DeploymentLimits,
    observed: &ObservedSlot,
    supply_scoped_model: bool,
    reset_at: Option<SystemTime>,
    default: Duration,
    max: Duration,
    quota_max: Duration,
) {
    let hint = reset_at.map(|reset| reset.duration_since(SystemTime::now()).unwrap_or_default());
    let (_, park_until) = limits.deployment_quota_limited(hint, default, max, quota_max);
    // A deployment-scoped quota belonging to one upstream model is the exact
    // supply unit's, not the configured row's: every alias resolving to the
    // same provider, credential, static headers, base URL and upstream model
    // shares this park, while sibling models and other accounts keep serving.
    // The park uses the refusal's own reset, never the route's existing
    // maximum (a longer cooldown from another header variant is no part of
    // this unit). An adapter that cannot name the unit (the `*` catch-all, or
    // one that does not opt in) keeps the narrower route-local cooldown.
    if supply_scoped_model {
        observed.park_deployment_quota(park_until);
    }
}

fn cool_credential(
    limits: &DeploymentLimits,
    observed: &ObservedSlot,
    peers: &[Arc<DeploymentLimits>],
    reset_at: Option<SystemTime>,
    default: Duration,
    max: Duration,
    quota_max: Duration,
) {
    let hint = reset_at.map(|reset| reset.duration_since(SystemTime::now()).unwrap_or_default());
    let until = park_credential(
        peers,
        hint,
        |hint| limits.quota_limited(hint, default, max, quota_max),
        quota_max,
    );
    if hint.is_some() {
        // An explicit reset is a known, empty window; an unhinted backoff is
        // only an estimate and records none.
        observed.record(0, until, WindowSource::QuotaError);
    }
}

/// Cools a limit and every peer on the same credential; returns when the
/// limit reopens. `cool` is the limit's own cooldown (a quota reset or a
/// transient 429, each with its own backoff rule); an explicit hint applies
/// to the peers too, capped by `hint_max`.
fn park_credential(
    peers: &[Arc<DeploymentLimits>],
    hint: Option<Duration>,
    cool: impl FnOnce(Option<Duration>) -> Instant,
    hint_max: Duration,
) -> Instant {
    let until = cool(hint);
    for peer in peers {
        match hint {
            // An explicit hint (a reset or a retry-after) is the provider's
            // own statement about the credential, and applies to it whole.
            Some(wait) => {
                peer.cool_down_credential(wait.min(hint_max));
            }
            None => {
                peer.cool_down_credential(until.saturating_duration_since(Instant::now()));
            }
        }
    }
    until
}

fn hold_permit(response: GatewayResponse, permit: Permit) -> GatewayResponse {
    match response {
        GatewayResponse::Stream(events) => {
            GatewayResponse::Stream(Box::pin(events.map(move |event| {
                let _ = &permit;
                event
            })))
        }
        complete => complete,
    }
}

fn index(idx: DeploymentIdx) -> usize {
    idx.0 as usize
}

/// Only stable prompt/session material feeds cache affinity. Raw JSON cannot
/// be used directly: ordinary chat bodies are often shorter than the byte cap,
/// so their changing conversation tail would poison the key even when the
/// cacheable system prefix is identical. 8 KiB bounds the selection-path copy.
const CACHE_PREFIX_BYTES: usize = 8 * 1024;

async fn cache_seed_for_request(
    req: &GatewayRequest,
    replay: Option<&Arc<SpooledBody>>,
    deadline: Instant,
) -> Result<Option<usize>, GatewayError> {
    let Some(spool) = replay.filter(|_| req.body.is_empty()) else {
        return Ok(cache_seed(req));
    };
    let spool = spool.clone();
    let read = tokio::task::spawn_blocking(move || spool.read_prefix(CACHE_SCAN_BYTES));
    tokio::pin!(read);
    let prefix = tokio::select! {
        biased;
        result = &mut read => result
            .map_err(|_| GatewayError::Internal)?
            .map_err(|_| GatewayError::Internal)?,
        _ = tokio::time::sleep_until(deadline) => {
            return Err(GatewayError::Client(UpstreamError::Timeout));
        }
    };
    let mut seeded = req.clone();
    seeded.body = prefix;
    Ok(cache_seed(&seeded))
}

fn cache_seed(req: &GatewayRequest) -> Option<usize> {
    let mut hash = 0xcbf29ce484222325u64;
    let mut present = false;
    for part in [req.end_user.as_deref(), req.client_key.as_deref()]
        .into_iter()
        .flatten()
    {
        hash = fnv_part(hash, part.as_bytes());
        present = true;
    }
    let prompt_parts = stable_prompt_parts(req);
    if prompt_parts.is_empty() {
        let prefix = &req.body[..req.body.len().min(CACHE_PREFIX_BYTES)];
        if !prefix.is_empty() {
            hash = fnv_part(hash, prefix);
            present = true;
        }
    } else {
        for part in prompt_parts {
            hash = fnv_part(hash, &part);
        }
        present = true;
    }
    present.then_some(hash as usize)
}

/// The extractor is deliberately lexical rather than a full JSON parse. It
/// scans only a small bounded prefix: enough for the 8 KiB affinity material
/// plus object/array punctuation. Large conversation tails and inline images
/// after the leading non-system message are never walked on the routing hot
/// path. Malformed or unusually ordered input simply falls back to the raw
/// bounded body prefix below.
const CACHE_SCAN_BYTES: usize = CACHE_PREFIX_BYTES + 1024;

#[derive(Clone)]
struct JsonScan<'a> {
    bytes: &'a [u8],
    pos: usize,
    limit: usize,
}

struct ScannedString<'a> {
    inner: &'a [u8],
    complete: bool,
}

struct ScannedValue<'a> {
    raw: &'a [u8],
    complete: bool,
    string: bool,
}

impl<'a> JsonScan<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            limit: bytes.len().min(CACHE_SCAN_BYTES),
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.limit && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn consume(&mut self, byte: u8) -> bool {
        self.skip_ws();
        if self.pos < self.limit && self.bytes[self.pos] == byte {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        (self.pos < self.limit).then(|| self.bytes[self.pos])
    }

    fn scan_string_prefix(&mut self, max_inner_bytes: usize) -> Option<ScannedString<'a>> {
        self.skip_ws();
        if self.pos >= self.limit || self.bytes[self.pos] != b'"' {
            return None;
        }
        self.pos += 1;
        let start = self.pos;
        let scan_end = self
            .limit
            .min(start.saturating_add(max_inner_bytes.saturating_add(1)));
        let mut escaped = false;
        while self.pos < scan_end {
            let byte = self.bytes[self.pos];
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                let inner = &self.bytes[start..self.pos];
                self.pos += 1;
                return Some(ScannedString {
                    inner,
                    complete: true,
                });
            }
            self.pos += 1;
        }
        let end = start.saturating_add(max_inner_bytes).min(self.limit);
        (end > start).then(|| ScannedString {
            inner: &self.bytes[start..end],
            complete: false,
        })
    }

    fn scan_key(&mut self) -> Option<&'a [u8]> {
        let key = self.scan_string_prefix(128)?;
        key.complete.then_some(key.inner)
    }

    fn scan_composite_prefix(&mut self, max_bytes: usize) -> Option<ScannedValue<'a>> {
        self.skip_ws();
        let start = self.pos;
        let scan_end = self
            .limit
            .min(start.saturating_add(max_bytes.saturating_add(1)));
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        while self.pos < scan_end {
            let byte = self.bytes[self.pos];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else if byte == b'"' {
                in_string = true;
            } else if byte == b'{' || byte == b'[' {
                depth += 1;
            } else if byte == b'}' || byte == b']' {
                depth = depth.checked_sub(1)?;
                self.pos += 1;
                if depth == 0 {
                    return Some(ScannedValue {
                        raw: &self.bytes[start..self.pos],
                        complete: true,
                        string: false,
                    });
                }
                continue;
            }
            self.pos += 1;
        }
        let end = start.saturating_add(max_bytes).min(self.limit);
        (end > start).then(|| ScannedValue {
            raw: &self.bytes[start..end],
            complete: false,
            string: false,
        })
    }

    fn scan_primitive_prefix(&mut self, max_bytes: usize) -> Option<ScannedValue<'a>> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.limit {
            if matches!(self.bytes[self.pos], b',' | b'}' | b']')
                || self.bytes[self.pos].is_ascii_whitespace()
            {
                break;
            }
            self.pos += 1;
            if self.pos - start >= max_bytes {
                break;
            }
        }
        (self.pos > start).then(|| ScannedValue {
            raw: &self.bytes[start..self.pos],
            complete: true,
            string: false,
        })
    }

    fn scan_value_prefix(&mut self, max_bytes: usize) -> Option<ScannedValue<'a>> {
        match self.peek()? {
            b'"' => {
                let string = self.scan_string_prefix(max_bytes)?;
                Some(ScannedValue {
                    raw: string.inner,
                    complete: string.complete,
                    string: true,
                })
            }
            b'{' | b'[' => self.scan_composite_prefix(max_bytes),
            _ => self.scan_primitive_prefix(max_bytes),
        }
    }

    fn skip_value(&mut self) -> bool {
        self.scan_value_prefix(CACHE_SCAN_BYTES)
            .is_some_and(|value| value.complete)
    }
}

fn stable_prompt_parts(req: &GatewayRequest) -> Vec<Vec<u8>> {
    let mut scan = JsonScan::new(&req.body);
    let mut parts = Vec::new();
    let mut remaining = CACHE_PREFIX_BYTES;
    if !scan.consume(b'{') {
        return parts;
    }
    loop {
        scan.skip_ws();
        if scan.consume(b'}') || scan.pos >= scan.limit {
            break;
        }
        let Some(key) = scan.scan_key() else {
            break;
        };
        if !scan.consume(b':') {
            break;
        }
        let handled = match (req.format, key) {
            (InboundFormat::OpenAiChat, b"messages") => {
                if !scan_leading_system_parts(&mut scan, &mut parts, &mut remaining) {
                    break;
                }
                true
            }
            (InboundFormat::AnthropicMessages, b"system") => {
                scan_prompt_content(&mut scan, &mut parts, "system", &mut remaining);
                true
            }
            (InboundFormat::OpenAiResponses, b"instructions") => {
                scan_prompt_content(&mut scan, &mut parts, "system", &mut remaining);
                true
            }
            (InboundFormat::OpenAiResponses, b"input") => {
                // Extract any leading system-like input without depending on
                // where that extraction stops, then skip the complete input
                // value so a later top-level `instructions` key is still seen.
                // The skip remains bounded by CACHE_SCAN_BYTES; oversized input
                // simply ends extraction rather than walking the request tail.
                let mut lookahead = scan.clone();
                scan_leading_system_parts(&mut lookahead, &mut parts, &mut remaining);
                scan.skip_value();
                true
            }
            _ => false,
        };
        if remaining == 0 {
            break;
        }
        if !handled && !scan.skip_value() {
            break;
        }
        scan.skip_ws();
        if scan.consume(b',') {
            continue;
        }
        break;
    }
    parts
}

fn scan_leading_system_parts(
    scan: &mut JsonScan<'_>,
    parts: &mut Vec<Vec<u8>>,
    remaining: &mut usize,
) -> bool {
    if !scan.consume(b'[') {
        return false;
    }
    loop {
        scan.skip_ws();
        if scan.consume(b']') {
            return true;
        }
        if scan.pos >= scan.limit || *remaining == 0 {
            return false;
        }
        if !scan.consume(b'{') {
            return false;
        }
        let mut role = None;
        let mut content = None;
        loop {
            scan.skip_ws();
            if scan.consume(b'}') {
                break;
            }
            if scan.pos >= scan.limit {
                return false;
            }
            let Some(key) = scan.scan_key() else {
                return false;
            };
            if !scan.consume(b':') {
                return false;
            }
            match key {
                b"role" => {
                    let Some(value) = scan.scan_string_prefix(32) else {
                        return false;
                    };
                    if !value.complete {
                        return false;
                    }
                    role = Some(value.inner);
                    if !matches!(role, Some(b"system" | b"developer")) {
                        return false;
                    }
                }
                b"content" => {
                    let budget = remaining.saturating_add(1);
                    let Some(value) = scan.scan_value_prefix(budget) else {
                        return false;
                    };
                    let scanned = if value.string {
                        value.raw[..value.raw.len().min(*remaining)].to_vec()
                    } else {
                        bounded_json_bytes(value.raw, *remaining)
                    };
                    if !value.complete {
                        if matches!(role, Some(b"system" | b"developer")) {
                            push_prompt_bytes(parts, role.unwrap(), &scanned, remaining);
                        }
                        return false;
                    }
                    content = Some(scanned);
                }
                _ => {
                    if !scan.skip_value() {
                        return false;
                    }
                }
            }
            scan.skip_ws();
            if scan.consume(b',') {
                continue;
            }
            if scan.consume(b'}') {
                break;
            }
            return false;
        }
        let is_system = matches!(role, Some(b"system" | b"developer"));
        if is_system {
            if let Some(content) = content {
                push_prompt_bytes(parts, role.unwrap(), &content, remaining);
            }
        }
        if !is_system || *remaining == 0 {
            return false;
        }
        scan.skip_ws();
        if scan.consume(b',') {
            continue;
        }
        if scan.consume(b']') {
            return true;
        }
        return false;
    }
}

fn scan_prompt_content(
    scan: &mut JsonScan<'_>,
    parts: &mut Vec<Vec<u8>>,
    role: &str,
    remaining: &mut usize,
) {
    let budget = remaining.saturating_add(1);
    let Some(value) = scan.scan_value_prefix(budget) else {
        return;
    };
    let content = if value.string {
        value.raw[..value.raw.len().min(*remaining)].to_vec()
    } else {
        bounded_json_bytes(value.raw, *remaining)
    };
    push_prompt_bytes(parts, role.as_bytes(), &content, remaining);
}

fn push_prompt_bytes(parts: &mut Vec<Vec<u8>>, role: &[u8], content: &[u8], remaining: &mut usize) {
    if *remaining == 0 || content.is_empty() {
        return;
    }
    let role_len = role.len().min(*remaining);
    if role_len > 0 {
        parts.push(role[..role_len].to_vec());
        *remaining -= role_len;
    }
    if *remaining == 0 {
        return;
    }
    let len = content.len().min(*remaining);
    parts.push(content[..len].to_vec());
    *remaining -= len;
}

/// Copies at most `cap` bytes of a borrowed JSON value. Whitespace outside
/// strings is insignificant in JSON, so dropping it keeps affinity stable
/// across equivalent client serialization without materializing the tail.
fn bounded_json_bytes(raw: &[u8], cap: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len().min(cap));
    let mut in_string = false;
    let mut escaped = false;
    for &byte in raw {
        if out.len() == cap {
            break;
        }
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
            out.push(byte);
        } else if !byte.is_ascii_whitespace() {
            out.push(byte);
        }
    }
    out
}

fn fnv_part(mut hash: u64, part: &[u8]) -> u64 {
    for byte in (part.len() as u64).to_le_bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    for &byte in part {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
type MaterializeTestGate = (
    std::path::PathBuf,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
);

#[cfg(test)]
static MATERIALIZE_TEST_GATE: std::sync::Mutex<Vec<MaterializeTestGate>> =
    std::sync::Mutex::new(Vec::new());

async fn materialize_attempt_request(
    req: &GatewayRequest,
    replay: Option<&Arc<SpooledBody>>,
) -> Result<GatewayRequest, GatewayError> {
    let mut materialized = req.clone();
    if let Some(spool) = replay {
        let spool = spool.clone();
        #[cfg(test)]
        {
            let gate = MATERIALIZE_TEST_GATE
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .iter()
                .find(|(path, _, _)| path == spool.path())
                .map(|(_, started, release)| (started.clone(), release.clone()));
            if let Some((started, release)) = gate {
                started.notify_one();
                release.notified().await;
            }
        }
        let body = tokio::task::spawn_blocking(move || spool.read_bytes())
            .await
            .map_err(|_| GatewayError::Internal)?
            .map_err(|_| GatewayError::Internal)?;
        materialized.body = body;
    }
    Ok(materialized)
}

/// Priority a deployment competes with right now: `priority_boost` while its
/// `priority_boost_until` deadline is still ahead, `priority` otherwise.
fn effective_priority(dep: &Deployment, now: SystemTime) -> i32 {
    match dep.priority_boost_until {
        Some(until) if now < until => dep.priority_boost.unwrap_or(0),
        _ => dep.priority,
    }
}

/// How long before a free leg's offer lapses routing drains it first: an
/// allowance that expires unused is wasted, so inside this window the leg
/// outranks the others whatever its `priority`. A leg that spends money, or
/// draws on a balance, is never drained: there is no allowance to use up
/// before a deadline.
pub const DRAIN_BEFORE_EXPIRY: Duration = Duration::from_secs(24 * 3600);

/// Whether the leg's free offer lapses within [`DRAIN_BEFORE_EXPIRY`].
/// Reads `effective_expiry`, so a provider-announced `free_until` drains
/// the leg exactly as a configured `expires_at` does.
fn draining_before_expiry(dep: &Deployment, now: SystemTime) -> bool {
    // A leg that draws on a balance spends money however it is billed:
    // the drain exists to use up an allowance before it lapses, and a
    // balance is not an allowance. The leg keeps its ordinary order.
    if dep.billing.spends_money() || dep.balance_consuming {
        return false;
    }
    match llmux_types::effective_expiry(dep) {
        Some(at) => {
            now < at
                && at
                    .duration_since(now)
                    .is_ok_and(|left| left <= DRAIN_BEFORE_EXPIRY)
        }
        None => false,
    }
}

/// The `model` field an event reports, and the slot that holds it. An
/// upstream chat event carries `model` at the root; an event translated for
/// `/v1/messages` nests it under `message`, and one translated for
/// `/v1/responses` nests it under `response`. Only a string value counts, so
/// a content object that happens to have a `model` key is never treated as
/// the served name.
fn event_model_slot(value: &mut serde_json::Value) -> Option<&mut serde_json::Value> {
    if value.get("model").is_some_and(serde_json::Value::is_string) {
        return value.get_mut("model");
    }
    for parent in ["message", "response"] {
        let nested = value
            .get(parent)
            .and_then(|body| body.get("model"))
            .is_some_and(serde_json::Value::is_string);
        if nested {
            return value.get_mut(parent).and_then(|body| body.get_mut("model"));
        }
    }
    None
}

/// Restores the response `model` to the requested SKU when the eco leg
/// answered with its own name (see `llmux_config::restored_response_model`).
/// Complete bodies and stream events are both rewritten, including the
/// envelopes `/v1/messages` and `/v1/responses` streams translate the
/// upstream chat event into; any other upstream answer is left untouched.
fn restore_response_model(req: &GatewayRequest, response: GatewayResponse) -> GatewayResponse {
    let request_model = req.model.to_string();
    let restore = move |data: &str| -> Option<String> {
        let mut value: serde_json::Value = serde_json::from_str(data).ok()?;
        let served = event_model_slot(&mut value)?.as_str()?.to_string();
        let restored = llmux_config::restored_response_model(&request_model, &served)?;
        let slot = event_model_slot(&mut value)?;
        *slot = serde_json::Value::String(restored.into());
        Some(value.to_string())
    };
    match response {
        GatewayResponse::Complete {
            status,
            headers,
            body,
        } => {
            let rewritten = std::str::from_utf8(&body).ok().and_then(&restore);
            match rewritten {
                Some(body) => GatewayResponse::Complete {
                    status,
                    headers,
                    body: Bytes::from(body),
                },
                None => GatewayResponse::Complete {
                    status,
                    headers,
                    body,
                },
            }
        }
        GatewayResponse::Stream(events) => GatewayResponse::Stream(Box::pin(events.map(
            move |event: Result<SseEvent, UpstreamError>| {
                event.map(|event| match restore(&event.data) {
                    Some(data) => SseEvent {
                        event: event.event,
                        data,
                    },
                    None => event,
                })
            },
        ))),
    }
}

/// The spent-balance writer does its file work off the caller's thread
/// and gives up on a lock another writer holds within a bound.
#[cfg(test)]
mod balance_spent_writer_tests {
    use super::park_lanes;
    use super::BalanceSpentWriter;
    use super::ParkOperation;
    use super::ParkRow;
    use super::QueuedPark;
    use llmux_types::leg_state::PARK_LOCK_WAIT;
    use llmux_types::{LegStateFile, ParkReason};
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant, SystemTime};

    fn writer(dir: &tempfile::TempDir) -> (BalanceSpentWriter, std::path::PathBuf) {
        let path = dir.path().join("llmux-leg-state.toml");
        (
            BalanceSpentWriter {
                path: path.clone(),
                lanes: park_lanes(),
            },
            path,
        )
    }

    /// Hold the writer lock of `path` from this thread, as a stuck writer
    /// would, until the returned file is dropped.
    fn hold_lock(dir: &tempfile::TempDir) -> std::fs::File {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.path().join("llmux-leg-state.toml.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        lock
    }

    #[test]
    fn write_records_the_park_row_when_the_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        writer
            .write_batch(&[QueuedPark {
                operation: ParkOperation::Row(ParkRow::new(
                    "cantrust-tencent-hy3",
                    "tencent/hy3",
                    ParkReason::Balance402,
                    Some(until),
                    None,
                    SystemTime::now(),
                )),
                auth_slot: None,
                seq: 1,
                attempts: 0,
            }])
            .unwrap();
        let file = LegStateFile::load(&path).unwrap();
        let row = file.leg("cantrust-tencent-hy3").unwrap();
        assert_eq!(row.reason, Some(ParkReason::Balance402));
        assert_eq!(row.parked_until, Some(until));
        assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
    }

    #[test]
    fn write_gives_up_within_the_bound_when_another_writer_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        // The state file exists, so an unwanted rewrite would be visible.
        std::fs::write(&path, "# held\n").unwrap();
        let before = std::fs::read(&path).unwrap();
        let lock = hold_lock(&dir);
        let started = Instant::now();
        writer
            .write_batch(&[QueuedPark {
                operation: ParkOperation::Row(ParkRow::new(
                    "cantrust-tencent-hy3",
                    "tencent/hy3",
                    ParkReason::Balance402,
                    None,
                    None,
                    SystemTime::now(),
                )),
                auth_slot: None,
                seq: 1,
                attempts: 0,
            }])
            .expect_err("a write under a lock another writer holds fails");
        let waited = started.elapsed();
        drop(lock);
        assert!(
            waited < PARK_LOCK_WAIT + Duration::from_secs(5),
            "write waited {waited:?} on a lock another writer holds"
        );
        assert!(
            waited >= PARK_LOCK_WAIT,
            "write returned in {waited:?}, before its retry budget was spent"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the file is unchanged"
        );
        assert!(
            LegStateFile::load(&path)
                .unwrap()
                .leg("cantrust-tencent-hy3")
                .is_none(),
            "no row was written"
        );
    }

    /// The lane bounds the work per file: a burst of parks is written by
    /// one task, and once `BALANCE_SPENT_QUEUE` rows wait, further rows are
    /// dropped with a stderr line instead of piling up.
    #[tokio::test]
    async fn a_burst_of_parks_is_drained_by_one_task_and_bounded() {
        use super::BALANCE_SPENT_QUEUE;
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let lanes = park_lanes();
        let lane = lanes.lane(&path);
        // Hold the lock so nothing can be written while the queue fills.
        let _lock = hold_lock(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // The drain task may have taken rows off the queue before it
        // blocked on the lock: the first one in its hand and whatever it
        // moved into its batch. So at most one row plus two queue's worth
        // (its batch and the queue itself) are ever accepted unwritten;
        // every row past that is dropped.
        let rows = BALANCE_SPENT_QUEUE + 5;
        let mut queued = 0;
        let mut dropped = 0;
        for i in 0..rows {
            let id = format!("leg-{i}");
            if lane.submit(
                &path,
                ParkOperation::Row(ParkRow::new(
                    &id,
                    "model",
                    ParkReason::Balance402,
                    Some(until),
                    None,
                    SystemTime::now(),
                )),
                None,
            ) {
                queued += 1;
            } else {
                dropped += 1;
            }
        }
        let in_flight_bound = 2 * BALANCE_SPENT_QUEUE + 1;
        assert!(
            queued <= in_flight_bound,
            "queued {queued} rows, more than the {in_flight_bound} that can be in flight"
        );
        assert!(
            (BALANCE_SPENT_QUEUE..=in_flight_bound).contains(&queued),
            "queued {queued} rows for a queue of {BALANCE_SPENT_QUEUE}"
        );
        assert_eq!(dropped, rows - queued, "rows past the bound are dropped");
        // The drain task is running (it is waiting on the lock); exactly
        // one lane exists for this file.
        assert!(lane_is_draining(&lane));
        drop(_lock);
        // Every queued row lands, written one after the other.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(file) = LegStateFile::load(&path) {
                if file.leg.len() == queued {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "not every queued row landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The lane is idle again: the next row starts a new drain.
        let deadline = Instant::now() + Duration::from_secs(5);
        while lane_is_draining(&lane) {
            assert!(Instant::now() < deadline, "the lane never went idle");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        writer.record("late", "model", ParkReason::Balance402, Some(until));
        let file = wait_loaded(&path, "late").await;
        assert!(file.leg("late").is_some());
    }

    /// Rows queued while the lock is held are written in one batch once
    /// it is released: the lock is taken once for the whole queue, and
    /// `park_writes_idle` returns only after every row is in the file.
    #[tokio::test]
    async fn a_batch_queued_behind_a_held_lock_lands_under_one_lock_and_flush_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let lock = hold_lock(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        for i in 0..20 {
            writer.record(
                &format!("leg-{i}"),
                "model",
                ParkReason::Balance402,
                Some(until),
            );
        }
        // A drain task is waiting on the lock; the flush must not return
        // while it is.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), super::park_writes_idle(&path))
                .await
                .is_err(),
            "flush returned while rows were still waiting"
        );
        assert!(
            !path.exists(),
            "nothing was written while the lock was held"
        );
        drop(lock);
        super::park_writes_idle(&path).await;
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.leg.len(), 20, "every queued row landed");
        assert_eq!(
            file.leg("leg-7").unwrap().upstream_model.as_deref(),
            Some("model")
        );
    }

    /// Many rows written in one batch keep their own fields: nothing is
    /// lost, nothing is mixed, a leg queued twice appears once with the
    /// later end, and a row an operator wrote between batches is kept.
    #[tokio::test]
    async fn one_batch_keeps_every_rows_own_fields_and_an_operators_row() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let lock = hold_lock(&dir);
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // 30 legs, each with its own model and end, plus a second row for
        // one of them with another model and a later end.
        for i in 0..30 {
            writer.record(
                &format!("leg-{i}"),
                &format!("model-{i}"),
                ParkReason::Balance402,
                Some(base + Duration::from_secs(i as u64)),
            );
        }
        writer.record(
            "leg-11",
            "other-model",
            ParkReason::Balance402,
            Some(base + Duration::from_secs(500)),
        );
        drop(lock);
        super::park_writes_idle(&path).await;
        let file = LegStateFile::load(&path).unwrap();
        assert_eq!(file.leg.len(), 30, "every leg once, the duplicate merged");
        for i in 0..30 {
            let row = file
                .leg(&format!("leg-{i}"))
                .unwrap_or_else(|| panic!("leg-{i} lost"));
            assert_eq!(row.reason, Some(ParkReason::Balance402), "leg-{i}");
            let expected_end = if i == 11 { 500 } else { i as u64 };
            assert_eq!(
                row.parked_until,
                Some(base + Duration::from_secs(expected_end)),
                "leg-{i} end"
            );
            let expected_model = if i == 11 {
                "other-model"
            } else {
                &format!("model-{i}")
            };
            assert_eq!(
                row.upstream_model.as_deref(),
                Some(expected_model),
                "leg-{i} model"
            );
        }
        // An operator parks another leg by hand (no end, another reason);
        // the next batch must not drop or change that row.
        let mut operator_row =
            llmux_types::LegRow::parked("operator-leg", ParkReason::Gone, None, SystemTime::now());
        operator_row.free_until = Some(base + Duration::from_secs(7_000));
        operator_row.free_until_source = Some("operator".into());
        llmux_types::LegStateFile::extend_park(&path, operator_row).unwrap();
        writer.record("leg-30", "model-30", ParkReason::Balance402, Some(base));
        super::park_writes_idle(&path).await;
        let file = LegStateFile::load(&path).unwrap();
        // 30 legs of the first batch, the operator's row, and `leg-30`.
        assert_eq!(file.leg.len(), 32, "the operator's row is kept");
        let kept = file.leg("operator-leg").unwrap();
        assert_eq!(kept.reason, Some(ParkReason::Gone));
        assert_eq!(kept.parked_until, None, "an untimed park stays untimed");
        assert_eq!(kept.free_until, Some(base + Duration::from_secs(7_000)));
        assert_eq!(kept.free_until_source.as_deref(), Some("operator"));
        let new_row = file.leg("leg-30").unwrap();
        assert_eq!(new_row.upstream_model.as_deref(), Some("model-30"));
        assert_eq!(new_row.parked_until, Some(base));
        // The rows of the first batch are untouched by the second.
        assert_eq!(
            file.leg("leg-5").unwrap().upstream_model.as_deref(),
            Some("model-5")
        );
    }

    /// `park_writes_idle` on a file nothing was ever queued for returns at
    /// once: the server tests call it before the first 402 too.
    #[tokio::test]
    async fn flush_on_an_untouched_file_returns_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never-written.toml");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), super::park_writes_idle(&path))
                .await
                .is_ok()
        );
        assert!(!path.exists());
    }

    fn lane_is_draining(lane: &super::ParkLane) -> bool {
        *lane.draining.lock().unwrap()
    }

    async fn wait_loaded(path: &std::path::Path, id: &str) -> LegStateFile {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(file) = LegStateFile::load(path) {
                if file.leg(id).is_some() {
                    return file;
                }
            }
            assert!(Instant::now() < deadline, "no row for {id}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn record_does_not_block_the_caller_on_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        // A stuck writer holds the lock for the whole test.
        let _lock = hold_lock(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        let started = Instant::now();
        // The caller is an async worker (the routing error path, or a
        // committed stream's poll): it must get control back at once.
        writer.record(
            "cantrust-tencent-hy3",
            "tencent/hy3",
            ParkReason::Balance402,
            Some(until),
        );
        let returned = started.elapsed();
        assert!(
            returned < Duration::from_millis(500),
            "record blocked its caller for {returned:?}"
        );
        assert!(
            !path.exists(),
            "the write runs elsewhere; the caller did not wait for it"
        );
        // The write gives up at its bound, writes nothing, and the lane
        // goes idle.
        super::park_writes_idle(&path).await;
        assert!(!path.exists(), "a park that gave up wrote nothing");
    }

    /// A park row whose first write failed (another writer held the lock
    /// past the writer's wait) is written once more: it lands in the file
    /// once the lock is released, without a new 402 for that leg.
    #[tokio::test]
    async fn a_row_whose_first_write_fails_is_retried_and_lands_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        // Another writer holds the lock past the writer's own wait, so
        // its first write fails, then lets go while the retry waits.
        let lock = hold_lock(&dir);
        std::thread::spawn(move || {
            std::thread::sleep(PARK_LOCK_WAIT + Duration::from_secs(1));
            drop(lock);
        });
        let started = Instant::now();
        writer.record(
            "cantrust-tencent-hy3",
            "tencent/hy3",
            ParkReason::Balance402,
            Some(until),
        );
        super::park_writes_idle(&path).await;
        let waited = started.elapsed();
        let file = LegStateFile::load(&path)
            .unwrap_or_else(|err| panic!("no file after {waited:?}: {err}"));
        let row = file
            .leg("cantrust-tencent-hy3")
            .unwrap_or_else(|| panic!("the park row was lost after its first write failed (the writer went idle after {waited:?})"));
        assert_eq!(row.reason, Some(ParkReason::Balance402));
        assert_eq!(row.upstream_model.as_deref(), Some("tencent/hy3"));
        assert_eq!(row.parked_until, Some(until));
    }

    /// A row whose retry fails too is reported once, by leg id, with the
    /// reason and the error: one report per row, so two rows give two.
    #[tokio::test]
    async fn a_row_lost_after_the_retry_is_logged_per_row() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, path) = writer(&dir);
        let lane = park_lanes().lane(&path);
        std::fs::write(&path, "# held\n").unwrap();
        let before = std::fs::read(&path).unwrap();
        // The lock is held through the first write and the retry.
        let _lock = hold_lock(&dir);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
        for id in ["leg-a", "leg-b"] {
            writer.record(id, "model", ParkReason::Balance402, Some(until));
        }
        super::park_writes_idle(&path).await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");
        let lost = lane
            .lost
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let ids: Vec<&str> = lost.iter().map(|loss| loss.id.as_str()).collect();
        assert_eq!(
            ids,
            ["leg-a", "leg-b"],
            "one loss report per row after the retry failed"
        );
        for loss in &lost {
            assert!(
                loss.reason.contains("retry"),
                "{}: {}",
                loss.id,
                loss.reason
            );
        }
    }
}
