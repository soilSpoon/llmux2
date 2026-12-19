use llmux_config::CreditPool;
use llmux_types::{FixedUnit, LimitObservation, PricePerMtok, QuotaSpec, SubscriptionGuard};
use serde::Serialize;

use crate::request_log::TokenUsage;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, SystemTime},
};
use tokio::time::Instant;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3_600);
const DAY: Duration = Duration::from_secs(86_400);
const CONCURRENCY_RETRY: Duration = Duration::from_secs(1);
const RESETLESS_402_PARK_AFTER: u32 = 4;
const RESETLESS_402_PARK_FOR: Duration = Duration::from_secs(6 * 3_600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdmissionDenial {
    Cooldown,
    Quota402Parked,
    Probe,
    Concurrency,
    RequestsPerMinute,
    RequestsPerHour,
    RequestsPerDay,
    TokensPerMinute,
    TokensPerDay,
    FixedRequests,
    FixedTokens,
    /// The provider-reported request budget is spent until its reset.
    ObservedQuota,
    /// Trusted credit input is absent or incomplete.
    CreditMissing,
    /// Trusted credit input is past its freshness or reset instant.
    CreditStale,
    /// The credit pool's upper bound is fully reserved.
    CreditExhausted,
}

impl AdmissionDenial {
    pub fn log_key(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::Quota402Parked => "quota_402_parked",
            Self::Probe => "limit_probe",
            Self::Concurrency => "concurrency_limited",
            Self::RequestsPerMinute => "rpm_limited",
            Self::RequestsPerHour => "rph_limited",
            Self::RequestsPerDay => "rpd_limited",
            Self::TokensPerMinute => "tpm_limited",
            Self::TokensPerDay => "tpd_limited",
            Self::FixedRequests => "fixed_request_quota",
            Self::FixedTokens => "fixed_token_quota",
            Self::ObservedQuota => "observed_quota",
            Self::CreditMissing => "credit_input_missing",
            Self::CreditStale => "credit_input_stale",
            Self::CreditExhausted => "credit_budget_exhausted",
        }
    }

    pub fn is_credit(self) -> bool {
        matches!(
            self,
            Self::CreditMissing | Self::CreditStale | Self::CreditExhausted
        )
    }
}

/// Where an observed quota window came from. Observation is passive: the
/// gateway reads what upstream already returned to a buyer request and
/// never spends quota to learn a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WindowSource {
    /// `x-ratelimit-remaining-*` with a reset on a successful response.
    ResponseHeader,
    /// A classified quota exhaustion that carried an explicit reset.
    QuotaError,
}

/// A request window the provider reported for an upstream route: the budget
/// it said was left, what this gateway has admitted against it since, and
/// when the provider said it resets. The provider's cap and window start are
/// not reported by these signals, so they are not modeled; an observation
/// without a reset is not a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ObservedWindow {
    pub reported_remaining: u64,
    pub admitted_since: u64,
    pub observed_at: Instant,
    pub reset_at: Instant,
    pub source: WindowSource,
}

impl ObservedWindow {
    /// Predicted requests left before the provider would refuse.
    pub fn remaining(&self) -> u64 {
        self.reported_remaining.saturating_sub(self.admitted_since)
    }

    fn spent(&self, now: Instant) -> bool {
        now < self.reset_at && self.remaining() == 0
    }
}

/// One upstream route's observed window (provider, credential, static
/// headers, base URL, upstream model), shared by the bindings on that route.
/// It is kept apart from [`DeploymentLimits`] because the two are keyed
/// differently: limits are shared across header-only variants of a route,
/// while a header such as `OpenAI-Organization` can select another budget.
/// The same identity also carries a deployment-scoped quota park, so every
/// configured alias of one supply unit stops sending together.
/// Lock order is the supply-unit park, then the slot, then the limits'
/// admission lock, then windows.
#[derive(Clone, Default)]
pub(super) struct ObservedSlot {
    window: Arc<Mutex<Option<ObservedWindow>>>,
    deployment_quota_until: Arc<Mutex<Option<Instant>>>,
}

impl ObservedSlot {
    fn lock(&self) -> MutexGuard<'_, Option<ObservedWindow>> {
        self.window.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn deployment_quota_lock(&self) -> MutexGuard<'_, Option<Instant>> {
        self.deployment_quota_until
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// Parks every binding that resolves to this exact upstream supply unit
    /// after one of them reports deployment-scoped quota exhaustion.
    pub fn park_deployment_quota(&self, until: Instant) {
        let mut parked = self.deployment_quota_lock();
        if (*parked).is_none_or(|current| current < until) {
            *parked = Some(until);
        }
    }

    /// When the supply unit's deployment quota returns, if it is parked now.
    pub fn deployment_quota_until(&self, now: Instant) -> Option<Instant> {
        (*self.deployment_quota_lock()).filter(|until| *until > now)
    }

    /// A reported request budget with a reset becomes the window admissions
    /// draw down, so the leg is skipped before a 429. The reset is capped at
    /// `max`, the quota cap.
    pub fn observe(&self, observed: LimitObservation, max: Duration) {
        if let (Some(remaining), Some(reset)) =
            (observed.remaining_requests, observed.reset_requests)
        {
            let reset_at = Instant::now() + reset.min(max);
            self.record(u64::from(remaining), reset_at, WindowSource::ResponseHeader);
        }
    }

    /// The newest report replaces the local estimate: the provider's count
    /// already includes every request it has seen, so stacking local
    /// charges on top would double-count.
    pub fn record(&self, reported_remaining: u64, reset_at: Instant, source: WindowSource) {
        *self.lock() = Some(ObservedWindow {
            reported_remaining,
            admitted_since: 0,
            observed_at: Instant::now(),
            reset_at,
            source,
        });
    }

    /// The live window, if the provider reported one that has not reset.
    pub fn window(&self, now: Instant) -> Option<ObservedWindow> {
        (*self.lock()).filter(|window| now < window.reset_at)
    }

    /// When the budget returns, if it is spent at `now`.
    pub fn spent_until(&self, now: Instant) -> Option<Instant> {
        self.window(now)
            .filter(|window| window.spent(now))
            .map(|window| window.reset_at)
    }

    /// Runs `admit` only while the unit is not parked and the budget has
    /// room, and charges one upstream send when it succeeds; the park and the
    /// slot stay locked across admission, so a concurrent quota answer cannot
    /// slip a duplicate route past the check and the route cannot overspend
    /// the budget.
    pub fn admit<T>(
        &self,
        admit: impl FnOnce() -> Result<T, AdmissionDenial>,
    ) -> Result<T, AdmissionDenial> {
        let now = Instant::now();
        let parked = self.deployment_quota_lock();
        if (*parked).is_some_and(|until| until > now) {
            return Err(AdmissionDenial::Cooldown);
        }
        let mut slot = self.lock();
        let live = slot.as_mut().filter(|window| now < window.reset_at);
        if live.as_ref().is_some_and(|window| window.spent(now)) {
            return Err(AdmissionDenial::ObservedQuota);
        }
        let admitted = admit()?;
        if let Some(window) = live {
            window.admitted_since = window.admitted_since.saturating_add(1);
        }
        drop(slot);
        drop(parked);
        Ok(admitted)
    }
}

/// One scoped shared-credit pool. The input is operator-supplied trusted
/// synthetic state, not a provider ledger inference: any missing budget,
/// reset, or freshness boundary fails closed, and crossing either clock
/// boundary makes the input stale instead of rolling into an invented window.
/// The mutex is held across admission and reservation, so concurrent sends on
/// different deployments cannot double-spend the same upper bound.
pub(super) struct CreditLedger {
    pool: CreditPool,
    reserved_micros: Mutex<u64>,
}

impl CreditLedger {
    pub fn new(pool: CreditPool) -> Self {
        Self {
            pool,
            reserved_micros: Mutex::new(0),
        }
    }

    /// The trusted input this ledger was built from. Two ledgers share a
    /// reservation history only when this matches.
    pub fn pool(&self) -> &CreditPool {
        &self.pool
    }

    /// When the pool's remaining budget can next admit a reservation, from
    /// the input alone: at `reset_at`, or never when the input carries no
    /// reset. A spent pool has no earlier honest instant.
    pub fn retry_at(&self) -> Option<SystemTime> {
        self.pool.reset_at
    }

    /// Why a reservation of one request would be refused right now, from the
    /// same input `admit` applies. Read-only: it reserves nothing, so the
    /// availability probe can apply the credit gate without spending credit.
    pub fn denial(&self) -> Option<AdmissionDenial> {
        let reserved = self
            .reserved_micros
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        Self::denial_with(&reserved, &self.pool, SystemTime::now())
    }

    fn denial_with(reserved: &u64, pool: &CreditPool, now: SystemTime) -> Option<AdmissionDenial> {
        let (Some(budget), Some(reset_at), Some(valid_until)) =
            (pool.budget_micros, pool.reset_at, pool.valid_until)
        else {
            return Some(AdmissionDenial::CreditMissing);
        };
        if now >= reset_at || now >= valid_until {
            return Some(AdmissionDenial::CreditStale);
        }
        if pool.reserve_micros_per_request > budget.saturating_sub(*reserved) {
            return Some(AdmissionDenial::CreditExhausted);
        }
        None
    }

    pub fn admit<T>(
        &self,
        admit: impl FnOnce() -> Result<T, AdmissionDenial>,
    ) -> Result<T, AdmissionDenial> {
        let mut reserved = self
            .reserved_micros
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(denial) = Self::denial_with(&reserved, &self.pool, SystemTime::now()) {
            return Err(denial);
        }
        let reserve = self.pool.reserve_micros_per_request;
        let admitted = admit()?;
        *reserved = reserved.saturating_add(reserve);
        Ok(admitted)
    }
}

/// An estimated cooldown belongs only to the refusing leg. The ordinary
/// credential cooldown still applies to peers, but does not escalate there.
#[derive(Default)]
pub(super) struct Resetless402(Mutex<Resetless402State>);

#[derive(Default)]
struct Resetless402State {
    generation: u64,
    strikes: u32,
    until: Option<Instant>,
    probing: bool,
}

impl Resetless402State {
    fn denial(&self, now: Instant) -> Option<AdmissionDenial> {
        self.until.filter(|&until| until > now).map(|_| {
            if self.strikes >= RESETLESS_402_PARK_AFTER {
                AdmissionDenial::Quota402Parked
            } else {
                AdmissionDenial::Cooldown
            }
        })
    }
}

impl Resetless402 {
    fn lock(&self) -> MutexGuard<'_, Resetless402State> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn refused(&self, generation: u64, default: Duration, max: Duration) {
        let mut state = self.lock();
        let now = Instant::now();
        // A response from before the last refusal cannot act as its probe,
        // even if the cooldown has since elapsed.
        if generation != state.generation {
            return;
        }
        state.generation += 1;
        state.strikes = (state.strikes + 1).min(RESETLESS_402_PARK_AFTER);
        let wait = if state.strikes == RESETLESS_402_PARK_AFTER {
            RESETLESS_402_PARK_FOR
        } else {
            default.saturating_mul(1 << (state.strikes - 1)).min(max)
        };
        state.until = Some(now + wait);
    }

    pub fn reset(&self, generation: u64) {
        let mut state = self.lock();
        if generation == state.generation {
            state.strikes = 0;
            state.until = None;
        }
    }

    pub fn denial(&self, now: Instant) -> Option<AdmissionDenial> {
        self.lock().denial(now)
    }

    pub fn cooldown_until(&self, now: Instant) -> Option<Instant> {
        self.lock().until.filter(|&until| until > now)
    }

    pub fn available_at(&self, now: Instant) -> Instant {
        let state = self.lock();
        let ready = state.until.unwrap_or(now).max(now);
        if state.strikes != 0 && state.probing {
            ready.max(now + CONCURRENCY_RETRY)
        } else {
            ready
        }
    }

    pub fn admit(
        self: &Arc<Self>,
        admit: impl FnOnce() -> Result<Permit, AdmissionDenial>,
    ) -> Result<Permit, AdmissionDenial> {
        let (generation, probe) = {
            let mut state = self.lock();
            if let Some(denial) = state.denial(Instant::now()) {
                return Err(denial);
            }
            let probe = if state.strikes == 0 {
                None
            } else if state.probing {
                return Err(AdmissionDenial::Probe);
            } else {
                state.probing = true;
                Some(Quota402Probe(self.clone()))
            };
            (state.generation, probe)
        };
        let mut permit = admit()?;
        permit.4 = Some((generation, probe));
        Ok(permit)
    }
}

struct Quota402Probe(Arc<Resetless402>);

impl Drop for Quota402Probe {
    fn drop(&mut self) {
        self.0.lock().probing = false;
    }
}

pub(super) struct DeploymentLimits {
    /// The route's own state: the deployment cooldown (5xx, connection
    /// failure), strikes, probing and the in-flight count. Every leg of
    /// one route shares it, whatever account each leg authenticates as,
    /// because the upstream cools, trips and limits the route, not the
    /// key. The account's facts — the quota cooldown and whether the
    /// provider provisions the key — and the windows below are this
    /// leg's own.
    route: Arc<RouteState>,
    /// The quota cooldown (402, quota): the account's, so it never cools
    /// another key's leg on the same route. An offset from the route's
    /// baseline.
    credential_cooldown_until_ns: AtomicU64,
    /// The provider does not provision this key at all: the leg stays
    /// parked until a config reload replaces this `DeploymentLimits`.
    not_provisioned: AtomicBool,
    concurrent: Option<u32>,
    /// Account-wide concurrency shared with every leg on an owned
    /// subscription's credential.
    gate: Option<Arc<Gate>>,
    windows: Box<[Arc<Window>]>,
    /// How many leading entries of `windows` are this leg's own: built from
    /// its `quota`, before any credential, family or subscription window
    /// another leg draws on too. A rebuild may carry those; a borrowed one
    /// belongs to a scope several legs share.
    local: usize,
}

struct RouteState {
    baseline: Instant,
    deployment_cooldown_until_ns: AtomicU64,
    /// Serializes admission with cooldown registration and protects the strike count.
    admission: Mutex<u32>,
    inflight: AtomicU32,
    strike_expires_ns: AtomicU64,
    /// While strikes are fresh, one request at a time probes the deployment.
    probe: AtomicBool,
}

impl RouteState {
    fn new() -> Self {
        Self {
            baseline: Instant::now(),
            deployment_cooldown_until_ns: AtomicU64::new(0),
            admission: Mutex::new(0),
            inflight: AtomicU32::new(0),
            strike_expires_ns: AtomicU64::new(0),
            probe: AtomicBool::new(false),
        }
    }
}

impl DeploymentLimits {
    /// Forgets every cooldown, for tests that start a step from an idle
    /// route and an untripped account.
    #[cfg(test)]
    pub(crate) fn clear_cooldowns(&self) {
        self.route
            .deployment_cooldown_until_ns
            .store(0, Ordering::Relaxed);
        self.credential_cooldown_until_ns
            .store(0, Ordering::Relaxed);
    }

    /// The windows this limit set spends, for tests that compare which
    /// legs draw on one window and which on another.
    #[cfg(test)]
    pub(crate) fn window_ptrs(&self) -> Vec<&Arc<Window>> {
        self.windows.iter().collect()
    }

    pub fn inflight(&self) -> Option<u32> {
        self.concurrent
            .map(|_| self.route.inflight.load(Ordering::Relaxed))
    }

    /// Read-only view of every window bound to this deployment: route-local,
    /// credential-wide and named `shared_quota` windows alike. Shared windows
    /// appear on each deployment that draws on them, which is their real scope.
    pub fn window_snapshots(&self, now: Instant) -> Vec<WindowSnapshot> {
        self.windows
            .iter()
            .map(|window| window.snapshot(now))
            .collect()
    }

    /// Headroom left under the request-per-minute and concurrency limits.
    pub fn remaining(&self, now: Instant) -> crate::request_log::QuotaRemaining {
        // Shared (credential) windows bound admission too: report the
        // tightest RPM window, not just the deployment's own.
        let rpm = self
            .windows
            .iter()
            .filter(|window| window.span == MINUTE && matches!(window.unit, Unit::Requests))
            .map(|window| window.max.saturating_sub(window.lock(now).total()))
            .min();
        let local = self
            .concurrent
            .map(|max| max.saturating_sub(self.route.inflight.load(Ordering::Relaxed)));
        let account = self.gate.as_ref().map(|gate| gate.remaining());
        let concurrent = match (local, account) {
            (Some(local), Some(account)) => Some(local.min(account)),
            (local, account) => local.or(account),
        };
        crate::request_log::QuotaRemaining { rpm, concurrent }
    }

    #[cfg(test)]
    pub fn new(spec: QuotaSpec) -> Self {
        Self::with_gate(spec, &[], None)
    }

    /// A leg's limits with its own windows built as `Window::for_leg` does
    /// for a free or a billed leg.
    #[cfg(test)]
    pub fn for_leg(spec: QuotaSpec, free: bool) -> Self {
        let windows = Window::for_leg(spec.clone(), free);
        let local = windows.len();
        Self::with_windows(windows.into(), local, spec.concurrent)
    }

    fn with_windows(windows: Box<[Arc<Window>]>, local: usize, concurrent: Option<u32>) -> Self {
        Self::with_route_state(
            Arc::new(RouteState::new()),
            windows,
            local,
            concurrent,
            None,
        )
    }

    fn with_route_state(
        route: Arc<RouteState>,
        windows: Box<[Arc<Window>]>,
        local: usize,
        concurrent: Option<u32>,
        gate: Option<Arc<Gate>>,
    ) -> Self {
        Self {
            route,
            credential_cooldown_until_ns: AtomicU64::new(0),
            not_provisioned: AtomicBool::new(false),
            concurrent,
            gate,
            windows,
            local,
        }
    }

    /// A limit set over windows the caller already built and scoped, such as
    /// a route's own windows followed by the credential, family and guard
    /// windows. `local` counts the leading entries built from the leg's
    /// own quota; only those may carry across a rebuild.
    pub(crate) fn with_scoped_windows(
        windows: Vec<Arc<Window>>,
        local: usize,
        concurrent: Option<u32>,
        gate: Option<Arc<Gate>>,
    ) -> Self {
        Self::with_windows(windows.into(), local, concurrent).gate(gate)
    }

    /// The windows and the concurrency cap of this limit set on the route
    /// state of another: a sibling leg of the same route that spends as
    /// another account keeps the route's cooldowns, strikes and in-flight
    /// count and gets its own windows.
    pub(super) fn on_route_of(
        &self,
        windows: Vec<Arc<Window>>,
        local: usize,
        concurrent: Option<u32>,
    ) -> Self {
        Self::with_route_state(
            Arc::clone(&self.route),
            windows.into(),
            local,
            concurrent,
            self.gate.clone(),
        )
    }

    /// Carries the fixed-window usage of the limit set this one replaces. Each
    /// window is identified by its shape — unit, span, anchor, ceiling and
    /// park level — not by the position it holds: an unchanged window keeps
    /// what it spent, while a changed cap or anchor, and a boundary the clock
    /// has crossed, start a fresh window. Only the windows built from this
    /// leg's own quota carry; a borrowed window is one scope for several legs.
    pub(super) fn adopt_fixed_usage(&self, previous: &DeploymentLimits, now: Instant) {
        // The windows are built in one fixed order from the quota spec: the
        // sliding ones, then the fixed ones. A minute cap added or dropped
        // therefore moves the fixed daily window along that order while the
        // provider still counts the same day, so each window is paired with
        // the previous window of its own bucket — same kind, unit, span and
        // anchor — never with the window that holds its old position, which
        // would compare a sliding window with a fixed one and refill a spent
        // daily allowance.
        let own = self.local.min(self.windows.len());
        let previously = previous.local.min(previous.windows.len());
        // Each previous window feeds at most one new window: pairing without
        // that bookkeeping would let a second window of one bucket draw the
        // same spend again and count one day's usage twice.
        let mut paired = vec![false; previously];
        for window in &self.windows[..own] {
            let found = (0..previously).find(|&index| {
                !paired[index] && window.same_fixed_bucket(&previous.windows[index])
            });
            if let Some(index) = found {
                paired[index] = true;
                window.adopt_fixed_usage(&previous.windows[index], now);
            }
        }
    }

    /// The limit set a sibling leg of this route shares outright: the same
    /// account, so the same windows and the same route state.
    #[cfg(test)]
    pub(crate) fn shares_route_with(&self, other: &DeploymentLimits) -> bool {
        Arc::ptr_eq(&self.route, &other.route)
    }

    #[cfg(test)]
    pub fn with_shared(spec: QuotaSpec, shared: &[Arc<Window>]) -> Self {
        Self::with_gate(spec, shared, None)
    }

    /// `shared` windows, such as a credential's quota, also bound this
    /// deployment; an owned subscription's `gate` caps its account-wide
    /// concurrency. The executor hands its pre-built windows to
    /// `with_scoped_windows` instead, so this constructor is for tests.
    #[cfg(test)]
    pub fn with_gate(spec: QuotaSpec, shared: &[Arc<Window>], gate: Option<Arc<Gate>>) -> Self {
        let concurrent = spec.concurrent;
        let own = Window::for_quota(spec);
        let local = own.len();
        let windows: Box<[_]> = own.into_iter().chain(shared.iter().cloned()).collect();
        Self::with_windows(windows, local, concurrent).gate(gate)
    }

    fn gate(mut self, gate: Option<Arc<Gate>>) -> Self {
        self.gate = gate;
        self
    }

    /// Cools down after a 429. Without a provider hint, each consecutive limit doubles the wait;
    /// a limit that lands while the deployment is already cooling does not count as another one.
    pub fn limited(&self, hint: Option<Duration>, default: Duration, max: Duration) -> Instant {
        self.cool_down_after_limit(hint, default, max, max, false, false)
    }

    /// Cools down after a transient 429 that belongs to the credential, as
    /// an owned subscription's does: every deployment on the credential
    /// parks for the same wait. The wait backs off like `limited` does; a
    /// transient limit is a fault of the route, not the account's state.
    /// A provider's `Retry-After` is its own statement about the credential
    /// and is honored up to `quota_max` rather than the estimate cap `max`.
    pub fn limited_credential(
        &self,
        hint: Option<Duration>,
        default: Duration,
        max: Duration,
        quota_max: Duration,
    ) -> Instant {
        self.cool_down_after_limit(hint, default, max, quota_max, true, false)
    }

    /// Cools down after a credential-quota exhaustion. An explicit reset is
    /// authoritative — it is honored up to `quota_max` rather than the
    /// estimate cap `max` — and the cooldown is marked credential-scope
    /// either way since quotas belong to the key, not the model.
    pub fn quota_limited(
        &self,
        hint: Option<Duration>,
        default: Duration,
        max: Duration,
        quota_max: Duration,
    ) -> Instant {
        self.cool_down_after_limit(hint, default, max, quota_max, true, true)
    }

    /// Cools down after a quota refusal that belongs only to this deployment.
    /// It uses the same authoritative-reset policy as credential quota, but the
    /// cooldown scope remains deployment-local.
    ///
    /// Returns the route-local cooldown (which keeps the existing maximum,
    /// like every other limit) and the deadline this refusal alone
    /// establishes. A supply-unit park must use the second: a longer cooldown
    /// borrowed from another static-header variant on the route would
    /// otherwise extend every alias of the refusing unit.
    pub fn deployment_quota_limited(
        &self,
        hint: Option<Duration>,
        default: Duration,
        max: Duration,
        quota_max: Duration,
    ) -> (Instant, Instant) {
        self.cool_down_after_limit_split(hint, default, max, quota_max, false, false)
    }

    fn cool_down_after_limit(
        &self,
        hint: Option<Duration>,
        default: Duration,
        max: Duration,
        hint_max: Duration,
        credential: bool,
        quota: bool,
    ) -> Instant {
        self.cool_down_after_limit_split(hint, default, max, hint_max, credential, quota)
            .0
    }

    fn cool_down_after_limit_split(
        &self,
        hint: Option<Duration>,
        default: Duration,
        max: Duration,
        hint_max: Duration,
        credential: bool,
        quota: bool,
    ) -> (Instant, Instant) {
        let mut strikes = self
            .route
            .admission
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        // A quota refusal is the account's state, not a transient fault of
        // the route: it parks that account and leaves the route's strike
        // count to the transient faults, so a sibling account on the same
        // route does not start its own backoff one strike higher. A
        // credential-scope transient limit (an owned subscription's 429)
        // is still a transient fault and still counts.
        if !quota {
            if !self.strikes_fresh(now) {
                *strikes = 1;
            } else if self.cooldown_until(now).is_none() {
                *strikes = strikes.saturating_add(1);
            }
        }
        let strikes = if quota { 1 } else { *strikes };
        let wait = match hint {
            Some(reset) => reset.min(hint_max),
            None => default
                .saturating_mul(1u32.checked_shl(strikes - 1).unwrap_or(u32::MAX))
                .min(max),
        };
        let deadline = now + wait;
        let until = self.register_cooldown(deadline, credential);
        if !quota {
            let reset = self.cooldown_until(now).unwrap_or(now);
            self.route
                .strike_expires_ns
                .store(self.offset_ns(reset + max), Ordering::Relaxed);
        }
        (until, deadline)
    }

    fn strikes_fresh(&self, now: Instant) -> bool {
        self.route.strike_expires_ns.load(Ordering::Relaxed) > self.offset_ns(now)
    }

    /// Skips the deployment until reset when the provider reports no requests or tokens left.
    /// The reset is authoritative: `max` should be the quota cap, not the backoff cap.
    pub fn observe(&self, observed: LimitObservation, max: Duration) {
        for (remaining, reset) in [
            (observed.remaining_requests, observed.reset_requests),
            (observed.remaining_tokens, observed.reset_tokens),
        ] {
            if let (Some(0), Some(reset)) = (remaining, reset) {
                self.cool_down(reset.min(max));
            }
        }
    }

    pub fn succeeded(&self) {
        if self.route.strike_expires_ns.load(Ordering::Relaxed) != 0 {
            let _admission = self
                .route
                .admission
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            self.route.strike_expires_ns.store(0, Ordering::Relaxed);
        }
    }

    pub fn cooldown_until(&self, now: Instant) -> Option<Instant> {
        self.scoped_cooldown_until(&self.route.deployment_cooldown_until_ns, now)
            .max(self.scoped_cooldown_until(&self.credential_cooldown_until_ns, now))
    }

    fn scoped_cooldown_until(&self, counter: &AtomicU64, now: Instant) -> Option<Instant> {
        let reset = self.route.baseline + Duration::from_nanos(counter.load(Ordering::Relaxed));
        (reset > now).then_some(reset)
    }

    pub fn quota_cooldown_until(&self, now: Instant) -> Option<Instant> {
        self.scoped_cooldown_until(&self.credential_cooldown_until_ns, now)
    }

    pub fn cool_down(&self, wait: Duration) -> Instant {
        self.cool_down_with_scope(wait, false)
    }

    /// Cools down every deployment that shares the credential's quota.
    pub fn cool_down_credential(&self, wait: Duration) -> Instant {
        self.cool_down_with_scope(wait, true)
    }

    fn cool_down_with_scope(&self, wait: Duration, credential: bool) -> Instant {
        let _admission = self
            .route
            .admission
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        self.register_cooldown(Instant::now() + wait, credential)
    }

    fn offset_ns(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.route.baseline)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    fn register_cooldown(&self, until: Instant, credential: bool) -> Instant {
        let offset_ns = self.offset_ns(until);
        let counter = if credential {
            &self.credential_cooldown_until_ns
        } else {
            &self.route.deployment_cooldown_until_ns
        };
        let previous = counter.fetch_max(offset_ns, Ordering::Relaxed);
        self.route.baseline + Duration::from_nanos(offset_ns.max(previous))
    }

    /// Whether the active cooldown includes a credential-shared quota reset
    /// (`"credential"`) or only this deployment's (`"deployment"`). When both
    /// windows overlap, credential scope is the operationally stronger signal
    /// until it expires; the remaining deployment window is reported afterward.
    pub fn cooldown_scope(&self, now: Instant) -> Option<&'static str> {
        if self.quota_cooldown_until(now).is_some() {
            return Some("credential");
        }
        self.scoped_cooldown_until(&self.route.deployment_cooldown_until_ns, now)
            .map(|_| "deployment")
    }

    pub fn mark_not_provisioned(&self) {
        self.not_provisioned.store(true, Ordering::Relaxed);
    }

    /// A not-provisioned deployment can never serve until a config reload.
    pub fn not_provisioned(&self) -> bool {
        self.not_provisioned.load(Ordering::Relaxed)
    }

    /// `free` is whether the binding this read is for is a free leg: its
    /// fixed token windows are ceilings, a billed leg's are soft.
    pub fn available_at(&self, now: Instant, tokens: u64, free: bool) -> Instant {
        let mut ready = self.cooldown_until(now).unwrap_or(now);
        for window in self.windows.iter() {
            let used = window.lock(now);
            let cost = window.unit.cost(tokens);
            // The same ceiling admission applies, so a parked window
            // reports its reset rather than an immediate retry.
            let ceiling = window.ceiling();
            if used.total() + cost > ceiling && window.refuses_on_empty(used.total(), free) {
                ready = ready.max(window.free_at(&used, ceiling.saturating_sub(cost), now));
            }
        }
        if self
            .concurrent
            .is_some_and(|max| self.route.inflight.load(Ordering::Relaxed) >= max)
            || self.gate.as_ref().is_some_and(|gate| gate.remaining() == 0)
            || (self.route.probe.load(Ordering::Relaxed) && self.strikes_fresh(now))
        {
            ready = ready.max(now + CONCURRENCY_RETRY);
        }
        ready
    }

    #[cfg(test)]
    pub fn admit(self: &Arc<Self>, tokens: u64) -> Option<Permit> {
        self.admit_with_reason(tokens, false).ok()
    }

    pub fn admit_with_reason(
        self: &Arc<Self>,
        tokens: u64,
        free: bool,
    ) -> Result<Permit, AdmissionDenial> {
        let _admission = self
            .route
            .admission
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        if self.cooldown_until(now).is_some() {
            return Err(AdmissionDenial::Cooldown);
        }
        let mut probe = Permit(None, None, None, None, None);
        if self.strikes_fresh(now) {
            if self
                .route
                .probe
                .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
            {
                return Err(AdmissionDenial::Probe);
            }
            probe.1 = Some(self.clone());
        }
        let mut permit = if let Some(max) = self.concurrent {
            let mut inflight = self.route.inflight.load(Ordering::Relaxed);
            loop {
                if inflight >= max {
                    return Err(AdmissionDenial::Concurrency);
                }
                match self.route.inflight.compare_exchange_weak(
                    inflight,
                    inflight + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => inflight = actual,
                }
            }
            Permit(Some(self.clone()), None, None, None, None)
        } else {
            Permit(None, None, None, None, None)
        };
        if let Some(gate) = &self.gate {
            if !gate.acquire() {
                return Err(AdmissionDenial::Concurrency);
            }
            permit.2 = Some(gate.clone());
        }
        let admitted_at = Instant::now();
        let charged_in = self.charge_windows(tokens, admitted_at, free)?;
        permit.1 = probe.1.take();
        permit.3 = Some((self.clone(), tokens, charged_in, admitted_at));
        Ok(permit)
    }

    pub fn admit_repair(&self, tokens: u64) -> bool {
        let _admission = self
            .route
            .admission
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        self.cooldown_until(now).is_none() && self.charge_windows(tokens, now, false).is_ok()
    }

    fn charge_windows(
        &self,
        tokens: u64,
        now: Instant,
        free: bool,
    ) -> Result<Vec<i64>, AdmissionDenial> {
        let mut windows: Vec<_> = self
            .windows
            .iter()
            .map(|window| (window, window.lock_for_admission(now)))
            .collect();
        for (window, used) in &windows {
            let cost = window.unit.cost(tokens);
            if used.total() + cost > window.ceiling() && window.refuses_on_empty(used.total(), free)
            {
                return Err(window.denial());
            }
        }
        let mut charged_in = Vec::with_capacity(windows.len());
        for (window, used) in &mut windows {
            let cost = window.unit.cost(tokens);
            if cost > 0 {
                used.charge(now, cost);
            }
            charged_in.push(used.index());
        }
        Ok(charged_in)
    }

    /// Replaces the admission estimate of a leg's token and spend windows
    /// with what the upstream reported. `estimated` is the token count the
    /// admission charged; its cost is withdrawn and the reported tokens or
    /// cents charged in their place, so the ledger holds what the request
    /// used rather than what it was expected to use. A report without the
    /// counters a window needs leaves the estimate in place.
    pub fn settle(
        &self,
        estimated_tokens: u64,
        charged_in: &[i64],
        admitted_at: Instant,
        usage: &TokenUsage,
    ) {
        let now = Instant::now();
        for (window, charged) in self.windows.iter().zip(charged_in) {
            let Some(actual) = window.unit.reported_cost(usage) else {
                continue;
            };
            let mut guard = window.lock(now);
            // A response that lands after the window reset belongs to the
            // window its admission was charged in: refunding a reset window
            // would erase another request's reservation.
            if !guard.belongs_to(*charged) {
                continue;
            }
            guard.settle_charge(admitted_at, window.unit.cost(estimated_tokens), actual, now);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Requests,
    Tokens,
    /// Spend at the leg's price. The ledger counts micro-cents (a
    /// millionth of a cent), so a request cheaper than a cent still draws
    /// its share of an allowance instead of rounding to nothing.
    UsdCents(PricePerMtok),
}

impl Unit {
    fn cost(self, tokens: u64) -> u64 {
        match self {
            Self::Requests => 1,
            Self::Tokens => tokens,
            // The admission estimate is input-heavy: the caller sizes
            // `tokens` as prompt plus the requested output, and both sides
            // of a request are charged one price here. `settle` replaces
            // the estimate with the reported split once known.
            Self::UsdCents(price) => {
                let micro = u128::from(tokens) * u128::from(price.input.max(price.output));
                u64::try_from(micro).unwrap_or(u64::MAX)
            }
        }
    }

    /// The cents a reported request costs: input and cache reads at the
    /// input price, output at the output price. `None` when the report
    /// lacks a counter the price needs.
    fn reported_cost(self, usage: &TokenUsage) -> Option<u64> {
        let price = match self {
            Self::UsdCents(price) => price,
            Self::Tokens => return Some(usage.input_tokens?.saturating_add(usage.output_tokens?)),
            Self::Requests => return None,
        };
        let input = usage.input_tokens?;
        let output = usage.output_tokens?;
        // Micro-cents: tokens times cents-per-million, unrounded.
        let micro = u128::from(input) * u128::from(price.input)
            + u128::from(output) * u128::from(price.output);
        Some(u64::try_from(micro).unwrap_or(u64::MAX))
    }
}

/// Cents to micro-cents: a spend window's `max` and `park_at` share the
/// ledger's unit.
const CENTS_TO_MICRO: u64 = 1_000_000;

/// Sliding or fixed-anchored window of admitted requests or estimated tokens.
pub(super) struct Window {
    max: u64,
    /// The level at which the window stops admitting: `max` scaled by the
    /// spec's `park_at_percent`, so a free allowance parks short of the
    /// cap that would start billing.
    park_at: u64,
    span: Duration,
    unit: Unit,
    /// Credential windows are hard ceilings: they reject a request whose cost
    /// exceeds the remaining budget even when nothing has been used yet.
    /// Deployment windows admit one oversized request to an idle deployment
    /// so an undersized quota cannot deadlock it.
    hard: bool,
    /// A fixed token window of a free leg: a ceiling like `hard` when read
    /// for a free binding, soft for a billed one. Set on the route's shared
    /// window so bindings on one route keep one counter while each keeps
    /// its own admission rule.
    free_token: bool,
    kind: WindowKind,
}

enum WindowKind {
    Sliding(Mutex<Usage>),
    /// A wall-clock-anchored fixed window: usage accumulates into the current
    /// window and resets wholesale at the boundary, so the budget — unlike a
    /// sliding window's — can be front-loaded right after a provider reset.
    Fixed {
        anchor: SystemTime,
        used: Mutex<FixedUsage>,
    },
}

#[derive(Default)]
struct Usage {
    entries: VecDeque<(Instant, u64)>,
    total: u64,
}

/// One quota window as the operator surface reports it: the configured
/// ceiling, what a window has spent, what is left, and when the oldest charge
/// leaves the sliding window.
#[derive(Serialize, Clone)]
pub(crate) struct WindowSnapshot {
    pub span_secs: u64,
    pub unit: &'static str,
    pub limit: u64,
    pub used: u64,
    pub remaining: u64,
    /// Milliseconds until the oldest charge expires; `None` when unused.
    pub reset_in_ms: Option<u64>,
}

struct FixedUsage {
    /// The window `total` belongs to, in spans since the anchor; when the
    /// clock crosses into another window the count resets wholesale.
    index: i64,
    total: u64,
    /// Monotonic/wall clock bases captured together at construction. The
    /// engine runs on tokio's monotonic clock — pausable in tests — while
    /// fixed windows align to wall-clock anchors; pairing the two clocks
    /// once keeps both frames consistent without re-reading a wall clock
    /// that could jump.
    mono_base: Instant,
    wall_base: SystemTime,
}

impl FixedUsage {
    fn new() -> Self {
        Self {
            index: i64::MIN,
            total: 0,
            mono_base: Instant::now(),
            wall_base: SystemTime::now(),
        }
    }

    fn wall_at(&self, mono: Instant) -> SystemTime {
        self.wall_base
            + mono
                .checked_duration_since(self.mono_base)
                .unwrap_or_default()
    }
}

/// Signed nanoseconds from `earlier` to `later`.
fn nanos_between(earlier: SystemTime, later: SystemTime) -> i128 {
    match later.duration_since(earlier) {
        Ok(d) => d.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    }
}

enum WindowGuard<'a> {
    Sliding(MutexGuard<'a, Usage>),
    Fixed(MutexGuard<'a, FixedUsage>),
}

impl WindowGuard<'_> {
    fn total(&self) -> u64 {
        match self {
            Self::Sliding(used) => used.total,
            Self::Fixed(used) => used.total,
        }
    }

    fn charge(&mut self, now: Instant, cost: u64) {
        match self {
            Self::Sliding(used) => {
                used.entries.push_back((now, cost));
                used.total += cost;
            }
            Self::Fixed(used) => used.total += cost,
        }
    }

    /// The fixed window this guard's usage belongs to; sliding windows
    /// have no index and always match.
    fn index(&self) -> i64 {
        match self {
            Self::Sliding(_) => i64::MIN,
            Self::Fixed(used) => used.index,
        }
    }

    /// Whether a charge placed at `charged` is still in this guard's window.
    fn belongs_to(&self, charged: i64) -> bool {
        match self {
            Self::Sliding(_) => true,
            Self::Fixed(_) => self.index() == charged,
        }
    }

    /// Takes the larger of what this window already spent and what its
    /// predecessor spent: a rebuild has charged nothing yet, and a second leg
    /// on one window must never erase the first carry.
    fn carry_total(&mut self, carried: u64) {
        if let Self::Fixed(used) = self {
            used.total = used.total.max(carried);
        }
    }

    /// Replaces one admission's estimate with its reported cost. A sliding
    /// charge is edited in place, so it keeps its admission time and never
    /// takes from a newer request; one that already aged out only adds what
    /// the estimate missed. Fixed windows carry a total, so they subtract.
    fn settle_charge(&mut self, admitted_at: Instant, estimate: u64, actual: u64, now: Instant) {
        match self {
            Self::Sliding(used) => {
                let own = used
                    .entries
                    .iter()
                    .rposition(|&(at, cost)| at == admitted_at && cost == estimate);
                match own {
                    Some(index) => {
                        used.entries[index].1 = actual;
                        used.total = used.total - estimate + actual;
                    }
                    None => {
                        let missed = actual.saturating_sub(estimate);
                        if missed > 0 {
                            used.entries.push_back((now, missed));
                            used.total += missed;
                        }
                    }
                }
            }
            Self::Fixed(used) => used.total = used.total.saturating_sub(estimate) + actual,
        }
    }
}

impl Window {
    /// A read-only snapshot of this window for the admin quota view.
    fn snapshot(&self, now: Instant) -> WindowSnapshot {
        let guard = self.lock(now);
        let used = guard.total();
        let reset = (used > 0).then(|| self.free_at(&guard, used, now));
        WindowSnapshot {
            span_secs: self.span.as_secs(),
            unit: match self.unit {
                Unit::Requests => "requests",
                Unit::Tokens => "tokens",
                Unit::UsdCents(_) => "usd_cents_micro",
            },
            limit: self.max,
            used,
            remaining: self.ceiling().saturating_sub(used),
            reset_in_ms: reset.map(|at| (at.duration_since(now).as_millis() as u64).max(1)),
        }
    }

    /// The level admission stops at: the park level while it is below the
    /// cap, so a parked allowance never creeps toward billing; the cap
    /// itself for a window without a park level.
    fn ceiling(&self) -> u64 {
        self.park_at.min(self.max)
    }

    /// Whether a request past the ceiling is refused on a window that has
    /// spent nothing. A soft window's empty-window exception is for a
    /// request larger than the whole allowance; a park level below the
    /// cap is an explicit reserve that the first request keeps too.
    /// `free` is whether the binding this read is for is a free leg.
    fn refuses_on_empty(&self, used: u64, free: bool) -> bool {
        self.hard || (self.free_token && free) || used > 0 || self.park_at < self.max
    }

    fn denial(&self) -> AdmissionDenial {
        match (&self.kind, self.unit, self.span) {
            (WindowKind::Sliding(_), Unit::Requests, MINUTE) => AdmissionDenial::RequestsPerMinute,
            (WindowKind::Sliding(_), Unit::Requests, HOUR) => AdmissionDenial::RequestsPerHour,
            (WindowKind::Sliding(_), Unit::Requests, DAY) => AdmissionDenial::RequestsPerDay,
            (WindowKind::Sliding(_), Unit::Tokens, MINUTE) => AdmissionDenial::TokensPerMinute,
            (WindowKind::Sliding(_), Unit::Tokens, DAY) => AdmissionDenial::TokensPerDay,
            (_, Unit::Requests, _) => AdmissionDenial::FixedRequests,
            (_, Unit::Tokens, _) | (_, Unit::UsdCents(_), _) => AdmissionDenial::FixedTokens,
        }
    }

    /// Deployment-level quota windows. A request larger than the limit is
    /// admitted on an empty window so an undersized quota cannot deadlock an
    /// idle deployment. Only the test constructors above build them; an
    /// executor builds a leg's windows with `for_leg`.
    #[cfg(test)]
    pub fn for_quota(spec: QuotaSpec) -> Vec<Arc<Self>> {
        Self::windows(spec, false)
    }

    /// Credential-level quota windows: a hard ceiling shared by every
    /// deployment on the credential. A request whose cost exceeds the
    /// remaining budget is rejected even on an empty window, so a configured
    /// daily ceiling (for example a provider's free allowance) cannot be
    /// passed.
    pub fn for_credential(spec: QuotaSpec) -> Vec<Arc<Self>> {
        Self::windows(spec, true)
    }

    /// A single leg's own windows. On a free leg the fixed token windows are
    /// ceilings: free supply is an allowance the provider cuts off, so a
    /// request that needs more than the whole allowance never reaches the
    /// upstream, even when the window is empty. A billed leg's token window
    /// stays soft, so an undersized cap cannot idle a paid leg.
    pub fn for_leg(spec: QuotaSpec, free: bool) -> Vec<Arc<Self>> {
        Self::windows_for_leg(spec, false, free)
    }

    /// An owned subscription's per-minute, per-hour and per-day request
    /// ceilings: hard, sliding, and shared by every leg on the account.
    pub fn for_subscription_guard(guard: &SubscriptionGuard) -> Vec<Arc<Self>> {
        [(guard.rpm, MINUTE), (guard.rph, HOUR), (guard.rpd, DAY)]
            .into_iter()
            .map(|(max, span)| {
                Arc::new(Self {
                    max: u64::from(max),
                    span,
                    unit: Unit::Requests,
                    hard: true,
                    free_token: false,
                    park_at: u64::from(max),
                    kind: WindowKind::Sliding(Mutex::default()),
                })
            })
            .collect()
    }

    fn windows(spec: QuotaSpec, hard: bool) -> Vec<Arc<Self>> {
        Self::windows_for_leg(spec, hard, false)
    }

    /// `free_token_ceiling` makes a fixed TOKEN window hard: a free leg's
    /// token allowance is a cutoff the provider enforces, so a request larger
    /// than the whole allowance is refused on an empty window as well.
    fn windows_for_leg(spec: QuotaSpec, hard: bool, free_token_ceiling: bool) -> Vec<Arc<Self>> {
        // One park rule for every reader of the percentage, so a window of
        // one cent at 90 percent parks at one cent here too.
        let park_at = |max: u32| spec.park_at(max);
        let sliding = [
            (spec.rpm, MINUTE, Unit::Requests),
            (spec.rpd, DAY, Unit::Requests),
            (spec.tpm, MINUTE, Unit::Tokens),
            (spec.tpd, DAY, Unit::Tokens),
        ]
        .into_iter()
        .filter_map(|(max, span, unit)| {
            max.map(|max| {
                // A rate limit is not an allowance: the park percentage
                // scales fixed allowances only, so a small percentage
                // cannot close a sliding window that still has room.
                Arc::new(Self {
                    max: u64::from(max),
                    park_at: u64::from(max),
                    span,
                    unit,
                    hard,
                    free_token: false,
                    kind: WindowKind::Sliding(Mutex::default()),
                })
            })
        });
        let fixed = spec.fixed.iter().map(|window| {
            let unit = match window.unit {
                FixedUnit::Requests => Unit::Requests,
                FixedUnit::Tokens => Unit::Tokens,
                // A usd_cents window without a price is refused by the
                // config loader; meter nothing rather than undercount.
                FixedUnit::UsdCents => Unit::UsdCents(window.price.unwrap_or(PricePerMtok {
                    input: 0,
                    output: 0,
                })),
            };
            // Spend is a ceiling wherever it is configured: on the
            // credential or on a single leg, a request that costs more
            // than the whole allowance is never admitted, not even to an
            // idle leg.
            let hard = hard || matches!(unit, Unit::UsdCents(_));
            // Spend windows are configured in cents and metered in
            // micro-cents.
            let scale = if matches!(unit, Unit::UsdCents(_)) {
                CENTS_TO_MICRO
            } else {
                1
            };
            Arc::new(Self {
                max: u64::from(window.max) * scale,
                park_at: park_at(window.max) * scale,
                span: Duration::from_secs(u64::from(window.span_secs)),
                unit,
                hard,
                free_token: free_token_ceiling && matches!(window.unit, FixedUnit::Tokens),
                kind: WindowKind::Fixed {
                    anchor: window.anchor,
                    used: Mutex::new(FixedUsage::new()),
                },
            })
        });
        sliding.chain(fixed).collect()
    }

    /// The fixed window index covering `wall`: spans since the anchor,
    /// floored so times before the anchor count negative windows.
    fn fixed_index(anchor: SystemTime, span: Duration, wall: SystemTime) -> i64 {
        let span_nanos = i128::try_from(span.as_nanos()).unwrap_or(i128::MAX);
        let offset = nanos_between(anchor, wall);
        i64::try_from(offset.div_euclid(span_nanos)).unwrap_or(if offset < 0 {
            i64::MIN
        } else {
            i64::MAX
        })
    }

    /// Read-path lock. Availability and remaining-budget queries are evaluated
    /// at the caller's scan instant; fixed-window indices still only move
    /// forward so a stale scan cannot erase current-window charges.
    fn lock(&self, now: Instant) -> WindowGuard<'_> {
        self.lock_with_clock_source(now, false)
    }

    /// Admission-path lock. A caller can capture `now` before a reset boundary
    /// but reach the mutex only inside the next window, so fixed-window
    /// placement is decided after acquisition. Late admissions then charge the
    /// window current at acquisition instead of rolling state backward.
    fn lock_for_admission(&self, now: Instant) -> WindowGuard<'_> {
        self.lock_with_clock_source(now, true)
    }

    fn lock_with_clock_source(&self, now: Instant, admission: bool) -> WindowGuard<'_> {
        match &self.kind {
            WindowKind::Sliding(mutex) => {
                let mut used = mutex.lock().unwrap_or_else(|err| err.into_inner());
                while let Some(&(at, cost)) = used.entries.front() {
                    if now.duration_since(at) < self.span {
                        break;
                    }
                    used.entries.pop_front();
                    used.total -= cost;
                }
                WindowGuard::Sliding(used)
            }
            WindowKind::Fixed { anchor, used } => {
                let mut used = used.lock().unwrap_or_else(|err| err.into_inner());
                let placement = if admission { Instant::now() } else { now };
                let index = Self::fixed_index(*anchor, self.span, used.wall_at(placement));
                if index > used.index {
                    used.index = index;
                    used.total = 0;
                }
                WindowGuard::Fixed(used)
            }
        }
    }

    /// Whether this window and `other` count one anchored bucket: both are
    /// fixed windows over the same unit, at the same span and phase. Two
    /// windows of one bucket can still state different ceilings or park
    /// levels, so the bucket only says which counter a window replaced; the
    /// shape decides whether the spend may carry.
    fn same_fixed_bucket(&self, other: &Self) -> bool {
        let (
            WindowKind::Fixed { anchor, .. },
            WindowKind::Fixed {
                anchor: other_anchor,
                ..
            },
        ) = (&self.kind, &other.kind)
        else {
            return false;
        };
        self.unit == other.unit && self.span == other.span && *anchor == *other_anchor
    }

    /// Whether this window and `other` describe one and the same counter:
    /// the same unit, span, anchor, ceiling and admission rule. A cap or a
    /// phase that changed is a different window, and its old spend says
    /// nothing about the new allowance.
    fn same_fixed_shape(&self, other: &Self) -> bool {
        self.max == other.max
            && self.park_at == other.park_at
            && self.span == other.span
            && self.unit == other.unit
            && self.hard == other.hard
            && self.free_token == other.free_token
    }

    /// Carries the spent total of the fixed window this one replaces. Only an
    /// unchanged window in the same span index carries: a crossed boundary, a
    /// changed cap or anchor, and a sliding window all start fresh.
    fn adopt_fixed_usage(&self, previous: &Self, now: Instant) {
        if std::ptr::eq(self, previous) || !self.same_fixed_shape(previous) {
            return;
        }
        let (
            WindowKind::Fixed { anchor, .. },
            WindowKind::Fixed {
                anchor: previous_anchor,
                ..
            },
        ) = (&self.kind, &previous.kind)
        else {
            return;
        };
        if *anchor != *previous_anchor {
            return;
        }
        // Read the previous window first: its own clock pair places `now` in
        // its span, and a crossed boundary there is a different window.
        let previous_guard = previous.lock(now);
        let mut guard = self.lock(now);
        if previous_guard.index() != guard.index() {
            return;
        }
        guard.carry_total(previous_guard.total());
    }

    /// When enough usage expires for the window to admit `target` more units.
    /// Sliding windows use `target` to find the earliest entry expiry that
    /// frees enough room. Fixed windows intentionally ignore it: their budget
    /// has no partial refresh, so the first time any more units can be admitted
    /// is the next anchored boundary, when the whole allowance returns.
    fn free_at(&self, guard: &WindowGuard<'_>, target: u64, now: Instant) -> Instant {
        match (&self.kind, guard) {
            (WindowKind::Sliding(_), WindowGuard::Sliding(used)) => {
                let mut total = used.total;
                for &(at, cost) in &used.entries {
                    total -= cost;
                    if total <= target {
                        return at + self.span;
                    }
                }
                // No entries to wait on: reached only when the request can never
                // fit the window (cost > max on a hard window), so the reset is a
                // full span out rather than "now".
                used.entries
                    .back()
                    .map_or_else(|| now + self.span, |&(at, _)| at + self.span)
            }
            (WindowKind::Fixed { anchor, .. }, WindowGuard::Fixed(used)) => {
                let span_nanos = i128::try_from(self.span.as_nanos()).unwrap_or(i128::MAX);
                let wall_now = used.wall_at(now);
                let elapsed = nanos_between(*anchor, wall_now);
                let next_boundary = (i128::from(used.index) + 1) * span_nanos;
                let wait = u64::try_from((next_boundary - elapsed).max(0)).unwrap_or(u64::MAX);
                now + Duration::from_nanos(wait)
            }
            _ => unreachable!("guard and window kinds match by construction"),
        }
    }
}

/// Settles one admission's spend estimate against the usage the upstream
/// reported, once that usage is known.
pub(crate) type SettleHook = Box<dyn FnOnce(&TokenUsage) + Send>;

pub(super) struct Permit(
    Option<Arc<DeploymentLimits>>,
    Option<Arc<DeploymentLimits>>,
    Option<Arc<Gate>>,
    /// The limits charged at admission, the token count they were charged
    /// for, and the fixed window each charge landed in, so a response's
    /// reported usage settles the estimate in the right window.
    Option<(Arc<DeploymentLimits>, u64, Vec<i64>, Instant)>,
    Option<(u64, Option<Quota402Probe>)>,
);

impl Permit {
    pub fn resetless_402_generation(&self) -> Option<u64> {
        self.4.as_ref().map(|(generation, _)| *generation)
    }

    /// A `Send` closure that settles this admission against a reported
    /// usage, for a response whose usage arrives later (a stream).
    pub fn settle_hook(&self) -> Option<SettleHook> {
        self.3
            .clone()
            .map(|(limits, tokens, charged_in, admitted_at)| {
                Box::new(move |usage: &TokenUsage| {
                    limits.settle(tokens, &charged_in, admitted_at, usage)
                }) as SettleHook
            })
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(limits) = &self.0 {
            limits.route.inflight.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(limits) = &self.1 {
            limits.route.probe.store(false, Ordering::Relaxed);
        }
        if let Some(gate) = &self.2 {
            gate.inflight.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// In-flight cap shared by every deployment on one owned subscription.
pub(super) struct Gate {
    max: u32,
    inflight: AtomicU32,
}

impl Gate {
    pub fn new(max: u32) -> Self {
        Self {
            max,
            inflight: AtomicU32::new(0),
        }
    }

    pub fn max(&self) -> u32 {
        self.max
    }

    fn remaining(&self) -> u32 {
        self.max
            .saturating_sub(self.inflight.load(Ordering::Relaxed))
    }

    fn acquire(&self) -> bool {
        let mut inflight = self.inflight.load(Ordering::Relaxed);
        loop {
            if inflight >= self.max {
                return false;
            }
            match self.inflight.compare_exchange_weak(
                inflight,
                inflight + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => inflight = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn resetless_402_from_an_old_admission_does_not_consume_the_next_probe() {
        let quota = Arc::new(Resetless402::default());
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let admit = || quota.admit(|| limits.admit_with_reason(0, true)).unwrap();
        let first = admit();
        let old = admit();
        quota.refused(first.resetless_402_generation().unwrap(), MINUTE, HOUR);
        tokio::time::advance(MINUTE).await;
        quota.refused(old.resetless_402_generation().unwrap(), MINUTE, HOUR);
        assert_eq!(quota.denial(Instant::now()), None);
        let probe = admit();
        quota.refused(probe.resetless_402_generation().unwrap(), MINUTE, HOUR);
        assert_eq!(
            quota.cooldown_until(Instant::now()),
            Some(Instant::now() + 2 * MINUTE)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn provider_retry_and_proactive_reset_respect_the_cooldown_cap() {
        let cap = Duration::from_secs(5);
        let hint = Duration::from_secs(60);
        let limits = DeploymentLimits::new(QuotaSpec::default());
        let now = Instant::now();
        assert_eq!(
            limits.limited(Some(hint), Duration::from_secs(1), cap),
            now + cap
        );

        let limits = DeploymentLimits::new(QuotaSpec::default());
        limits.observe(
            LimitObservation {
                remaining_tokens: Some(0),
                reset_tokens: Some(hint),
                ..LimitObservation::default()
            },
            cap,
        );
        assert_eq!(limits.cooldown_until(now), Some(now + cap));
        assert_eq!(limits.cooldown_until(now + cap), None);
    }

    /// The supply-unit park is the refusal's own reset, not the route's
    /// existing maximum: a longer cooldown borrowed from another static-header
    /// variant must not extend every alias of the refusing unit.
    #[tokio::test(start_paused = true)]
    async fn a_deployment_quota_park_uses_only_its_own_reset() {
        let limits = DeploymentLimits::new(QuotaSpec::default());
        let now = Instant::now();
        assert_eq!(
            limits.cool_down(Duration::from_secs(60)),
            now + Duration::from_secs(60)
        );
        let (route_until, refusal_until) = limits.deployment_quota_limited(
            Some(Duration::from_secs(5)),
            Duration::from_secs(1),
            Duration::from_secs(5),
            HOUR,
        );
        assert_eq!(
            route_until,
            now + Duration::from_secs(60),
            "the route keeps its existing maximum"
        );
        assert_eq!(
            refusal_until,
            now + Duration::from_secs(5),
            "the supply park gets only this refusal's reset"
        );
    }

    fn header(remaining: u32, reset_secs: u64) -> LimitObservation {
        LimitObservation {
            remaining_requests: Some(remaining),
            reset_requests: Some(Duration::from_secs(reset_secs)),
            ..LimitObservation::default()
        }
    }

    /// Reported remaining requests are a budget the gateway spends locally:
    /// each admission draws one, the leg is denied once the budget is spent,
    /// and it returns at the provider's reset. A fresh report replaces the
    /// local estimate, and a report without a reset is not trusted as a
    /// window (unknown stays unknown).
    #[tokio::test(start_paused = true)]
    async fn observed_request_budget_denies_until_reset_and_follows_new_reports() {
        let max = Duration::from_secs(86_400);
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let slot = ObservedSlot::default();
        let admit = || slot.admit(|| limits.admit_with_reason(0, false)).map(drop);
        let start = Instant::now();
        slot.observe(header(2, 30), max);
        let window = slot.window(start).expect("header window");
        assert_eq!(
            (window.remaining(), window.reset_at, window.source),
            (
                2,
                start + Duration::from_secs(30),
                WindowSource::ResponseHeader
            )
        );
        assert!(admit().is_ok());
        assert!(admit().is_ok());
        assert_eq!(admit().err(), Some(AdmissionDenial::ObservedQuota));
        assert_eq!(AdmissionDenial::ObservedQuota.log_key(), "observed_quota");
        assert_eq!(
            slot.spent_until(start),
            Some(start + Duration::from_secs(30))
        );

        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(slot.window(Instant::now()).is_none());
        assert!(admit().is_ok(), "the window reset");

        slot.observe(header(1, 10), max);
        assert!(admit().is_ok());
        slot.observe(header(5, 10), max);
        assert!(admit().is_ok(), "the newer report replaces");

        let slot = ObservedSlot::default();
        slot.observe(
            LimitObservation {
                remaining_requests: Some(1),
                ..LimitObservation::default()
            },
            max,
        );
        assert!(slot.window(Instant::now()).is_none());
    }

    /// A denial from the limits themselves does not spend the observed
    /// budget: only a send the gateway actually admits is charged.
    #[tokio::test(start_paused = true)]
    async fn observed_budget_is_charged_only_for_admitted_sends() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec {
            rpm: Some(1),
            ..QuotaSpec::default()
        }));
        let slot = ObservedSlot::default();
        slot.observe(header(2, 30), Duration::from_secs(86_400));
        let admit = || slot.admit(|| limits.admit_with_reason(0, false)).map(drop);
        assert!(admit().is_ok());
        assert_eq!(admit().err(), Some(AdmissionDenial::RequestsPerMinute));
        assert_eq!(slot.window(Instant::now()).unwrap().remaining(), 1);
    }

    /// A repaired body resent to the same deployment is another upstream
    /// send: it spends the observed budget like a first send does.
    #[tokio::test(start_paused = true)]
    async fn repair_resend_spends_the_observed_budget() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let slot = ObservedSlot::default();
        slot.observe(header(2, 30), Duration::from_secs(86_400));
        assert!(
            slot.admit(|| limits.admit_with_reason(0, false)).is_ok(),
            "first send"
        );
        assert!(
            slot.admit(|| limits
                .admit_repair(0)
                .then_some(())
                .ok_or(AdmissionDenial::Cooldown))
                .is_ok(),
            "repair resend"
        );
        assert_eq!(
            slot.admit(|| limits.admit_with_reason(0, false)).err(),
            Some(AdmissionDenial::ObservedQuota),
            "the repair spent the second reported request"
        );
    }

    /// A provider's explicit quota reset is authoritative: it can outlast the
    /// backoff cap and is only bounded by `quota_max`. Estimated backoffs and
    /// a deployment-local rate-limit hint still stop at `max`; an owned
    /// subscription's credential-scope Retry-After is covered by
    /// `a_credential_scope_transient_limit_keeps_its_backoff`.
    #[tokio::test(start_paused = true)]
    async fn quota_resets_use_the_quota_cap_and_mark_the_scope() {
        let (default, max, quota_max) = (
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_secs(86_400),
        );
        let now = Instant::now();
        let limits = DeploymentLimits::new(QuotaSpec::default());
        assert_eq!(
            limits.quota_limited(Some(Duration::from_secs(3_600)), default, max, quota_max),
            now + Duration::from_secs(3_600),
            "an explicit reset is honored beyond the backoff cap"
        );
        assert_eq!(limits.cooldown_scope(now), Some("credential"));

        let limits = DeploymentLimits::new(QuotaSpec::default());
        assert_eq!(
            limits.quota_limited(
                Some(Duration::from_secs(30 * 86_400)),
                default,
                max,
                quota_max
            ),
            now + quota_max,
            "the quota cap — not the backoff cap — bounds an explicit reset"
        );

        let limits = DeploymentLimits::new(QuotaSpec::default());
        assert_eq!(
            limits.quota_limited(None, default, max, quota_max),
            now + default,
            "an unhinted quota exhaustion keeps the estimate cap"
        );

        let limits = DeploymentLimits::new(QuotaSpec::default());
        assert_eq!(
            limits.limited(Some(Duration::from_secs(3_600)), default, max),
            now + max,
            "a rate-limit hint still clamps to the backoff cap"
        );
        assert_eq!(limits.cooldown_scope(now), Some("deployment"));

        // A proactive reset from observed headers is just as authoritative.
        let limits = DeploymentLimits::new(QuotaSpec::default());
        limits.observe(
            LimitObservation {
                remaining_requests: Some(0),
                reset_requests: Some(Duration::from_secs(3_600)),
                ..LimitObservation::default()
            },
            quota_max,
        );
        assert_eq!(
            limits.cooldown_until(now),
            Some(now + Duration::from_secs(3_600))
        );

        // A shorter cooldown landing later does not erase the scope marker.
        limits.cool_down(Duration::from_secs(1));
        assert_eq!(limits.cooldown_scope(now), Some("deployment"));
        let before = DeploymentLimits::new(QuotaSpec::default());
        before.cool_down_credential(Duration::from_secs(600));
        before.cool_down(Duration::from_secs(1));
        assert_eq!(before.cooldown_scope(now), Some("credential"));
        assert_eq!(before.cooldown_scope(now + Duration::from_secs(601)), None);
    }

    #[tokio::test(start_paused = true)]
    async fn credential_scope_survives_credential_then_deployment_overlap() {
        let start = Instant::now();
        let limits = DeploymentLimits::new(QuotaSpec::default());
        limits.cool_down_credential(Duration::from_secs(60));
        limits.cool_down(Duration::from_secs(120));

        assert_eq!(
            limits.cooldown_until(start),
            Some(start + Duration::from_secs(120))
        );
        assert_eq!(
            limits.quota_cooldown_until(start),
            Some(start + Duration::from_secs(60)),
            "the overlapping deployment cooldown must not erase the credential window"
        );
        assert_eq!(limits.cooldown_scope(start), Some("credential"));

        tokio::time::advance(Duration::from_secs(61)).await;
        let now = Instant::now();
        assert_eq!(limits.quota_cooldown_until(now), None);
        assert_eq!(limits.cooldown_scope(now), Some("deployment"));
        assert_eq!(
            limits.cooldown_until(now),
            Some(start + Duration::from_secs(120))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn credential_scope_survives_deployment_then_credential_overlap() {
        let start = Instant::now();
        let limits = DeploymentLimits::new(QuotaSpec::default());
        limits.cool_down(Duration::from_secs(120));
        limits.cool_down_credential(Duration::from_secs(60));

        assert_eq!(
            limits.cooldown_until(start),
            Some(start + Duration::from_secs(120))
        );
        assert_eq!(
            limits.quota_cooldown_until(start),
            Some(start + Duration::from_secs(60)),
            "a shorter credential window still has credential scope"
        );
        assert_eq!(limits.cooldown_scope(start), Some("credential"));

        tokio::time::advance(Duration::from_secs(61)).await;
        let now = Instant::now();
        assert_eq!(limits.quota_cooldown_until(now), None);
        assert_eq!(limits.cooldown_scope(now), Some("deployment"));
        assert_eq!(
            limits.cooldown_until(now),
            Some(start + Duration::from_secs(120))
        );
    }

    #[test]
    fn stream_permit_releases_concurrency_on_drop() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec {
            concurrent: Some(1),
            ..QuotaSpec::default()
        }));
        let now = Instant::now();
        let permit = limits.admit(0).unwrap();
        assert!(limits.admit(0).is_none());
        assert_eq!(limits.available_at(now, 1, false), now + CONCURRENCY_RETRY);
        drop(permit);
        assert!(limits.admit(0).is_some());
    }

    #[test]
    fn a_short_late_retry_after_cannot_shorten_an_existing_cooldown() {
        let limits = DeploymentLimits::new(QuotaSpec::default());
        let reset = limits.cool_down(Duration::from_secs(60));
        assert_eq!(limits.cool_down(Duration::from_secs(1)), reset);
        assert_eq!(limits.cooldown_until(Instant::now()), Some(reset));
        assert_eq!(limits.cooldown_until(reset), None);
    }

    /// Two legs on one route under separate accounts share the route's
    /// strikes, not its quota. A quota refusal parks the first account for
    /// the provider's reset; it is not a transient fault of the route, so the
    /// sibling account's own first unhinted limit still starts at the base
    /// wait instead of the second strike's doubled one.
    fn near_dur(actual: Duration, expected: Duration) {
        assert!(
            actual.abs_diff(expected) < Duration::from_millis(50),
            "{actual:?} vs {expected:?}"
        );
    }

    #[test]
    fn a_quota_refusal_does_not_escalate_a_sibling_account_s_backoff() {
        let route = DeploymentLimits::new(QuotaSpec::default());
        let sibling = route.on_route_of(Window::for_quota(QuotaSpec::default()), 0, None);
        let (default, max, quota_max) = (
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_secs(3_600),
        );
        route.quota_limited(Some(Duration::from_secs(600)), default, max, quota_max);
        let start = Instant::now();
        let wait = sibling.limited(None, default, max).duration_since(start);
        assert!(
            wait.abs_diff(default) < Duration::from_millis(50),
            "the sibling's first unhinted wait is {wait:?}, not {default:?}"
        );
    }

    /// An owned subscription's unhinted 429 is a credential-scope
    /// transient limit: it still backs off exponentially like any other
    /// transient limit. Only a quota refusal, the account's state, leaves
    /// the route's strikes alone.
    #[test]
    fn a_credential_scope_transient_limit_keeps_its_backoff() {
        let limits = DeploymentLimits::new(QuotaSpec::default());
        let (default, max, quota_max) = (
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_secs(3_600),
        );
        let wait = |hint| {
            let start = Instant::now();
            limits
                .limited_credential(hint, default, max, quota_max)
                .duration_since(start)
        };
        near_dur(wait(None), default);
        limits.clear_cooldowns();
        near_dur(wait(None), 2 * default);
        // A provider's Retry-After is the account's own statement, not an
        // estimate: it is honored past the backoff cap, up to quota_max.
        limits.clear_cooldowns();
        near_dur(
            wait(Some(Duration::from_secs(600))),
            Duration::from_secs(600),
        );
        limits.clear_cooldowns();
        near_dur(wait(Some(quota_max + Duration::from_secs(1))), quota_max);
    }

    #[test]
    fn repeated_unhinted_limits_back_off_exponentially_until_success() {
        let limits = DeploymentLimits::new(QuotaSpec::default());
        let (default, max) = (Duration::from_secs(1), Duration::from_secs(5));
        let wait_with = |limits: &DeploymentLimits, default, max| {
            let start = Instant::now();
            limits.limited(None, default, max).duration_since(start)
        };
        let wait = |limits: &DeploymentLimits, hint| {
            let start = Instant::now();
            limits.limited(hint, default, max).duration_since(start)
        };
        let near = |actual: Duration, expected: Duration| {
            assert!(
                actual.abs_diff(expected) < Duration::from_millis(50),
                "{actual:?} vs {expected:?}"
            );
        };
        near(wait(&limits, None), default);
        // A concurrent 429 that lands during the cooldown does not escalate it.
        near(wait(&limits, None), default);
        limits.clear_cooldowns();
        near(wait(&limits, None), 2 * default);
        limits.clear_cooldowns();
        near(wait(&limits, None), 4 * default);
        limits.clear_cooldowns();
        near(wait(&limits, None), max);
        limits.clear_cooldowns();
        near(
            wait(&limits, Some(Duration::from_millis(300))),
            Duration::from_millis(300),
        );
        limits.clear_cooldowns();
        limits.succeeded();
        near(wait(&limits, None), default);
        for _ in 0..40 {
            limits.clear_cooldowns();
            limits.limited(None, Duration::from_millis(1), Duration::from_secs(3_600));
        }
        limits.clear_cooldowns();
        near(
            wait_with(
                &limits,
                Duration::from_millis(1),
                Duration::from_secs(3_600),
            ),
            Duration::from_secs(3_600),
        );
    }

    #[test]
    fn token_and_daily_quotas_skip_the_deployment_until_the_window_frees() {
        let tpm = Arc::new(DeploymentLimits::new(QuotaSpec {
            tpm: Some(100),
            ..QuotaSpec::default()
        }));
        assert!(tpm.admit(60).is_some());
        assert!(tpm.admit(60).is_none(), "tpm counts estimated tokens");
        assert!(tpm.admit(40).is_some());

        for spec in [
            QuotaSpec {
                rpd: Some(1),
                ..QuotaSpec::default()
            },
            QuotaSpec {
                tpd: Some(10),
                ..QuotaSpec::default()
            },
        ] {
            let limits = Arc::new(DeploymentLimits::new(spec.clone()));
            let now = Instant::now();
            assert!(limits.admit(10).is_some());
            assert!(limits.admit(1).is_none(), "{spec:?} is a daily quota");
            assert!(limits.available_at(now, 1, false) >= now + Duration::from_secs(86_399));
        }
    }

    #[test]
    fn a_request_larger_than_the_token_quota_still_reaches_an_idle_deployment() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec {
            tpm: Some(100),
            ..QuotaSpec::default()
        }));
        assert!(limits.admit(500).is_some());
        assert!(limits.admit(1).is_none());
    }

    #[test]
    fn token_quota_retry_time_accounts_for_the_request_size() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec {
            tpm: Some(100),
            ..QuotaSpec::default()
        }));
        let now = Instant::now();
        assert!(limits.admit(60).is_some());
        assert!(limits.available_at(now, 60, false) >= now + Duration::from_secs(59));
        assert_eq!(limits.available_at(now, 40, false), now);
    }

    #[test]
    fn zero_token_requests_leave_no_token_window_entries() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec {
            tpd: Some(10),
            ..QuotaSpec::default()
        }));
        for _ in 0..3 {
            assert!(limits.admit(0).is_some());
        }
        assert!(
            matches!(limits.windows[0].lock(Instant::now()), WindowGuard::Sliding(ref used) if used.entries.is_empty()),
            "zero-token requests leave no sliding entries"
        );
    }

    /// The cooldown invariant lives in admission itself: a caller that never
    /// checks `cooldown_until` — or checked it before a concurrent 429 landed —
    /// is still refused, so a cooling deployment is never charged.
    #[tokio::test(start_paused = true)]
    async fn admission_is_refused_for_the_whole_cooldown() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        assert!(limits.admit(0).is_some(), "an idle deployment admits");
        limits.cool_down(Duration::from_secs(60));
        assert!(
            limits.admit(0).is_none(),
            "no admission while the cooldown runs"
        );
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            limits.admit(0).is_some(),
            "admission resumes once the cooldown expires"
        );
    }

    #[test]
    fn after_a_limit_only_one_probe_is_in_flight_until_a_success() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        limits.limited(None, Duration::from_millis(1), Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(5));
        let probe = limits.admit(0).expect("one probe after the cooldown");
        assert!(limits.admit(0).is_none(), "others wait for the probe");
        drop(probe);
        let probe = limits.admit(0).expect("a new probe once the last one ends");
        limits.succeeded();
        drop(probe);
        let (a, b) = (limits.admit(0), limits.admit(0));
        assert!(
            a.is_some() && b.is_some(),
            "a success restores full traffic"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_limit_strikes_stop_gating_admission() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let (default, max) = (Duration::from_secs(1), Duration::from_secs(5));
        limits.limited(None, default, max);
        tokio::time::advance(default).await;
        let _probe = limits.admit(0).expect("one probe after the cooldown");
        assert_eq!(
            limits.admit_with_reason(0, false).err(),
            Some(AdmissionDenial::Probe)
        );

        tokio::time::advance(max).await;
        let now = Instant::now();
        assert_eq!(limits.available_at(now, 0, false), now);
        let _admitted = limits
            .admit_with_reason(0, false)
            .expect("stale strikes no longer gate admission");
    }

    /// A quota reset parks the credential and, once it is over, admits
    /// again without the single-request recovery probe: the probe gate is
    /// for rate-limit strikes, and a quota refusal records none.
    #[tokio::test(start_paused = true)]
    async fn a_quota_reset_does_not_gate_recovery_behind_a_probe() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let (default, max) = (Duration::from_secs(1), Duration::from_secs(5));
        let reset = Duration::from_secs(10);
        limits.quota_limited(Some(reset), default, max, reset);
        tokio::time::advance(reset).await;
        let (first, second) = (limits.admit(0), limits.admit(0));
        assert!(
            first.is_some() && second.is_some(),
            "a quota reset leaves no recovery probe behind"
        );
    }

    /// The recovery probe gate and the strike that feeds it belong to
    /// rate-limit strikes; a quota reset parks the credential without one
    /// (a quota refusal is the account's state, not a fault of the route).
    #[tokio::test(start_paused = true)]
    async fn stale_limit_strikes_do_not_extend_backoff() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        let (default, max) = (Duration::from_secs(1), Duration::from_secs(5));
        limits.limited(None, default, max);
        tokio::time::advance(default).await;
        let probe = limits.admit(0).expect("one probe after the cooldown");
        assert_eq!(
            limits.admit_with_reason(0, false).err(),
            Some(AdmissionDenial::Probe)
        );
        drop(probe);

        // No further rate-limit response or success by `max` after the
        // cooldown deadline: the stale strike neither gates admission nor
        // raises the next backoff.
        tokio::time::advance(max).await;
        let now = Instant::now();
        assert_eq!(limits.available_at(now, 0, false), now);
        assert_eq!(limits.limited(None, default, max), now + default);
    }

    /// Credential windows are hard ceilings: an oversized request is rejected
    /// even on an empty window, while a deployment quota admits it to keep an
    /// undersized quota from deadlocking the deployment.
    #[test]
    fn a_credential_window_rejects_a_request_larger_than_the_empty_window() {
        let key = Window::for_credential(QuotaSpec {
            tpd: Some(100),
            ..QuotaSpec::default()
        });
        let shared = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &key));
        assert!(shared.admit(150).is_none());
        assert!(shared.admit(90).is_some());
        assert!(shared.admit(20).is_none(), "90 + 20 exceeds tpd = 100");

        let own_quota = Arc::new(DeploymentLimits::new(QuotaSpec {
            tpd: Some(100),
            ..QuotaSpec::default()
        }));
        assert!(
            own_quota.admit(150).is_some(),
            "a deployment quota still admits an oversized request when idle"
        );
    }

    /// The free-allowance ledger: a token cap parks the leg at 90 percent of
    /// the cap, not at the cap itself — the request that crosses a provider's
    /// free quota is the one that bills the account. A window with
    #[test]
    fn a_first_request_past_the_park_level_is_refused_on_an_empty_soft_window() {
        let window = Window::windows_for_leg(
            QuotaSpec {
                fixed: vec![llmux_types::FixedWindowSpec {
                    unit: FixedUnit::Tokens,
                    max: 1_000,
                    span_secs: 86_400,
                    anchor: SystemTime::UNIX_EPOCH,
                    price: None,
                }],
                park_at_percent: 90,
                ..QuotaSpec::default()
            },
            false,
            false,
        );
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        assert_eq!(
            limits.admit_with_reason(950, false).err(),
            Some(AdmissionDenial::FixedTokens),
            "950 of a 1,000 cap is past the 900 park level"
        );
    }

    /// `park_at_percent = 100` admits up to the cap as before.
    #[test]
    fn free_allowance_parks_at_park_at_percent_of_the_cap() {
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            park_at_percent: 90,
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        assert!(
            limits.admit(900_000).is_some(),
            "exactly the park level still fits"
        );
        assert_eq!(
            limits.admit_with_reason(1, false).err(),
            Some(AdmissionDenial::FixedTokens),
            "one more token is past the park level and refused"
        );

        let full = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            park_at_percent: 100,
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &full));
        assert!(
            limits.admit(1_000_000).is_some(),
            "100 percent admits the cap"
        );
    }

    /// A `usd_cents` window meters spend: admission charges an estimate from
    /// the token count and the price, and the response's reported usage
    /// settles it to the real split of input and output tokens.
    #[test]
    fn spend_window_settles_the_admission_estimate_to_the_reported_usage() {
        let price = llmux_types::PricePerMtok {
            input: 1_000,
            output: 2_000,
        };
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::UsdCents,
                max: 3_500,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: Some(price),
            }],
            park_at_percent: 90,
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        // Admission charges every estimated token at the higher price ($2
        // for a million), so the estimate overstates a mostly-input request.
        let permit = limits
            .admit(1_000_000)
            .expect("two dollars of estimated tokens fit");
        // Before the settle the ledger holds the $2.00 estimate, and a
        // second estimate would pass the $31.50 park level of the $35 cap...
        assert!(
            limits.admit(20_000_000).is_none(),
            "the unsettled estimate still meters the window"
        );
        let settle = permit.settle_hook().expect("a charged admission settles");
        settle(&TokenUsage {
            input_tokens: Some(900_000),
            output_tokens: Some(100_000),
            ..TokenUsage::default()
        });
        // ...but 900K input at $1/M plus 100K output at $2/M is $1.10, and
        // the settled ledger has $1.10 where the estimate held $2.00: a
        // request of $1.90 in estimated tokens now fits under the park
        // level where it did not before.
        let second = limits
            .admit(950_000)
            .expect("the settled ledger has room the estimate did not");
        let _ = second;
    }

    /// A token window meters what the upstream reported, not the admission
    /// estimate: a request that omitted its output limit is charged only its
    /// input at admission, and the settle adds the generated tokens, so a free
    /// daily allowance cannot be overrun by output the estimate never saw.
    #[test]
    fn token_window_settles_the_admission_estimate_to_the_reported_usage() {
        let window = Window::for_credential(QuotaSpec {
            tpd: Some(10_000),
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        let permit = limits.admit(1_000).expect("an empty day admits");
        permit.settle_hook().expect("a charged admission settles")(&TokenUsage {
            input_tokens: Some(1_000),
            output_tokens: Some(8_000),
            ..TokenUsage::default()
        });
        assert!(
            limits.admit(2_000).is_none(),
            "9,000 reported tokens leave no room for 2,000 more"
        );
    }

    /// A parked free allowance recovers by itself when its window resets:
    /// the ledger stops at the park level, and the next anchored window
    /// starts from zero. The clock is paused, so the test advances across
    /// the two-second boundary instead of sleeping through it.
    #[tokio::test(start_paused = true)]
    async fn free_allowance_recovers_when_the_window_resets() {
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::Tokens,
                max: 1_000,
                span_secs: 2,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            park_at_percent: 90,
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        let _first = limits.admit(900).expect("the park level fits");
        assert_eq!(
            limits.admit_with_reason(1, false).err(),
            Some(AdmissionDenial::FixedTokens),
            "past the park level the leg is parked"
        );
        tokio::time::advance(Duration::from_secs(3)).await;
        let _after = limits
            .admit(900)
            .expect("the reset window admits the allowance again");
    }

    /// Spend is metered in micro-cents: a request that costs less than one
    /// cent still draws its share of the allowance, where whole-cent
    /// accounting rounded it to nothing.
    #[test]
    fn spend_below_one_cent_still_draws_the_allowance() {
        // Prices are cents per million tokens; the ledger meters micro-cents.
        let price = llmux_types::PricePerMtok {
            input: 1_000,
            output: 200,
        };
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::UsdCents,
                max: 1,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: Some(price),
            }],
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        // Admission charges the higher of the two prices: 200 tokens at
        // 1,000 cents a million is 0.2 cents, nothing to whole-cent
        // accounting and a fifth of the cent here.
        for _ in 0..5 {
            limits
                .admit(200)
                .expect("a sub-cent request fits the one-cent allowance");
        }
        assert_eq!(
            limits.admit_with_reason(200, false).err(),
            Some(AdmissionDenial::FixedTokens),
            "5 sub-cent requests add up to the cent"
        );
    }

    /// A request that costs more than the whole spend allowance is never
    /// admitted, not even to an idle leg: spend is a hard ceiling wherever
    /// it is configured.
    #[test]
    fn an_oversized_spend_request_is_refused_on_an_idle_leg() {
        let price = llmux_types::PricePerMtok {
            input: 1_000,
            output: 1_000,
        };
        let window = Window::for_quota(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::UsdCents,
                max: 100,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: Some(price),
            }],
            ..QuotaSpec::default()
        })
        .pop()
        .unwrap();
        let limits = Arc::new(DeploymentLimits::with_shared(
            QuotaSpec::default(),
            std::slice::from_ref(&window),
        ));
        assert!(
            limits.admit(200_000_000).is_none(),
            "200 cents of estimated tokens never fit a 100-cent allowance"
        );
        let ready = limits.available_at(Instant::now(), 200_000_000, false);
        assert!(ready > Instant::now(), "the refusal points at the reset");
    }

    /// The park percentage scales fixed allowances only. A credential with a
    /// one-request-per-minute limit must keep admitting while its fixed
    /// allowance is unused, whatever the percentage.
    #[tokio::test(start_paused = true)]
    async fn park_percent_leaves_sliding_rate_limits_alone() {
        let limits = Arc::new(DeploymentLimits::with_shared(
            QuotaSpec {
                rpm: Some(1),
                park_at_percent: 90,
                ..QuotaSpec::default()
            },
            &Window::for_credential(QuotaSpec {
                fixed: vec![llmux_types::FixedWindowSpec {
                    unit: FixedUnit::Tokens,
                    max: 1_000,
                    span_secs: 86_400,
                    anchor: SystemTime::UNIX_EPOCH,
                    price: None,
                }],
                park_at_percent: 90,
                ..QuotaSpec::default()
            }),
        ));
        let _first = limits.admit(1).expect("the first request fits");
        assert_eq!(
            limits.admit_with_reason(1, false).err(),
            Some(AdmissionDenial::RequestsPerMinute),
            "the second request in the minute is a rate refusal"
        );
        tokio::time::advance(MINUTE + Duration::from_secs(1)).await;
        limits
            .admit(1)
            .expect("the rate limit clears with the minute");
    }

    /// A token settle that lands after its sliding charge aged out must not
    /// refund a newer request's charge: that request's tokens still meter
    /// the minute, so a third request over the cap is refused.
    #[tokio::test(start_paused = true)]
    async fn a_late_token_settle_leaves_newer_sliding_charges_alone() {
        let window = Window::for_credential(QuotaSpec {
            tpm: Some(1_000),
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        let first = limits.admit(600).expect("an empty minute admits");
        tokio::time::advance(MINUTE + Duration::from_secs(1)).await;
        let _second = limits.admit(600).expect("the first charge aged out");
        first.settle_hook().expect("a charged admission settles")(&TokenUsage {
            input_tokens: Some(50),
            output_tokens: Some(50),
            ..TokenUsage::default()
        });
        assert!(
            limits.admit(800).is_none(),
            "the second request's 600 tokens still meter the minute"
        );
    }

    /// A response that settles after its fixed window reset refunds nothing
    /// from the new window: another request's reservation there survives.
    #[tokio::test(start_paused = true)]
    async fn a_settle_after_the_reset_leaves_the_new_window_alone() {
        let price = llmux_types::PricePerMtok {
            input: 1_000,
            output: 1_000,
        };
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::UsdCents,
                max: 3_500,
                span_secs: 2,
                anchor: SystemTime::UNIX_EPOCH,
                price: Some(price),
            }],
            ..QuotaSpec::default()
        })
        .pop()
        .unwrap();
        let limits = Arc::new(DeploymentLimits::with_shared(
            QuotaSpec::default(),
            std::slice::from_ref(&window),
        ));
        let first = limits.admit(1_000_000).expect("one dollar fits");
        // Cross the two-second boundary.
        tokio::time::advance(Duration::from_secs(3)).await;
        let second = limits.admit(1_000_000).expect("the new window is empty");
        first.settle_hook().expect("a charged admission settles")(&TokenUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..TokenUsage::default()
        });
        let guard = window.lock(Instant::now());
        // One dollar of a 1Mtok request at 1000 micro-cents a token, the
        // second admission's estimate, untouched by the first's settle.
        assert_eq!(
            guard.total(),
            1_000_000_000,
            "the late settle neither refunds nor charges the new window"
        );
        drop(second);
    }

    /// A parked window reports its reset, not "now": admission refuses at
    /// the park level, so the recovery estimate must use the same level.
    #[test]
    fn a_parked_window_reports_its_reset_rather_than_now() {
        let limits = Arc::new(DeploymentLimits::with_shared(
            QuotaSpec::default(),
            &Window::for_credential(QuotaSpec {
                fixed: vec![llmux_types::FixedWindowSpec {
                    unit: FixedUnit::Tokens,
                    max: 1_000,
                    span_secs: 86_400,
                    anchor: SystemTime::UNIX_EPOCH,
                    price: None,
                }],
                park_at_percent: 90,
                ..QuotaSpec::default()
            }),
        ));
        let _first = limits.admit(900).expect("the park level fits");
        assert!(limits.admit(1).is_none(), "past the park level");
        let now = Instant::now();
        assert!(
            limits.available_at(now, 1, false) > now,
            "a parked window is closed until its reset"
        );
    }

    /// A request that can never fit a credential window must report a retry
    /// when the window resets, not "now": an empty window's `free_at` has no
    /// entries to wait on, so it would otherwise answer immediately.
    #[test]
    fn an_impossible_request_on_a_credential_window_retries_when_it_resets() {
        let key = Window::for_credential(QuotaSpec {
            tpd: Some(100),
            ..QuotaSpec::default()
        });
        let shared = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &key));
        let now = Instant::now();
        assert!(shared.admit(150).is_none());
        assert!(
            shared.available_at(now, 150, false) >= now + Duration::from_secs(86_399),
            "a request that can never fit waits the whole window"
        );
    }

    #[test]
    fn deployments_sharing_a_key_quota_draw_on_one_window() {
        let key = Window::for_credential(QuotaSpec {
            rpm: Some(1),
            tpd: Some(1_000),
            ..QuotaSpec::default()
        });
        let a = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &key));
        let b = Arc::new(DeploymentLimits::with_shared(
            QuotaSpec {
                rpm: Some(10),
                ..QuotaSpec::default()
            },
            &key,
        ));
        let now = Instant::now();
        assert!(a.admit(10).is_some());
        assert!(
            b.admit(10).is_none(),
            "the key's rpm is shared across its deployments"
        );
        assert!(b.available_at(now, 1, false) >= now + Duration::from_secs(59));
    }

    #[test]
    fn a_limit_after_a_header_cooldown_still_starts_probing() {
        let limits = Arc::new(DeploymentLimits::new(QuotaSpec::default()));
        limits.observe(
            LimitObservation {
                remaining_requests: Some(0),
                reset_requests: Some(Duration::from_millis(1)),
                ..LimitObservation::default()
            },
            Duration::from_secs(1),
        );
        limits.limited(None, Duration::from_millis(1), Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(5));
        let now = Instant::now();
        let _probe = limits.admit(0).expect("one probe");
        assert!(
            limits.admit(0).is_none(),
            "a header cooldown must not hide the limit"
        );
        assert_eq!(limits.available_at(now, 0, false), now + CONCURRENCY_RETRY);
    }

    fn fixed_requests_at(span_secs: u32, max: u32, anchor: SystemTime) -> QuotaSpec {
        QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Requests,
                max,
                span_secs,
                anchor,
                price: None,
            }],
            ..QuotaSpec::default()
        }
    }

    fn fixed_requests(span_secs: u32, max: u32) -> QuotaSpec {
        fixed_requests_at(span_secs, max, SystemTime::now())
    }

    /// A fixed anchored window spends its whole budget, then parks every
    /// request until the boundary — and at the boundary the WHOLE budget
    /// returns at once. That wholesale refresh is the difference from a
    /// sliding window, which would ration the budget back one entry at a
    /// time and could never front-load a fresh window.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_refreshes_the_whole_budget_at_the_boundary() {
        let limits = Arc::new(DeploymentLimits::new(fixed_requests(3_600, 2)));
        assert!(limits.admit(0).is_some());
        assert!(limits.admit(0).is_some());
        assert!(limits.admit(0).is_none(), "the window budget is spent");
        let now = Instant::now();
        let ready = limits.available_at(now, 0, false);
        assert!(
            ready > now + Duration::from_secs(3_500) && ready <= now + Duration::from_secs(3_601),
            "the retry is the window boundary, not a gradual expiry: {ready:?} vs {now:?}"
        );
        tokio::time::advance(Duration::from_secs(3_601)).await;
        assert!(
            limits.admit(0).is_some(),
            "crossing the boundary restores the budget"
        );
        assert!(
            limits.admit(0).is_some(),
            "the whole budget returns at once — none of it waits for the first charge to age out"
        );
        assert!(limits.admit(0).is_none());
    }

    /// A rebuild inside the same anchored window must keep the budget the
    /// window already spent: a catalog re-poll or a reload hands the leg a new
    /// limit set, not a fresh allowance the provider still counts as spent.
    #[tokio::test(start_paused = true)]
    async fn a_rebuilt_fixed_window_keeps_the_budget_of_the_window_it_replaces() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let rebuilt = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            rebuilt.admit(0).is_none(),
            "an identical window must not refill on a rebuild"
        );
    }

    /// A cap, anchor or span that changed is a different window: the old
    /// spend says nothing about the new allowance, so it starts empty. The
    /// unchanged rebuild in the middle is the control: without it, "starts
    /// fresh" would be satisfied by an adoption that carries nothing at all.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_whose_cap_or_phase_changed_starts_fresh() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let unchanged = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        unchanged.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            unchanged.admit(0).is_none(),
            "control: the identical rebuild did carry, so the cases below test the shape check"
        );

        // Same phase, a wider cap: the whole new allowance is available.
        let raised = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 3, anchor)));
        raised.adopt_fixed_usage(&previous, Instant::now());
        for slot in 0..3 {
            assert!(
                raised.admit(0).is_some(),
                "a changed cap starts a fresh window (slot {slot})"
            );
        }
        assert!(raised.admit(0).is_none());

        // A moved phase: the previous index does not identify this window.
        let moved = Arc::new(DeploymentLimits::new(fixed_requests_at(
            86_400,
            2,
            anchor + Duration::from_secs(1_000),
        )));
        moved.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            moved.admit(0).is_some(),
            "a changed anchor starts a fresh window"
        );
    }

    /// A rebuild after the anchored boundary must not carry the previous day's
    /// total into the new window: the boundary returns the whole allowance.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_carried_past_the_boundary_starts_fresh() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(3_600, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the window budget is spent");

        // Control: inside the same span the same rebuild must carry, or the
        // boundary case below would pass on an adoption that carries nothing.
        let inside = Arc::new(DeploymentLimits::new(fixed_requests_at(3_600, 2, anchor)));
        inside.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            inside.admit(0).is_none(),
            "control: the same-span rebuild carried the spent budget"
        );

        tokio::time::advance(Duration::from_secs(3_601)).await;
        let rebuilt = Arc::new(DeploymentLimits::new(fixed_requests_at(3_600, 2, anchor)));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            rebuilt.admit(0).is_some(),
            "a crossed boundary starts a fresh window"
        );
    }

    /// A borrowed window — a credential's, a shared group's, a subscription
    /// guard's — is one scope for several legs, so it keeps today's
    /// fresh-on-reload behaviour: only the windows built from the leg's own
    /// quota carry.
    #[tokio::test(start_paused = true)]
    async fn adoption_leaves_a_borrowed_window_fresh() {
        let anchor = SystemTime::now();
        // The leg's own allowance binds first: its spend must carry.
        let key = Window::for_credential(fixed_requests_at(3_600, 5, anchor));
        let previous = Arc::new(DeploymentLimits::with_shared(
            fixed_requests_at(3_600, 1, anchor),
            &key,
        ));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the leg's own window is spent");

        let rebuilt_key = Window::for_credential(fixed_requests_at(3_600, 5, anchor));
        let rebuilt = Arc::new(DeploymentLimits::with_shared(
            fixed_requests_at(3_600, 1, anchor),
            &rebuilt_key,
        ));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        assert!(
            rebuilt.admit(0).is_none(),
            "the leg's own window carried, so the borrowed case below is a scope test"
        );

        // The borrowed allowance binds instead: it belongs to the credential,
        // which other legs draw on, so a rebuild must hand it back fresh.
        let borrowed_key = Window::for_credential(fixed_requests_at(3_600, 1, anchor));
        let shared_previous = Arc::new(DeploymentLimits::with_shared(
            fixed_requests_at(3_600, 5, anchor),
            &borrowed_key,
        ));
        assert!(shared_previous.admit(0).is_some());
        assert!(
            shared_previous.admit(0).is_none(),
            "the borrowed credential window is spent"
        );

        let fresh_key = Window::for_credential(fixed_requests_at(3_600, 1, anchor));
        let shared_rebuilt = Arc::new(DeploymentLimits::with_shared(
            fixed_requests_at(3_600, 5, anchor),
            &fresh_key,
        ));
        shared_rebuilt.adopt_fixed_usage(&shared_previous, Instant::now());
        assert!(
            shared_rebuilt.admit(0).is_some(),
            "a borrowed window must not carry across a rebuild"
        );
        assert!(
            shared_rebuilt.admit(0).is_none(),
            "and it is fresh, not unlimited: its one unit is now spent"
        );
    }

    /// A minute cap arrives as a sliding rate limit, and the window builder
    /// places the sliding windows before the fixed ones: the daily window
    /// moves from the first position to the second. Pairing windows by their
    /// position would compare a sliding window with a fixed one and lose the
    /// daily spend inside the same UTC day, so the pair is the one whose own
    /// shape and anchor match.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_keeps_its_spend_when_a_sliding_window_is_added() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let mut spec = fixed_requests_at(86_400, 2, anchor);
        spec.rpm = Some(10);
        let rebuilt = Arc::new(DeploymentLimits::new(spec));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        assert_eq!(
            rebuilt.admit_with_reason(0, false).err(),
            Some(AdmissionDenial::FixedRequests),
            "the rate limit added in front of it must not refill the spent daily window"
        );
    }

    /// The reverse edit must not refill either: dropping the minute cap removes
    /// the sliding window again, so the daily window moves back one place. Its
    /// spend is the same day's spend, whichever position it takes.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_keeps_its_spend_when_a_sliding_window_is_removed() {
        let anchor = SystemTime::now();
        let mut spec = fixed_requests_at(86_400, 2, anchor);
        spec.rpm = Some(10);
        let previous = Arc::new(DeploymentLimits::new(spec));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let rebuilt = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        assert_eq!(
            rebuilt.admit_with_reason(0, false).err(),
            Some(AdmissionDenial::FixedRequests),
            "dropping the rate limit must not refill the spent daily window"
        );
    }

    /// The shape rule still decides after a sliding window moved the daily
    /// window: a cap that changed between the two limit sets is a different
    /// allowance, so it starts fresh even though its unit, span and anchor
    /// still match the previous window.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_window_whose_cap_changed_starts_fresh_beside_an_added_sliding_window() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let mut spec = fixed_requests_at(86_400, 3, anchor);
        spec.rpm = Some(10);
        let rebuilt = Arc::new(DeploymentLimits::new(spec));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        for slot in 0..3 {
            assert!(
                rebuilt.admit(0).is_some(),
                "a raised daily cap starts fresh, not one unit short (slot {slot})"
            );
        }
        assert!(rebuilt.admit(0).is_none());
    }

    /// Each previous window feeds at most one new window: pairing on shape
    /// alone would let a second window of the same shape draw the same spend
    /// again, counting one day's usage twice.
    #[tokio::test(start_paused = true)]
    async fn adoption_carries_each_previous_window_once() {
        let anchor = SystemTime::now();
        let previous = Arc::new(DeploymentLimits::new(fixed_requests_at(86_400, 2, anchor)));
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_some());
        assert!(previous.admit(0).is_none(), "the daily budget is spent");

        let doubled = llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Requests,
            max: 2,
            span_secs: 86_400,
            anchor,
            price: None,
        };
        let rebuilt = Arc::new(DeploymentLimits::new(QuotaSpec {
            fixed: vec![doubled, doubled],
            ..QuotaSpec::default()
        }));
        rebuilt.adopt_fixed_usage(&previous, Instant::now());
        let now = Instant::now();
        let used: Vec<u64> = rebuilt
            .window_snapshots(now)
            .iter()
            .map(|window| window.used)
            .collect();
        assert_eq!(
            used,
            vec![2, 0],
            "one spent window must feed one new window, never two"
        );
    }

    /// Availability is an estimate at the caller's scan instant, not a hidden
    /// read of whatever time it is when the mutex happens to be acquired. This
    /// scan was captured while the window was still exhausted; even after the
    /// real clock crosses the boundary, evaluating that scan must report the
    /// boundary the caller saw.
    #[tokio::test(start_paused = true)]
    async fn fixed_window_availability_is_evaluated_at_the_scan_instant() {
        let anchor = SystemTime::now() - Duration::from_secs(3_500);
        let limits = Arc::new(DeploymentLimits::new(fixed_requests_at(3_600, 1, anchor)));
        assert!(limits.admit(0).is_some());
        let scan = Instant::now();
        tokio::time::advance(Duration::from_secs(101)).await;

        let ready = limits.available_at(scan, 0, false);
        assert!(
            ready > scan + Duration::from_secs(90) && ready <= scan + Duration::from_secs(101),
            "the scan-time estimate is the anchored boundary, not the later lock-acquisition time: {ready:?} vs {scan:?}"
        );
    }

    /// A caller that captured `now` before a reset boundary can acquire the
    /// window lock only after another caller charged the new window. The stale
    /// timestamp must neither move the index backward nor erase that charge;
    /// the delayed admission belongs to the current window too.
    #[tokio::test(start_paused = true)]
    async fn stale_fixed_window_timestamps_cannot_erase_current_window_charges() {
        let anchor = SystemTime::now() - Duration::from_secs(3_500);
        let window = Window::for_credential(fixed_requests_at(3_600, 10, anchor))
            .pop()
            .unwrap();
        let stale = Instant::now();
        tokio::time::advance(Duration::from_secs(101)).await;
        let current = Instant::now();
        let current_index = {
            let mut guard = window.lock_for_admission(current);
            guard.charge(current, 1);
            assert_eq!(guard.total(), 1);
            match &guard {
                WindowGuard::Fixed(used) => used.index,
                WindowGuard::Sliding(_) => panic!("fixed window expected"),
            }
        };

        {
            let guard = window.lock(stale);
            assert_eq!(
                guard.total(),
                1,
                "a stale lock must not erase the current window"
            );
            match &guard {
                WindowGuard::Fixed(used) => assert_eq!(used.index, current_index),
                WindowGuard::Sliding(_) => panic!("fixed window expected"),
            }
        }
        let mut delayed = window.lock_for_admission(stale);
        delayed.charge(stale, 1);
        assert_eq!(
            delayed.total(),
            2,
            "the delayed admission is accounted in the current window"
        );
    }

    /// Start partway through an anchored window and stagger the charges. At
    /// the boundary both charges are still younger than the span, so a sliding
    /// implementation would keep them; the fixed window must nevertheless
    /// return the whole allowance exactly at that boundary.
    #[tokio::test(start_paused = true)]
    async fn fixed_reset_is_anchored_not_sliding_for_staggered_charges() {
        let anchor = SystemTime::now() - Duration::from_secs(1_000);
        let limits = Arc::new(DeploymentLimits::new(fixed_requests_at(3_600, 2, anchor)));
        assert!(limits.admit(0).is_some());
        tokio::time::advance(Duration::from_secs(100)).await;
        assert!(limits.admit(0).is_some());
        assert!(limits.admit(0).is_none(), "the window budget is spent");

        let now = Instant::now();
        let ready = limits.available_at(now, 0, false);
        assert!(
            ready > now + Duration::from_secs(2_490) && ready <= now + Duration::from_secs(2_501),
            "retry is the next anchored boundary, not either charge's sliding expiry: {ready:?} vs {now:?}"
        );
        tokio::time::advance(Duration::from_secs(2_501)).await;
        assert!(
            limits.admit(0).is_some(),
            "the boundary resets even though the first charge is only about 2,601s old"
        );
        assert!(
            limits.admit(0).is_some(),
            "the second slot returns too even though its charge is only about 2,501s old"
        );
        assert!(limits.admit(0).is_none());
    }

    /// Token-unit fixed windows charge estimated tokens, and a credential's
    /// fixed window is a hard ceiling even on an empty window — an oversized
    /// request can never slip through a free allowance by being first.
    #[tokio::test(start_paused = true)]
    async fn a_fixed_credential_window_counts_tokens_as_a_hard_ceiling() {
        let spec = QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 100,
                span_secs: 3_600,
                anchor: SystemTime::now(),
                price: None,
            }],
            ..QuotaSpec::default()
        };
        let shared = Window::for_credential(spec.clone());
        let keyed = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &shared));
        assert!(
            keyed.admit(150).is_none(),
            "an oversized request is rejected even when the window is empty"
        );
        assert!(keyed.admit(60).is_some());
        assert!(keyed.admit(60).is_none(), "60 + 60 exceeds the window");
        assert!(keyed.admit(40).is_some());
        tokio::time::advance(Duration::from_secs(3_601)).await;
        assert!(
            keyed.admit(100).is_some(),
            "the full token budget returns at the boundary"
        );

        let own = Arc::new(DeploymentLimits::new(spec));
        assert!(
            own.admit(150).is_some(),
            "a deployment-level fixed window still admits an oversized request when idle"
        );
    }

    /// A leg-level fixed TOKEN window on a FREE leg is a ceiling like spend:
    /// free supply is an allowance the provider cuts off, so a request larger
    /// than the whole allowance is refused on an empty window too. The same
    /// window on a billed leg stays soft: a paid leg's token cap rations a
    /// budget rather than guarding a cutoff.
    #[test]
    fn a_fixed_token_window_on_a_free_leg_is_a_hard_ceiling() {
        let spec = QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..QuotaSpec::default()
        };
        // The windows are the route's; the binding's billing decides how
        // they are read.
        let limits = Arc::new(DeploymentLimits::for_leg(spec.clone(), true));
        assert!(
            limits.admit_with_reason(2_000, true).is_err(),
            "an oversized request is refused on an empty free window"
        );
        // The permit is kept: dropping it returns the charge.
        let first = limits
            .admit_with_reason(600, true)
            .expect("600 fits the empty window");
        assert!(
            limits.admit_with_reason(600, true).is_err(),
            "600 + 600 exceeds the window"
        );
        assert!(limits.admit_with_reason(400, true).is_ok());
        drop(first);
        let idle = Arc::new(DeploymentLimits::for_leg(spec.clone(), true));
        assert!(
            idle.admit_with_reason(2_000, false).is_ok(),
            "a billed binding reads the same window as soft when idle"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn parked_window_snapshot_reports_usable_remaining() {
        let window = Window::for_credential(QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            park_at_percent: 90,
            ..QuotaSpec::default()
        });
        let limits = Arc::new(DeploymentLimits::with_shared(QuotaSpec::default(), &window));
        let snapshot = || {
            limits
                .window_snapshots(Instant::now())
                .into_iter()
                .find(|window| window.unit == "tokens" && window.span_secs == 86_400)
                .expect("fixed token window")
        };

        let _permit = limits.admit(900).expect("exactly the park level fits");
        assert_eq!(
            limits.admit_with_reason(1, false).err(),
            Some(AdmissionDenial::FixedTokens),
            "the park level is the admission ceiling"
        );
        let parked = snapshot();
        assert_eq!(
            (parked.limit, parked.used, parked.remaining),
            (1_000, 900, 0)
        );
        let reset = parked.reset_in_ms.expect("a used window reports its reset");
        assert!(
            (1..=86_400_000).contains(&reset),
            "reset_in_ms should sit inside the fixed window, got {reset}"
        );
    }

    /// The admin quota view must report a window's ceiling, live spend,
    /// remaining headroom and, once used, when it resets; an unused window
    /// has no reset. This is the value the operator surface serializes.
    #[tokio::test(start_paused = true)]
    async fn window_snapshot_reports_limit_used_remaining_and_reset() {
        let spec = QuotaSpec {
            rpm: Some(2),
            ..QuotaSpec::default()
        };
        let limits = Arc::new(DeploymentLimits::new(spec));
        let rpm_snapshot = |now| {
            limits
                .window_snapshots(now)
                .into_iter()
                .find(|window| window.unit == "requests" && window.span_secs == 60)
                .expect("requests-per-minute window")
        };

        let fresh = rpm_snapshot(Instant::now());
        assert_eq!((fresh.limit, fresh.used, fresh.remaining), (2, 0, 2));
        assert_eq!(fresh.reset_in_ms, None, "an unused window has no reset");

        let permit = limits
            .admit_with_reason(0, false)
            .expect("the first request fits");
        let used = rpm_snapshot(Instant::now());
        assert_eq!((used.limit, used.used, used.remaining), (2, 1, 1));
        let reset = used.reset_in_ms.expect("a used window reports its reset");
        assert!(
            (1..=60_000).contains(&reset),
            "reset_in_ms should sit inside the minute window, got {reset}"
        );

        // The charge leaves the sliding window after one span: the view is
        // full again and reports no pending reset.
        drop(permit);
        tokio::time::advance(Duration::from_secs(61)).await;
        let expired = rpm_snapshot(Instant::now());
        assert_eq!((expired.limit, expired.used, expired.remaining), (2, 0, 2));
        assert_eq!(expired.reset_in_ms, None);
    }
}
