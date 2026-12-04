//! Priority routing, deployment limits, and HTTP execution.

pub mod budget_guard;
mod limits;
mod machine;
mod request_log;
mod stats;
mod trip;

#[cfg(test)]
mod tests;

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use http::{HeaderMap, Request, StatusCode};
use http_body_util::Full;
use hyper_util::{
    client::legacy::Client,
    rt::{TokioExecutor, TokioTimer},
};
use limits::{CreditLedger, DeploymentLimits, Gate, ObservedSlot, Permit, Window, WindowSource};
use llmux_config::{BudgetGuard, RuntimeConfig};
use llmux_types::{
    leg_state::{park_until, LegStateFile, ParkReason},
    provider, AuthMaterial, Billing, BuildError, ContextOverflow, CredentialSource, Deployment,
    DeploymentIdx, ErrorKind, FreeQuotaLedger, GatewayRequest, GatewayResponse, InboundFormat,
    LegState, ProviderAdapter, ProviderRegistry, QuotaSpec, SpooledBody, SseCommitment, Support,
    UpstreamError,
};
use machine::{Built, Effect, Event, Outcome, Phase, State};
pub use request_log::RequestLog;
use request_log::RequestRecord;
use stats::{AttemptStats, SkipReason};
pub use stats::{CatchAllStats, DeploymentStats, FallbackStats};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
pub use trip::TripRecovery;

/// A rejected request body may be repaired and resent to the same deployment
/// at most this many times (one per removable field).
const MAX_REPAIRS: usize = 3;
use tokio::time::{timeout_at, Instant};

#[derive(Debug, Error)]
pub enum InitError {
    #[error("no registered adapter for provider {0}")]
    UnknownProvider(Arc<str>),
    #[error("deployment has no credential source")]
    MissingCredential,
    #[error("cannot open request log: {0}")]
    RequestLog(std::io::Error),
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

struct Binding {
    adapter: Arc<dyn ProviderAdapter>,
    auth: Option<Arc<dyn CredentialSource>>,
    disabled: Arc<AtomicBool>,
    /// End of a budget-guard park as nanoseconds since the Unix epoch; 0 is
    /// none. The park lapses by itself once the wall clock reaches it. Shared
    /// so a test seam can land a park at an exact point in the request.
    budget_parked_until: Arc<AtomicU64>,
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
}

impl Binding {
    /// When this binding can take another send: the later of the provider
    /// limits, the observed upstream budget, and a budget-guard park. All
    /// three have to be carried into every wait, or the retry hint silently
    /// loses one of them.
    fn available_at(&self, now: Instant, tokens: u64) -> Instant {
        let ready = self.limits.available_at(now, tokens);
        let ready = self
            .observed
            .spent_until(now)
            .map_or(ready, |reset| ready.max(reset));
        let wall = SystemTime::now();
        match self.budget_parked_until(wall) {
            Some(until) => ready.max(now + until.duration_since(wall).unwrap_or_default()),
            None => ready,
        }
    }

    fn admit(&self, tokens: u64) -> Result<Permit, limits::AdmissionDenial> {
        let admit = || {
            self.observed
                .admit(|| self.limits.admit_with_reason(tokens))
        };
        match &self.credit {
            Some(credit) => credit.admit(admit),
            None => admit(),
        }
    }

    /// A repaired resend is another upstream send on the route, so it passes
    /// the same budget-park check as a first send. Without it, a park that
    /// lands after the rejection still gets up to `MAX_REPAIRS` sends.
    fn admit_repair(&self, tokens: u64) -> bool {
        let admit = || {
            self.observed.admit(|| {
                self.limits
                    .admit_repair(tokens)
                    .then_some(())
                    .ok_or(limits::AdmissionDenial::Cooldown)
            })
        };
        self.budget_parked_until(SystemTime::now()).is_none()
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

    fn budget_parked_until(&self, now: SystemTime) -> Option<SystemTime> {
        let until = self.budget_parked_until.load(Ordering::Relaxed);
        (until > epoch_nanos(now)).then(|| UNIX_EPOCH + Duration::from_nanos(until))
    }

    /// Disabled by config or the admin API, or closed by an account trip.
    fn closed(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
            || self.trip.as_ref().is_some_and(|trip| trip.is_tripped())
    }

    fn skip_reason(
        &self,
        support: Support,
        fits: bool,
        output_fits: bool,
        expires_at: Option<SystemTime>,
    ) -> Option<SkipReason> {
        if self.closed() {
            Some(SkipReason::Disabled)
        } else if self.budget_parked_until(SystemTime::now()).is_some() {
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
    groups: Box<[Range<usize>]>,
    /// Smallest deployment context window; requests within it skip per-deployment checks.
    min_context: u32,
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
    admin_enabled: HashMap<Arc<str>, AtomicBool>,
    /// Account trips of owned subscriptions, by credential id.
    trips: HashMap<Arc<str>, Arc<trip::AccountTrip>>,
    /// Shared with the server so a refresh is visible without rebuilding the executor.
    devin_catalog: Arc<LiveModels>,
    http: HttpClient,
    request_log: Option<Arc<RequestLog>>,
    /// The runtime leg state file as last loaded; `[[leg]]` rows seeded the
    /// park slots of this build and `[[ledger]]` rows are read by G6/F4.
    leg_state_file: Arc<LegStateFile>,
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

/// The named shared constraint tables deployments can bind with `shared_quota`.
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
        let same_route = |other: &&Deployment| {
            other.provider == dep.provider
                && other.credential == dep.credential
                && other.base_url == dep.base_url
                && other.upstream_model == dep.upstream_model
                && other.quota == dep.quota
                && other.shared_quota == dep.shared_quota
        };
        if let Some((_, limits)) = shared.iter().find(|(other, _)| same_route(other)) {
            return limits.clone();
        }
        let key = key_windows
            .get(&dep.credential)
            .map_or(&[][..], Vec::as_slice);
        // Route-local quota budgets the route, not each binding variant:
        // siblings differing only in `shared_quota` draw on one local window
        // set — separate windows would double the route's allowance. The
        // family windows below stay per-binding by contrast.
        let same_local_route = |other: &&Deployment| {
            other.provider == dep.provider
                && other.credential == dep.credential
                && other.base_url == dep.base_url
                && other.upstream_model == dep.upstream_model
                && other.quota == dep.quota
        };
        let local = match local_windows
            .iter()
            .find(|(other, _)| same_local_route(other))
        {
            Some((_, windows)) => windows.clone(),
            None => {
                let windows = Window::for_quota(dep.quota.clone());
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
                            })
                        }
                    };
                    shared_caps.push((dep, windows.clone()));
                    windows
                }
            }
        });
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
        // `with_gate` would rebuild private local windows from `dep.quota`;
        // pass only `concurrent` so the deduped route-local set is used.
        let limits = Arc::new(DeploymentLimits::with_gate(
            QuotaSpec {
                concurrent: dep.quota.concurrent,
                ..Default::default()
            },
            &windows,
            gate,
        ));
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

    /// Like [`Executor::new`], but credit reservations for pools whose input
    /// did not change are carried over from `ledgers`. A server that rebuilds
    /// the executor on reload passes the same `CreditLedgers` each time.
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
        let leg_state_file = match leg_state {
            Some(file) => file,
            None => cfg
                .server
                .leg_state_path
                .as_deref()
                .and_then(|path| LegStateFile::load(path).ok())
                .unwrap_or_default(),
        };
        Self::validate(&cfg, registry, &credentials.keys().cloned().collect())?;
        let mut disabled = HashMap::<Arc<str>, Arc<AtomicBool>>::new();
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
        // A credential starts disabled when the config says so or when its
        // owned subscription's trip file survives from an earlier trip.
        let starts_disabled = |id: &Arc<str>| {
            cfg.credential_disabled.contains(id)
                || cfg
                    .subscription_guards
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
                    budget_parked_until: Arc::new(AtomicU64::new(0)),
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
            // One park representation: the state file's parked rows land in
            // the same slot `park_budget_guard` and `budget_parked_until`
            // use, so routing and `deployment_available` agree.
            if let Some(row) = leg_state_file.leg(&dep.id) {
                if row.state == LegState::Parked {
                    binding
                        .budget_parked_until
                        .store(epoch_nanos(park_until(row.parked_until)), Ordering::Relaxed);
                }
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
                let mut start = 0;
                let groups = model
                    .deployments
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
                    groups,
                    min_context: cfg
                        .deployment_candidates(model_idx)
                        .filter_map(|idx| cfg.deployments[idx.0 as usize].max_context)
                        .min()
                        .unwrap_or(u32::MAX),
                }
            })
            .collect();

        let connector = llmux_types::https_connector();
        let mut builder = Client::builder(TokioExecutor::new());
        builder
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .retry_canceled_requests(false);
        Ok(Self {
            catch_all_stats: cfg.server.dashboard_key.is_some().then(Default::default),
            cfg,
            bindings,
            orders,
            admin_enabled: disabled
                .keys()
                .map(|id| (id.clone(), AtomicBool::new(false)))
                .collect(),
            credentials: disabled,
            trips,
            devin_catalog: Arc::new(LiveModels::default()),
            http: builder.build(connector),
            request_log: request_log.map(Arc::new),
            leg_state_file: Arc::new(leg_state_file),
        })
    }

    /// Use the process catalog. A loaded catalog skips a `devin_acp` deployment
    /// whose upstream id is absent, the same way a cooldown does.
    pub fn set_devin_catalog(&mut self, catalog: Arc<LiveModels>) {
        self.devin_catalog = catalog;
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
    /// stale-upstream, context-fit, cooldown, quota, credit, concurrency, and
    /// format gates routing applies before `Send`. The probe is read-only: it
    /// charges no quota, reserves no credit, and takes no concurrency permit.
    pub fn deployment_available(
        &self,
        idx: DeploymentIdx,
        format: InboundFormat,
        needed: u64,
    ) -> bool {
        let idx = index(idx);
        let dep = &self.cfg.deployments[idx];
        let binding = &self.bindings[idx];
        if binding.closed()
            || binding
                .credit
                .as_ref()
                .is_some_and(|credit| credit.denial().is_some())
            || binding.budget_parked_until(SystemTime::now()).is_some()
            || binding.limits.not_provisioned()
            || binding.adapter.supports(format) == Support::No
            || dep.expires_at.is_some_and(|end| SystemTime::now() >= end)
            || self.devin_upstream_missing(dep)
            || !fits_context(dep, needed)
        {
            return false;
        }
        let now = Instant::now();
        binding.available_at(now, needed) == now
    }

    /// Park every deployment on the guard's credential plus its listed extra
    /// deployments until `until`. Returns how many deployments the call
    /// covers. A later reset never shortens an existing park; a park lapses on
    /// its own once `until` passes, so recovery needs no further call.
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

    /// When the deployment's budget park ends, if one is active at `now`.
    pub fn budget_parked_until(&self, deployment: &str, now: SystemTime) -> Option<SystemTime> {
        self.cfg
            .deployments
            .iter()
            .position(|dep| dep.id.as_ref() == deployment)
            .and_then(|idx| self.bindings[idx].budget_parked_until(now))
    }

    /// Park one deployment until `until`, or until its recovery signal when
    /// `until` is `None`. This is the same park slot and the same instant
    /// `budget_parked_until` reports: one park representation, shared with
    /// the budget guard and seeded from the leg state file on every build.
    /// A later call never shortens a park already set for longer. Returns
    /// false for an unknown deployment id.
    pub fn park_deployment(&self, id: &str, reason: ParkReason, until: Option<SystemTime>) -> bool {
        debug_assert!(
            !matches!(
                reason,
                ParkReason::CorrectionToFree | ParkReason::OutOfSubstitutionRange
            ),
            "a candidate marker is not a park reason"
        );
        let until = park_until(until);
        match self.binding_index(id) {
            Some(idx) => {
                self.bindings[idx]
                    .budget_parked_until
                    .fetch_max(epoch_nanos(until), Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Clear the park on a deployment: its recovery signal arrived, or an
    /// operator revived it by hand. Config `disabled = true` is not a park
    /// and is never touched, so the state file can never enable what the
    /// config disables: on a config-disabled (or tripped, or expired) leg
    /// the park slot is cleared but the call returns false, because nothing
    /// revived. Returns false when the deployment is unknown or was not
    /// parked.
    pub fn recover_deployment(&self, id: &str) -> bool {
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                let was = binding.budget_parked_until.swap(0, Ordering::Relaxed);
                was > 0 && !binding.closed()
            }
            None => false,
        }
    }

    /// The leg's routing state: config-disabled and tripped legs are never
    /// `Active` regardless of the state file.
    pub fn leg_state(&self, id: &str) -> Option<LegState> {
        match self.binding_index(id) {
            Some(idx) => {
                let binding = &self.bindings[idx];
                // Closed by config or a trip, or parked (state file, budget
                // guard or `park_deployment`): never selected either way.
                let state = if binding.closed()
                    || binding.budget_parked_until(SystemTime::now()).is_some()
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
    pub fn leg_ledger(&self, id: &str) -> Option<&FreeQuotaLedger> {
        self.leg_state_file
            .ledger
            .iter()
            .find(|row| row.id == id)
            .map(|row| &row.ledger)
    }

    /// Whether the credential is disabled in routing; `None` for unknown ids.
    pub fn credential_disabled(&self, id: &str) -> Option<bool> {
        self.credentials
            .get(id)
            .map(|flag| flag.load(Ordering::Relaxed))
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
        if trip.observe(&binding.disabled, error, auth_fatal, dep.expires_at) {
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
                    Some(
                        binding.stats.as_ref()?.snapshot(
                            &model.name,
                            dep,
                            stats::LiveState {
                                disabled: binding.closed(),
                                not_provisioned: binding.limits.not_provisioned(),
                                cooldown_ms: binding
                                    .limits
                                    .cooldown_until(now)
                                    .map(|end| (end.duration_since(now).as_millis() as u64).max(1)),
                                cooldown_scope: binding.limits.cooldown_scope(now),
                                in_flight: binding.limits.inflight(),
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
                candidate_selection: None,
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
        result.map_err(|error| RoutedError {
            deployment: trace
                .last_attempted
                .map(|idx| self.cfg.deployments[idx].id.clone()),
            attempts: trace.attempts,
            error,
        })
    }

    async fn route(
        &self,
        req: GatewayRequest,
        replay: Option<Arc<SpooledBody>>,
        billed_allowed: bool,
        trace: &mut RouteTrace,
    ) -> Result<RoutedResponse, GatewayError> {
        let model_idx = self
            .cfg
            .model_names
            .get(req.model.as_ref())
            .copied()
            .or_else(|| {
                let catch_all = self.cfg.catch_all?;
                if req.model.as_ref() == "*" {
                    return None;
                }
                let requested = req.model.to_ascii_lowercase();
                let excluded = self.cfg.catch_all_exclude.iter().any(|pattern| {
                    pattern.strip_suffix('*').map_or_else(
                        || requested == *pattern,
                        |prefix| requested.starts_with(prefix),
                    )
                });
                (!excluded).then_some(catch_all)
            })
            .ok_or(GatewayError::UnknownModel)?;
        let model = &self.cfg.models[model_idx];
        if req.stream && !model.capabilities.stream {
            return Err(GatewayError::UnsupportedStream);
        }
        let order = &self.orders[model_idx];
        let needed =
            u64::from(req.est_input_tokens) + u64::from(req.max_output_tokens.unwrap_or(0));
        let check_context = needed > u64::from(order.min_context);
        let fits = |dep: &Deployment| !check_context || fits_context(dep, needed);
        let output_fits = |dep: &Deployment| fits_output(dep, req.stream, req.max_output_tokens);
        let billing_eligible = |billing: Billing| {
            (billing == Billing::Billed && billed_allowed)
                || billing.eligible(req.free_only, req.owned_subscription)
        };
        if check_context {
            let mut limit = None;
            for idx in self.cfg.deployment_candidates(model_idx) {
                let dep = &self.cfg.deployments[index(idx)];
                let binding = &self.bindings[index(idx)];
                // Legs routing can never use for this request do not define
                // its context limit: a parked leg, or a billed leg under
                // free-only (truncating would not make either usable).
                if binding.closed()
                    || binding.budget_parked_until(SystemTime::now()).is_some()
                    || !billing_eligible(dep.billing)
                    || binding.limits.not_provisioned()
                    || binding.adapter.supports(req.format) == Support::No
                    || dep.expires_at.is_some_and(|end| SystemTime::now() >= end)
                {
                    continue;
                }
                if fits(dep) {
                    limit = None;
                    break;
                }
                limit = limit.max(dep.max_context);
            }
            if let Some(limit) = limit {
                if self.cfg.server.dashboard_key.is_some() {
                    for idx in self.cfg.deployment_candidates(model_idx) {
                        let binding = &self.bindings[index(idx)];
                        let dep = &self.cfg.deployments[index(idx)];
                        let support = binding.adapter.supports(req.format);
                        if let Some(reason) = binding.skip_reason(
                            support,
                            fits(dep),
                            output_fits(dep),
                            dep.expires_at,
                        ) {
                            binding.record_skip(reason);
                        }
                    }
                }
                return Err(GatewayError::ContextLengthExceeded {
                    limit,
                    prompt_tokens: req.est_input_tokens,
                    max_output_tokens: req.max_output_tokens,
                    middle_out: req.context_overflow.unwrap_or(model.context_overflow)
                        == ContextOverflow::MiddleOut,
                });
            }
        }
        // A leg whose quota dies at a deadline promotes itself until then:
        // `priority_boost_until` reprioritizes per request, so regrouping is
        // recomputed only for models that carry one.
        let upgrade_deployments = self
            .cfg
            .model_upgrade_deployments
            .get(&model_idx)
            .map(|deployments| &deployments[..])
            .unwrap_or(&[]);
        let has_upgrades = !upgrade_deployments.is_empty();
        let boosted = self.cfg.deployment_candidates(model_idx).any(|idx| {
            self.cfg.deployments[index(idx)]
                .priority_boost_until
                .is_some()
        });
        let ordered;
        let (deployments, groups): (&[DeploymentIdx], &[Range<usize>]) =
            if boosted || billed_allowed || has_upgrades {
                let now = SystemTime::now();
                let mut legs: Vec<DeploymentIdx> = model.deployments.to_vec();
                legs.extend(upgrade_deployments.iter().copied());
                let exact = &model.deployments;
                let rank = |idx: DeploymentIdx| {
                    let dep = &self.cfg.deployments[index(idx)];
                    // An ordinary upgrade pair ranks the four candidate classes
                    // as free exact, free upgrade, billed exact, billed upgrade.
                    // An explicitly configured approved-shape exception instead
                    // keeps every exact candidate ahead of upgrade supply, with
                    // the same free/owned/billed order inside each exactness.
                    // Without an upgrade pair the previous ordering is kept
                    // exactly: billed is the free-only `billed_allow`
                    // exception and the exact flag is constant.
                    if has_upgrades {
                        if self.cfg.exact_first_upgrade_requests.contains(&model_idx) {
                            (
                                !exact.contains(&idx),
                                dep.billing != Billing::Free,
                                dep.billing == Billing::Billed,
                                effective_priority(dep, now),
                            )
                        } else {
                            (
                                dep.billing != Billing::Free,
                                !exact.contains(&idx),
                                dep.billing == Billing::Billed,
                                effective_priority(dep, now),
                            )
                        }
                    } else {
                        let billed = billed_allowed && dep.billing == Billing::Billed;
                        (billed, false, billed, effective_priority(dep, now))
                    }
                };
                legs.sort_by_key(|idx| rank(*idx));
                let mut start = 0;
                let groups: Vec<Range<usize>> = legs
                    .chunk_by(|a, b| rank(*a) == rank(*b))
                    .map(|group| {
                        let end = start + group.len();
                        let range = start..end;
                        start = end;
                        range
                    })
                    .collect();
                ordered = (legs, groups);
                (&ordered.0[..], &ordered.1[..])
            } else {
                (&model.deployments[..], &order.groups[..])
            };
        trace.candidates_total = Some(deployments.len());
        let deadline = Instant::now() + self.cfg.server.request_timeout;
        let sequence = if groups.iter().any(|group| group.len() > 1) {
            cache_seed_for_request(&req, replay.as_ref(), deadline)
                .await?
                .unwrap_or_else(|| order.next.fetch_add(1, Ordering::Relaxed))
        } else {
            0
        };
        let mut last_transient = None;
        let mut incompatible = Vec::new();
        let mut unavailable = false;
        let mut machine = State::new(self.cfg.routing.max_attempts as u32);
        let mut terminal_quota_until = None;
        let mut credit_blocked = HashSet::<String>::new();
        // Credit denials seen this request, by ledger. They decide the
        // honest Retry-After when every candidate is refused for credit.
        let mut credit_denied = Vec::<Arc<CreditLedger>>::new();
        // Credit-backed routes limited by their upstream this request, by
        // ledger. The limit is the upstream's cooldown, not a credit denial:
        // the route itself stays a recovery instant for the hint.
        let mut credit_limited = Vec::<Arc<CreditLedger>>::new();
        let terminal_quota_cooldown = |binding: &Binding, now| {
            (!binding.adapter.fallback_on_quota_exhausted())
                .then(|| binding.limits.quota_cooldown_until(now))
                .flatten()
        };
        let blocked_by_terminal_quota =
            |dep: &Deployment| dep.billing != Billing::Free || dep.fallback;
        'groups: for group in groups {
            let shift = sequence % group.len();
            let (before, after) = deployments[group.clone()].split_at(shift);
            for &idx in after.iter().chain(before) {
                let idx = index(idx);
                trace.candidates_considered += 1;
                let dep = &self.cfg.deployments[idx];
                let binding = &self.bindings[idx];
                let support = binding.adapter.supports(req.format);
                let now = Instant::now();
                terminal_quota_until =
                    terminal_quota_until.max(terminal_quota_cooldown(binding, now));
                if binding.credit.is_some() && credit_blocked.contains(&Self::credit_scope(dep)) {
                    trace.record_candidate_skip("credit_pool_isolated");
                    unavailable = true;
                    continue;
                }
                // Skipping a leg for billing is not dead evidence: only an
                // upstream's own model-not-found counts.
                if !billing_eligible(dep.billing) {
                    trace.record_candidate_skip("free_only_billed");
                    continue;
                }
                if terminal_quota_until.is_some() && blocked_by_terminal_quota(dep) {
                    trace.record_candidate_skip("terminal_quota_billed");
                    continue;
                }
                machine.select();
                let mut skip_reason =
                    binding.skip_reason(support, fits(dep), output_fits(dep), dep.expires_at);
                let mut skip_log_key = skip_reason.map(skip_reason_log_key);
                let mut event = if skip_reason.is_some() {
                    Event::Ineligible
                } else if support != Support::Convert
                    && binding.limits.cooldown_until(now).is_some()
                {
                    skip_reason = Some(SkipReason::Cooldown);
                    skip_log_key = Some("cooldown");
                    Event::Cooling
                } else if support != Support::Convert && self.devin_upstream_missing(dep) {
                    skip_reason = Some(SkipReason::UpstreamUnavailable);
                    skip_log_key = Some("upstream_unavailable");
                    Event::Cooling
                } else if now >= deadline {
                    Event::DeadlinePassed
                } else {
                    Event::Eligible
                };
                let mut permit = None;
                let mut upstream = None;
                let mut attempt_request = None;
                let mut attempt_deadline = deadline;
                let mut result = Err(GatewayError::Internal);
                loop {
                    match machine.step(event) {
                        Effect::StopGroups => break 'groups,
                        Effect::Skip {
                            unavailable: cooling,
                        } => {
                            if let Some(reason) = skip_reason {
                                binding.record_skip(reason);
                            }
                            trace
                                .record_candidate_skip(skip_log_key.unwrap_or("admission_limited"));
                            // An ineligible candidate that is closed, parked
                            // or expired is unavailable, not evidence that the
                            // request itself is invalid.
                            if cooling
                                || matches!(
                                    skip_reason,
                                    Some(
                                        SkipReason::Disabled
                                            | SkipReason::BudgetParked
                                            | SkipReason::NotProvisioned
                                            | SkipReason::Expired
                                    )
                                )
                            {
                                unavailable = true;
                            }
                            if cooling {
                                last_transient = None;
                            }
                            break;
                        }
                        Effect::FailTimeout => {
                            return Err(GatewayError::Client(UpstreamError::Timeout));
                        }
                        Effect::Admit if machine.phase == Phase::Admit => {
                            if replay.is_some() && attempt_request.is_none() {
                                attempt_request = Some({
                                    let materialize =
                                        materialize_attempt_request(&req, replay.as_ref());
                                    tokio::pin!(materialize);
                                    let materialized = tokio::select! {
                                        biased;
                                        result = &mut materialize => Ok(result),
                                        _ = tokio::time::sleep_until(deadline) => Err(()),
                                    };
                                    match materialized {
                                        Ok(Ok(request)) => request,
                                        Ok(Err(error)) => return Err(error),
                                        Err(()) => {
                                            return Err(GatewayError::Client(
                                                UpstreamError::Timeout,
                                            ))
                                        }
                                    }
                                });
                            }
                            permit = if support == Support::Convert {
                                None
                            } else {
                                match binding.admit(needed) {
                                    Ok(permit) => Some(permit),
                                    Err(denial) => {
                                        if denial.is_credit() {
                                            credit_blocked.insert(Self::credit_scope(dep));
                                            credit_denied.extend(binding.credit.clone());
                                        }
                                        skip_reason = Some(deny_reason(denial));
                                        skip_log_key = Some(denial.log_key());
                                        None
                                    }
                                }
                            };
                            event = Event::Admit {
                                permit: support == Support::Convert || permit.is_some(),
                            };
                        }
                        Effect::Build => {
                            if attempt_request.is_none() {
                                attempt_request =
                                    Some(materialize_attempt_request(&req, replay.as_ref()).await?);
                            }
                            let request = attempt_request.as_ref().expect("attempt request");
                            attempt_deadline = deadline.min(Instant::now() + dep.timeout);
                            let built = timeout_at(
                                attempt_deadline,
                                Self::build_request(request, dep, binding),
                            )
                            .await;
                            event = Event::Built(match &built {
                                Ok(Err(BuildError::UnsupportedConversion)) => Built::Unsupported,
                                // No usable credential material: a request
                                // built on it can never reach upstream, so
                                // try one refresh instead of aborting the
                                // whole request as `internal`.
                                Ok(Err(BuildError::InvalidAuth)) => Built::Auth,
                                _ => Built::Other,
                            });
                            upstream = Some(built);
                        }
                        Effect::Incompatible => {
                            binding.record_skip(SkipReason::UnsupportedConversion);
                            trace.record_candidate_skip("unsupported_conversion");
                            incompatible.push(idx);
                            break;
                        }
                        Effect::Admit => {
                            if binding.budget_parked_until(SystemTime::now()).is_some() {
                                // A budget park that landed while the body was
                                // read or the request built also recalls the
                                // permit: a parked leg is never sent traffic.
                                permit = None;
                                skip_reason = Some(SkipReason::BudgetParked);
                                skip_log_key = Some("budget_parked");
                            } else if binding.limits.cooldown_until(Instant::now()).is_some() {
                                // A cooldown that landed during the build
                                // recalls even a permit granted before it, so
                                // a cooling deployment is never sent traffic.
                                permit = None;
                                skip_reason = Some(SkipReason::Cooldown);
                                skip_log_key = Some("cooldown");
                            } else if permit.is_none() {
                                // Convert deployments admit here, after a
                                // successful conversion build.
                                permit = match binding.admit(needed) {
                                    Ok(permit) => Some(permit),
                                    Err(denial) => {
                                        if denial.is_credit() {
                                            credit_blocked.insert(Self::credit_scope(dep));
                                            credit_denied.extend(binding.credit.clone());
                                        }
                                        skip_reason = Some(deny_reason(denial));
                                        skip_log_key = Some(denial.log_key());
                                        None
                                    }
                                };
                            }
                            event = Event::Gate {
                                permit: permit.is_some(),
                            };
                        }
                        Effect::Send => {
                            let upstream = upstream.take().expect("built before send");
                            if matches!(
                                upstream,
                                Ok(Err(BuildError::InvalidBody
                                    | BuildError::UnsupportedFormat
                                    | BuildError::ProviderContractViolation))
                            ) {
                                return Err(GatewayError::InvalidRequest);
                            }
                            let attempt_model = binding.adapter.upstream_model_for_attempt(
                                attempt_request.as_ref().expect("attempt request"),
                                dep,
                            );
                            trace.upstream_model = Some(attempt_model.clone());
                            trace.attempts = machine.attempts as _;
                            // A retry on the same deployment after a refresh
                            // is not a failover; moving to another one is.
                            if let Some(prev) = trace.last_attempted.filter(|prev| *prev != idx) {
                                if let Some(stats) = &self.bindings[prev].stats {
                                    stats.record_handoff();
                                }
                            }
                            trace.last_attempted = Some(idx);
                            let timed_out = Err(GatewayError::Client(UpstreamError::Timeout));
                            // A failed or timed-out build sent nothing upstream,
                            // so it leaves no leg.
                            let sent = matches!(upstream, Ok(Ok(_)));
                            result = match upstream {
                                Ok(Ok(upstream)) => timeout_at(
                                    attempt_deadline,
                                    self.attempt(
                                        attempt_request.as_ref().expect("attempt request"),
                                        dep,
                                        binding,
                                        upstream,
                                        needed,
                                        trace,
                                    ),
                                )
                                .await
                                .unwrap_or(timed_out),
                                Ok(Err(build_error)) => {
                                    trace.build_error =
                                        Some(request_log::build_error_kind(&build_error));
                                    Err(GatewayError::Internal)
                                }
                                Err(_) => timed_out,
                            };
                            if let Err(GatewayError::Client(error)) = &result {
                                trace.last_upstream_error_kind =
                                    Some(request_log::upstream_error_kind(error));
                            }
                            if let Some(stats) = &binding.stats {
                                stats.record_attempt(result.as_ref().err());
                            }
                            if sent {
                                trace.legs.push(request_log::AttemptLeg {
                                    deployment: dep.id.as_ref().into(),
                                    provider: dep.provider.0.as_ref().into(),
                                    upstream_model: attempt_model.as_ref().into(),
                                    outcome: result
                                        .as_ref()
                                        .map_or_else(request_log::error_kind, |_| "routed"),
                                    status: trace.current_leg_status,
                                    error_detail: result.as_ref().err().and_then(
                                        |error| match error {
                                            GatewayError::Client(error) => {
                                                request_log::upstream_error_detail(error)
                                            }
                                            _ => None,
                                        },
                                    ),
                                });
                            }
                            last_transient = None;
                            event = Event::Result(match &result {
                                Ok(_) => Outcome::Success,
                                Err(GatewayError::Client(UpstreamError::Auth { refreshable })) => {
                                    // Expired deployments never retry.
                                    Outcome::Refreshable {
                                        can_refresh: binding.auth.is_some()
                                            && *refreshable
                                            && dep
                                                .expires_at
                                                .is_none_or(|end| SystemTime::now() < end),
                                    }
                                }
                                Err(GatewayError::Client(UpstreamError::RateLimited {
                                    ..
                                })) => Outcome::Limited {
                                    fallback: self
                                        .cfg
                                        .routing
                                        .fallback_on
                                        .contains(&ErrorKind::RateLimited),
                                },
                                Err(GatewayError::Client(
                                    UpstreamError::QuotaExhausted { .. }
                                    | UpstreamError::DeploymentQuotaExhausted { .. },
                                )) => Outcome::QuotaExhausted {
                                    fallback: self
                                        .cfg
                                        .routing
                                        .fallback_on
                                        .contains(&ErrorKind::QuotaExhausted)
                                        && binding.adapter.fallback_on_quota_exhausted(),
                                },
                                Err(GatewayError::Client(UpstreamError::NotProvisioned)) => {
                                    Outcome::NotProvisioned
                                }
                                Err(GatewayError::Client(UpstreamError::ModelNotFound {
                                    ..
                                })) => Outcome::ModelNotFound,
                                Err(GatewayError::Client(
                                    UpstreamError::Server { .. }
                                    | UpstreamError::Timeout
                                    | UpstreamError::Connect
                                    | UpstreamError::StreamBroken { .. },
                                )) => Outcome::Transient,
                                Err(_) => Outcome::Fatal,
                            });
                        }
                        Effect::Respond => {
                            if self.cfg.catch_all == Some(model_idx) {
                                if let Some(stats) = &self.catch_all_stats {
                                    stats.lock().unwrap().record(&req.model);
                                }
                            }
                            let Ok(response) = result else {
                                unreachable!("respond follows success")
                            };
                            if matches!(response, GatewayResponse::Complete { .. }) {
                                binding.limits.succeeded();
                            }
                            return Ok(RoutedResponse {
                                deployment: dep.id.clone(),
                                attempts: machine.attempts as _,
                                response: match permit.take() {
                                    Some(permit) => hold_permit(response, permit),
                                    None => response,
                                },
                            });
                        }
                        Effect::Abort => {
                            // A request-level refusal can still carry an
                            // account warning on an owned subscription.
                            if let Some(trip) = &binding.trip {
                                self.account_signal(trip, binding, dep, Outcome::Fatal, &result);
                            }
                            return result.map(|_| unreachable!("abort follows an error"));
                        }
                        Effect::Refresh => {
                            // A send-phase refresh retries a request upstream
                            // already saw, so its retry needs a fresh admission.
                            // A build-time refresh happens before anything is
                            // sent: keep the original unsent admission so the
                            // same send is not charged twice.
                            if !machine.refresh_for_build {
                                drop(permit.take());
                            }
                            let refreshed = match binding.auth.as_ref() {
                                Some(source) => {
                                    match timeout_at(deadline, source.refresh()).await {
                                        Ok(result) => result.is_ok(),
                                        // The request ran out of time, not the credential:
                                        // a refresh cut off here may still finish (Dahl
                                        // rotation runs detached), so do not latch the
                                        // credential disabled.
                                        Err(_) => {
                                            return Err(GatewayError::Client(
                                                UpstreamError::Timeout,
                                            ))
                                        }
                                    }
                                }
                                None => false,
                            };
                            event = Event::Refreshed(refreshed);
                        }
                        Effect::Apply {
                            outcome,
                            stop_groups,
                        } => {
                            drop(permit.take());
                            if binding.credit.is_some()
                                && matches!(
                                    outcome,
                                    Outcome::Limited { .. } | Outcome::QuotaExhausted { .. }
                                )
                            {
                                credit_blocked.insert(Self::credit_scope(dep));
                                credit_limited.extend(binding.credit.clone());
                            }
                            if let Some(trip) = &binding.trip {
                                self.account_signal(trip, binding, dep, outcome, &result);
                            }
                            match (outcome, result) {
                                (Outcome::AuthFatal, _) => {
                                    // An expired deployment must not poison the
                                    // credential's shared disabled flag.
                                    if dep.expires_at.is_none_or(|end| SystemTime::now() < end) {
                                        binding.disabled.store(true, Ordering::Relaxed);
                                    }
                                    // A credential that cannot be built or
                                    // refreshed makes the candidate
                                    // unavailable, not the request invalid.
                                    unavailable = true;
                                }
                                (
                                    _,
                                    Err(GatewayError::Client(UpstreamError::RateLimited {
                                        retry_after,
                                        ..
                                    })),
                                ) => {
                                    rate_limited(
                                        dep.billing,
                                        &binding.limits,
                                        &binding.key_peers,
                                        retry_after,
                                        (
                                            self.cfg.cooldown.default,
                                            self.cfg.cooldown.max,
                                            self.cfg.cooldown.quota_max,
                                        ),
                                    );
                                }
                                (
                                    _,
                                    Err(GatewayError::Client(
                                        UpstreamError::DeploymentQuotaExhausted { reset_at },
                                    )),
                                ) => {
                                    cool_deployment(
                                        &binding.limits,
                                        reset_at,
                                        self.cfg.cooldown.default,
                                        self.cfg.cooldown.max,
                                        self.cfg.cooldown.quota_max,
                                    );
                                }
                                (
                                    _,
                                    Err(GatewayError::Client(UpstreamError::QuotaExhausted {
                                        reset_at,
                                    })),
                                ) => {
                                    cool_credential(
                                        &binding.limits,
                                        &binding.observed,
                                        &binding.key_peers,
                                        reset_at,
                                        self.cfg.cooldown.default,
                                        self.cfg.cooldown.max,
                                        self.cfg.cooldown.quota_max,
                                    );
                                    terminal_quota_until = terminal_quota_until
                                        .max(terminal_quota_cooldown(binding, Instant::now()));
                                }
                                (Outcome::NotProvisioned, Err(GatewayError::Client(err))) => {
                                    // The credential itself works: only this
                                    // leg is parked, until the config reloads.
                                    binding.limits.mark_not_provisioned();
                                    incompatible.push(idx);
                                    last_transient = Some(err);
                                }
                                (Outcome::ModelNotFound, Err(GatewayError::Client(err))) => {
                                    incompatible.push(idx);
                                    last_transient = Some(err);
                                }
                                (_, Err(GatewayError::Client(err))) => last_transient = Some(err),
                                _ => {}
                            }
                            if stop_groups {
                                break 'groups;
                            }
                            break;
                        }
                    }
                }
            }
        }
        if let Some(err) = last_transient {
            return Err(GatewayError::Client(err));
        }
        if machine.attempts == 0 && !unavailable && !incompatible.is_empty() {
            return Err(GatewayError::InvalidRequest);
        }
        // The next request can use any compatible deployment, subject to a
        // terminal-quota cooldown that still blocks paid and fallback legs.
        let now = Instant::now();
        let earliest = self
            .cfg
            .deployment_candidates(model_idx)
            .filter(|idx| !incompatible.contains(&index(*idx)))
            .filter(|idx| {
                let dep = &self.cfg.deployments[index(*idx)];
                billing_eligible(dep.billing)
                    && fits(dep)
                    && dep.expires_at.is_none_or(|end| SystemTime::now() < end)
                    && !self.devin_upstream_missing(dep)
            })
            // A leg kept out by another pool's credit denial on the same
            // account scope cannot serve this request; its own unused credit
            // is not a recovery instant. The route that caused the block is
            // not kept out: a denied one carries the reset the hint must
            // name, and an upstream-limited one carries its cooldown.
            .filter(|idx| {
                let dep = &self.cfg.deployments[index(*idx)];
                let binding = &self.bindings[index(*idx)];
                let blocked_ledger = |ledgers: &[Arc<CreditLedger>]| {
                    ledgers.iter().any(|ledger| {
                        binding
                            .credit
                            .as_ref()
                            .is_some_and(|credit| Arc::ptr_eq(credit, ledger))
                    })
                };
                let isolated = binding.credit.is_some()
                    && credit_blocked.contains(&Self::credit_scope(dep))
                    && !blocked_ledger(&credit_denied)
                    && !blocked_ledger(&credit_limited);
                !isolated
            })
            .map(|idx| {
                (
                    &self.cfg.deployments[index(idx)],
                    &self.bindings[index(idx)],
                )
            })
            .filter(|(_, binding)| {
                !binding.closed()
                    && !binding.limits.not_provisioned()
                    && binding.adapter.supports(req.format) != Support::No
            })
            .filter_map(|(dep, binding)| {
                // A credit denial carries its own honest wait: the pool's
                // reset instant. A pool with no reset in its input never
                // admits again on its own, so it contributes no instant;
                // `now` here would tell the client to retry at once.
                if credit_denied.iter().any(|ledger| {
                    binding
                        .credit
                        .as_ref()
                        .is_some_and(|credit| Arc::ptr_eq(credit, ledger))
                }) {
                    return binding
                        .credit
                        .as_ref()
                        .and_then(|credit| {
                            credit
                                .retry_at()
                                .and_then(|reset| reset.duration_since(SystemTime::now()).ok())
                        })
                        .map(|wait| now + wait);
                }
                let ready = binding.available_at(now, needed);
                Some(if blocked_by_terminal_quota(dep) {
                    ready.max(terminal_quota_until.unwrap_or(now))
                } else {
                    ready
                })
            })
            .min();
        // The hint is the soonest recovery among the remaining candidates.
        // A spent pool without a reset in its input contributes no instant,
        // so a denial that is the only candidate leaves the header out
        // rather than promising `0`.
        let retry_after = earliest.map(|ready| ready.saturating_duration_since(Instant::now()));
        trace.candidate_retry_after = retry_after;
        Err(GatewayError::AllCandidatesExhausted {
            attempts: machine.attempts as _,
            retry_after,
        })
    }

    async fn build_request(
        req: &GatewayRequest,
        dep: &Deployment,
        binding: &Binding,
    ) -> Result<Request<Bytes>, BuildError> {
        let auth = binding
            .auth
            .as_ref()
            .map_or(Ok(AuthMaterial::None), |source| source.current())
            .map_err(|_| BuildError::InvalidAuth)?;
        binding.adapter.build_request(req, dep, &auth).await
    }

    /// A provider id found only in an error body still gets recorded, so a
    /// flag matched by `request_id` works for rejected requests too.
    fn record_error_request_id(
        adapter: &dyn ProviderAdapter,
        error: &UpstreamError,
        trace: &mut RouteTrace,
    ) {
        let body = match error {
            UpstreamError::BadRequest { body, .. } | UpstreamError::ModelNotFound { body, .. } => {
                body
            }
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
        upstream: Request<Bytes>,
        needed: u64,
        trace: &mut RouteTrace,
    ) -> Result<GatewayResponse, GatewayError> {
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
                            if !binding.admit_repair(needed) {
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
                            });
                            upstream = Request::from_parts(parts, repaired);
                            repairs += 1;
                        }
                        parsed => break parsed.map_err(GatewayError::Client)?,
                    }
                }
            }
        };

        let response = match response {
            GatewayResponse::Complete { .. } if !req.stream => {
                if let GatewayResponse::Complete { headers, body, .. } = &response {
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
                let idle_timeout = self.cfg.server.request_timeout.min(dep.timeout);
                let cooldown = (
                    self.cfg.cooldown.default,
                    self.cfg.cooldown.max,
                    self.cfg.cooldown.quota_max,
                );
                let billing = dep.billing;
                let events = stream::unfold(
                    Some((
                        events,
                        binding.stats.clone(),
                        binding.limits.clone(),
                        binding.observed.clone(),
                        binding.key_peers.clone(),
                        Box::pin(tokio::time::sleep(idle_timeout)),
                        binding
                            .trip
                            .clone()
                            .map(|trip| (trip, binding.disabled.clone(), dep.expires_at)),
                    )),
                    move |state| async move {
                        let (mut events, stats, limits, observed, key_peers, mut idle, trip) =
                            state?;
                        // Measure idle from each poll, not from the last event: a
                        // downstream pause must not eat into the upstream idle window.
                        idle.as_mut().reset(Instant::now() + idle_timeout);
                        let error = tokio::select! {
                            next = events.next() => match next {
                                Some(Ok(event)) => {
                                    return Some((
                                        Ok(event),
                                        Some((events, stats, limits, observed, key_peers, idle, trip)),
                                    ));
                                }
                                Some(Err(err)) => err,
                                None => {
                                    limits.succeeded();
                                    return None;
                                }
                            },
                            () = &mut idle => UpstreamError::Timeout,
                        };
                        if let Some(stats) = &stats {
                            stats.record_stream_error(error.kind());
                        }
                        match &error {
                            UpstreamError::RateLimited { retry_after, .. } => {
                                // Committed bytes are never replayed, but the
                                // account still has to stop taking requests.
                                rate_limited(billing, &limits, &key_peers, *retry_after, cooldown);
                            }
                            UpstreamError::DeploymentQuotaExhausted { reset_at } => {
                                cool_deployment(
                                    &limits, *reset_at, cooldown.0, cooldown.1, cooldown.2,
                                );
                            }
                            UpstreamError::QuotaExhausted { reset_at } => {
                                cool_credential(
                                    &limits, &observed, &key_peers, *reset_at, cooldown.0,
                                    cooldown.1, cooldown.2,
                                );
                            }
                            UpstreamError::NotProvisioned => {
                                limits.mark_not_provisioned();
                            }
                            _ => {}
                        }
                        // A committed stream's failure still speaks about an
                        // owned subscription's account.
                        if let Some((trip, disabled, expires_at)) = &trip {
                            let auth_fatal =
                                matches!(error, UpstreamError::Auth { refreshable: false });
                            if trip.observe(disabled, Some(&error), auth_fatal, *expires_at) {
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
    }
}

/// Nanoseconds since the Unix epoch, saturating; pre-epoch times are 0.
fn epoch_nanos(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
    })
}

/// A refused admission is a cooldown when the deployment is cooling — even
/// one that landed after the caller's own check — and a quota or concurrency
/// limit otherwise.
fn deny_reason(denial: limits::AdmissionDenial) -> SkipReason {
    if denial == limits::AdmissionDenial::Cooldown {
        SkipReason::Cooldown
    } else {
        SkipReason::AdmissionLimited
    }
}

/// A 429 from a leg, before or after its response committed. On an owned
/// subscription it is an account signal: every leg on the account parks until
/// the provider's `Retry-After` (capped by `quota_max`) or, without a hint,
/// the strike backoff, so no sibling model bursts retries at it. Any other leg
/// cools down alone.
fn rate_limited(
    billing: Billing,
    limits: &DeploymentLimits,
    peers: &[Arc<DeploymentLimits>],
    retry_after: Option<Duration>,
    (default, max, quota_max): (Duration, Duration, Duration),
) {
    if billing == Billing::OwnedSubscription {
        park_credential(limits, peers, retry_after, default, max, quota_max);
    } else {
        limits.limited(retry_after, default, max);
    }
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
    reset_at: Option<SystemTime>,
    default: Duration,
    max: Duration,
    quota_max: Duration,
) {
    let hint = reset_at.map(|reset| reset.duration_since(SystemTime::now()).unwrap_or_default());
    limits.deployment_quota_limited(hint, default, max, quota_max);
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
    let until = park_credential(limits, peers, hint, default, max, quota_max);
    if hint.is_some() {
        // An explicit reset is a known, empty window; an unhinted backoff is
        // only an estimate and records none.
        observed.record(0, until, WindowSource::QuotaError);
    }
}

/// Parks `limits` and cools every peer on the same credential; returns when
/// `limits` reopens.
fn park_credential(
    limits: &DeploymentLimits,
    peers: &[Arc<DeploymentLimits>],
    hint: Option<Duration>,
    default: Duration,
    max: Duration,
    quota_max: Duration,
) -> Instant {
    let until = limits.quota_limited(hint, default, max, quota_max);
    for peer in peers {
        match hint {
            // An explicit reset is authoritative: the peers' cooldowns follow
            // the same quota cap, not the backoff estimate cap.
            Some(wait) => {
                peer.cool_down_credential(wait.min(quota_max));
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
