//! One request's route: resolve the model, pick the candidates, then drive
//! each through the attempt state machine in `machine.rs` until one responds.
//!
//! `route` is the workflow and reads top to bottom. Every effect the state
//! machine emits is run by one step function that takes its inputs and
//! returns the `Event` the machine gets next; nothing here advances the
//! machine any other way. Mutable state lives in two structs: `RouteState`
//! for what one request accumulates across candidates, `Attempt` for one.

use bytes::Bytes;

use super::{
    cache_seed_for_request, cool_credential, cool_deployment, deny_reason, draining_before_expiry,
    effective_priority, epoch_nanos, fits_context, fits_output, hold_permit, index,
    materialize_attempt_request, rate_limited, skip_reason_log_key, Binding, Executor, RouteTrace,
    RoutedResponse, FREE_5XX_PARK_AFTER, FREE_MODEL_MISSING_PARK_AFTER,
};
use crate::limits::{AdmissionDenial, CreditLedger, Permit};
use crate::machine::{Built, Effect, Event, Outcome, State};
use crate::request_log;
use crate::stats::SkipReason;
use crate::BuiltRequest;
use crate::GatewayError;
use crate::SentSecrets;
use llmux_types::{
    AuthError, Billing, BuildError, ContextOverflow, Deployment, DeploymentIdx, ErrorKind,
    GatewayRequest, GatewayResponse, ParkReason, SpooledBody, Support, TrackerError, UpstreamError,
};
use std::{
    collections::HashSet,
    ops::Range,
    sync::{atomic::Ordering, Arc},
    time::SystemTime,
};
use tokio::time::{timeout_at, Instant};

/// What one request accumulates across candidates.
struct RouteState {
    machine: State,
    /// Account scopes whose credit pool refused this request.
    credit_blocked: HashSet<String>,
    /// Credit denials seen this request, by ledger. They decide the honest
    /// Retry-After when every candidate is refused for credit.
    credit_denied: Vec<Arc<CreditLedger>>,
    /// Credit-backed routes limited by their upstream this request, by
    /// ledger. The limit is the upstream's cooldown, not a credit denial:
    /// the route itself stays a recovery instant for the hint.
    credit_limited: Vec<Arc<CreditLedger>>,
    /// Cooldown a non-fallback paid leg's quota error left, so later paid
    /// and fallback legs stay blocked behind it.
    terminal_quota_until: Option<Instant>,
    last_transient: Option<UpstreamError>,
    /// Secret values this request's legs were sent with: credential and
    /// static sensitive headers alike.
    sent_secrets: Vec<String>,
    incompatible: Vec<usize>,
    unavailable: bool,
}

impl RouteState {
    fn new(max_attempts: u32) -> Self {
        Self {
            machine: State::new(max_attempts),
            credit_blocked: HashSet::new(),
            credit_denied: Vec::new(),
            credit_limited: Vec::new(),
            terminal_quota_until: None,
            last_transient: None,
            sent_secrets: Vec::new(),
            incompatible: Vec::new(),
            unavailable: false,
        }
    }

    /// The machine refused for credit: block the scope and remember the
    /// ledger for the Retry-After hint.
    fn credit_denied(&mut self, dep: &Deployment, binding: &Binding) {
        self.credit_blocked.insert(Executor::credit_scope(dep));
        self.credit_denied.extend(binding.credit.clone());
    }

    /// The machine saw an upstream limit on a credit-backed route: block the
    /// scope, and remember the ledger as limited, not denied.
    fn credit_limited(&mut self, dep: &Deployment, binding: &Binding) {
        self.credit_blocked.insert(Executor::credit_scope(dep));
        self.credit_limited.extend(binding.credit.clone());
    }
}

/// Everything fixed for the duration of one request.
struct Plan<'a> {
    model_idx: usize,
    req: &'a GatewayRequest,
    replay: Option<&'a Arc<SpooledBody>>,
    billed_allowed: bool,
    /// Input plus requested output tokens, for context and admission checks.
    needed: u64,
    /// Whether the request is long enough that any candidate's context limit
    /// can reject it.
    check_context: bool,
    deadline: Instant,
}

impl Plan<'_> {
    fn fits(&self, dep: &Deployment) -> bool {
        !self.check_context || fits_context(dep, self.needed)
    }

    fn output_fits(&self, dep: &Deployment) -> bool {
        fits_output(dep, self.req.stream, self.req.max_output_tokens)
    }

    /// Whether this request may use the leg's billing. A billed leg opens
    /// only through the key's billed exception; free-only traffic sees a
    /// leg whose billing class passes the free gate, and never one marked
    /// as drawing on a prepaid balance. A restricted OpenCode free route is
    /// never free supply, whatever its marker says.
    fn billing_eligible(&self, dep: &Deployment) -> bool {
        !llmux_config::is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
            && ((dep.billing.spends_money() && self.billed_allowed)
                || if self.req.free_only {
                    llmux_types::free_only_eligible(
                        dep.billing,
                        dep.balance_consuming,
                        self.req.owned_subscription,
                    )
                } else {
                    dep.billing.eligible(false, self.req.owned_subscription)
                })
    }

    /// Cooldown a non-fallback leg's quota error left on its credential or leg.
    fn terminal_quota_cooldown(&self, binding: &Binding, now: Instant) -> Option<Instant> {
        if binding.adapter.fallback_on_quota_exhausted() {
            return None;
        }
        let credential = binding.limits.quota_cooldown_until(now);
        if binding.adapter.supports(self.req.format) == Support::No {
            return credential;
        }
        credential.max(
            binding
                .resetless_402
                .as_ref()
                .and_then(|quota| quota.cooldown_until(now)),
        )
    }
}

/// Why a candidate was skipped: the stats counter and the request-log key.
#[derive(Clone, Copy)]
struct Skip {
    reason: Option<SkipReason>,
    log_key: &'static str,
}

impl Skip {
    /// An admission refusal the machine has not attributed yet.
    const ADMISSION: Self = Self {
        reason: None,
        log_key: "admission_limited",
    };

    fn new(reason: SkipReason) -> Self {
        Self {
            reason: Some(reason),
            log_key: skip_reason_log_key(reason),
        }
    }

    fn set(&mut self, reason: SkipReason) {
        *self = Self::new(reason);
    }
}

/// One candidate's try: the state the machine's effects share.
struct Attempt<'a> {
    idx: usize,
    dep: &'a Deployment,
    binding: &'a Binding,
    support: Support,
    skip: Skip,
    permit: Option<Permit>,
    /// The build result, kept until the send so a late failure can be told
    /// apart from a request the gateway could not build at all.
    built: Option<Result<Result<BuiltRequest, BuildError>, tokio::time::error::Elapsed>>,
    attempt_request: Option<GatewayRequest>,
    /// The secrets the request was sent with: the credential it was built
    /// with and the sensitive header values the adapter put on the wire.
    /// Kept so the request log masks an error body with the secrets that
    /// were actually on the wire, even if the credential expires or rotates
    /// before the answer is summarised.
    sent: SentSecrets,
    attempt_deadline: Instant,
    result: Result<GatewayResponse, GatewayError>,
    /// When this leg's free offer ends, config or leg state row (see
    /// `Executor::leg_expiry`); an expired leg never retries.
    expiry: Option<SystemTime>,
}

/// Why a candidate ended. `Next` lets the route move on; the other two
/// end the whole loop.
enum Flow {
    Next,
    StopGroups,
    Return(Result<RoutedResponse, GatewayError>),
}

/// What a step returns: the next event, or a request-level error the
/// machine has no effect for.
type Step = Result<Event, GatewayError>;
impl Executor {
    /// Resolves the requested model: by exact name, else the catch-all
    /// unless the name is excluded by pattern.
    fn resolve_model(&self, req: &GatewayRequest) -> Result<usize, GatewayError> {
        let index = self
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
        if self.cfg.has_only_restricted_opencode_free_routes(index) {
            return Err(GatewayError::UnknownModel);
        }
        Ok(index)
    }

    fn candidate_allowed_by_opencode_policy(&self, model_idx: usize, idx: DeploymentIdx) -> bool {
        let dep = &self.cfg.deployments[index(idx)];
        !llmux_config::is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
            && !(self.orders[model_idx].has_restricted_free_route
                && dep.fallback
                && dep.billing == Billing::Billed)
    }

    /// The context limit to report when the request is too long for every
    /// leg that could otherwise serve it; `None` when any leg fits.
    fn context_limit(&self, model_idx: usize, plan: &Plan<'_>, middle_out: bool) -> Option<u32> {
        if !plan.check_context {
            return None;
        }
        let mut limit = None;
        let now = Instant::now();
        for idx in self.cfg.deployment_candidates(model_idx) {
            if !self.candidate_allowed_by_opencode_policy(model_idx, idx) {
                continue;
            }
            let dep = &self.cfg.deployments[index(idx)];
            let binding = &self.bindings[index(idx)];
            // Legs routing can never use for this request do not define
            // its context limit: a parked leg, a billed leg under free-only,
            // or a restricted route or its blocked billed fallback.
            if binding.closed()
                || binding
                    .parked_until(SystemTime::now(), plan.req.probe)
                    .is_some()
                || (middle_out && binding.quota_402_parked(now))
                || !plan.billing_eligible(dep)
                || binding.limits.not_provisioned()
                || binding.adapter.supports(plan.req.format) == Support::No
                || self
                    .leg_expiry(dep)
                    .is_some_and(|end| SystemTime::now() >= end)
                || self.unqualified_free_account(plan, dep, index(idx))
                || credit_needs_operator_input(binding)
            {
                continue;
            }
            if plan.fits(dep) {
                return None;
            }
            limit = limit.max(dep.max_context);
        }
        limit
    }

    /// Records, for the dashboard, why each leg of an over-long request
    /// could not take it.
    fn record_context_skips(&self, model_idx: usize, plan: &Plan<'_>) {
        let now = Instant::now();
        for idx in self.cfg.deployment_candidates(model_idx) {
            if !self.candidate_allowed_by_opencode_policy(model_idx, idx) {
                continue;
            }
            let binding = &self.bindings[index(idx)];
            let dep = &self.cfg.deployments[index(idx)];
            let support = binding.adapter.supports(plan.req.format);
            if let Some(reason) = binding
                .skip_reason(
                    support,
                    plan.fits(dep),
                    plan.output_fits(dep),
                    self.leg_expiry(dep),
                    plan.req.probe,
                )
                .or_else(|| {
                    binding
                        .quota_402_parked(now)
                        .then_some(SkipReason::Quota402Parked)
                })
            {
                binding.record_skip(reason);
            }
        }
    }

    /// The candidates to try and the priority groups they fall in. Only
    /// requests that can see a reordered leg pay for the ordering.
    fn candidate_order(
        &self,
        model_idx: usize,
        plan: &Plan<'_>,
    ) -> (Vec<DeploymentIdx>, Vec<Range<usize>>) {
        let model = &self.cfg.models[model_idx];
        let order = &self.orders[model_idx];
        // A leg whose quota dies at a deadline promotes itself until then:
        // `priority_boost_until` reprioritizes per request, so regrouping is
        // recomputed only for models that carry one.
        let upgrade_deployments = self
            .cfg
            .model_upgrade_deployments
            .get(&model_idx)
            .map(|deployments| &deployments[..])
            .unwrap_or(&[]);
        let has_configured_upgrades = !upgrade_deployments.is_empty();
        let now = SystemTime::now();
        let boosted = self
            .cfg
            .deployment_candidates(model_idx)
            .filter(|idx| self.candidate_allowed_by_opencode_policy(model_idx, *idx))
            .any(|idx| {
                let dep = &self.cfg.deployments[index(idx)];
                dep.priority_boost_until.is_some() || draining_before_expiry(dep, now)
            });
        // A probe is for the leg buyers cannot reach, and the day's order can
        // put a healthy sibling ahead of it: the probe then succeeds on the
        // sibling and no run produces the success the quarantine needs. So a
        // probe orders itself by the quarantine, even when nothing else
        // reorders.
        let probe_quarantined = plan.req.probe
            && self
                .cfg
                .deployment_candidates(model_idx)
                .any(|idx| quarantine_in_force(&self.bindings[index(idx)], now));
        let (deployments, groups): (Vec<DeploymentIdx>, Vec<Range<usize>>) = if boosted
            || plan.billed_allowed
            || has_configured_upgrades
            || probe_quarantined
            || (plan.req.free_only && order.has_unknown_free)
        {
            let mut legs: Vec<DeploymentIdx> = model
                .deployments
                .iter()
                .copied()
                .filter(|idx| self.candidate_allowed_by_opencode_policy(model_idx, *idx))
                .collect();
            legs.extend(
                upgrade_deployments
                    .iter()
                    .copied()
                    .filter(|idx| self.candidate_allowed_by_opencode_policy(model_idx, *idx)),
            );
            let exact: &[DeploymentIdx] = self
                .cfg
                .exact_first_matching_deployments
                .get(&model_idx)
                .map(|deployments| &deployments[..])
                .unwrap_or(&model.deployments);
            let rank = |idx: DeploymentIdx| {
                let dep = &self.cfg.deployments[index(idx)];
                // A leg whose offer lapses within a day is drained first:
                // an allowance that expires unused is wasted. It never
                // reaches a class it could not serve (a closed or expired
                // leg is filtered before this ordering). `false` sorts
                // first, so a draining leg's key carries `!draining`.
                // Inside the window, draining candidates of the same
                // class go by nearest effective expiry before priority:
                // the allowance that lapses soonest is used first.
                let draining = draining_before_expiry(dep, now);
                let draining_expiry = if draining {
                    llmux_types::effective_expiry(dep)
                } else {
                    None
                };
                // Only a probe reorders a quarantined leg to the front; a
                // buyer request never reaches it anyway. The rank tuple's
                // fields are "false is better", so the leg that should lead
                // carries `!quarantined`: a self-true flag would sort last.
                let quarantined =
                    plan.req.probe && quarantine_in_force(&self.bindings[index(idx)], now);
                // A free leg without a stated allowance remains visible, but
                // ranks behind supply whose free allowance is known.
                let unknown_free = plan.req.free_only
                    && dep.billing == Billing::Free
                    && !llmux_config::is_restricted_opencode_free_route(
                        &dep.provider,
                        dep.billing,
                        &dep.base_url,
                    )
                    && !self.free_allowance_known(idx, now);
                // An ordinary upgrade pair ranks the four candidate classes
                // as free exact, free upgrade, billed exact, billed upgrade.
                // An explicitly configured approved-shape exception instead
                // keeps every exact candidate ahead of upgrade supply, with
                // the same free/owned/billed order inside each exactness.
                // Draining orders only candidates of the same exactness and
                // eligibility: an upgrade leg that lapses within a day
                // still waits behind a usable same-version leg.
                // Without an upgrade pair the previous ordering is kept
                // exactly: billed is the free-only `billed_allow`
                // exception and the exact flag is constant.
                if has_configured_upgrades {
                    if self.cfg.exact_first_upgrade_requests.contains(&model_idx) {
                        (
                            !quarantined,
                            !exact.contains(&idx),
                            false,
                            !draining,
                            draining_expiry,
                            dep.billing != Billing::Free,
                            dep.billing == Billing::Billed,
                            unknown_free,
                            effective_priority(dep, now),
                        )
                    } else {
                        (
                            !quarantined,
                            dep.billing != Billing::Free,
                            !exact.contains(&idx),
                            !draining,
                            draining_expiry,
                            false,
                            dep.billing == Billing::Billed,
                            unknown_free,
                            effective_priority(dep, now),
                        )
                    }
                } else {
                    let billed = plan.billed_allowed && dep.billing == Billing::Billed;
                    (
                        !quarantined,
                        false,
                        false,
                        !draining,
                        draining_expiry,
                        billed,
                        billed,
                        unknown_free,
                        effective_priority(dep, now),
                    )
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
            (legs, groups)
        } else {
            (order.routable_deployments.to_vec(), order.groups.to_vec())
        };
        (deployments, groups)
    }
}

/// A candidate the route rejects before the machine sees it, with the
/// request-log key to record.
struct Prefiltered(&'static str);

/// Whether this leg's quarantine is in force: a repeated automatic
/// missing-model park, which only a real success ends. It reads the
/// quarantine's own slot, so no other park's deadline stands in for it.
fn quarantine_in_force(binding: &Binding, now: SystemTime) -> bool {
    binding.quarantine_parked_until.load(Ordering::Relaxed) > epoch_nanos(now)
}

/// The request-log key for a leg a free-only request may not use for
/// billing: a leg the provider's meter prices although it is marked free
/// draws on a prepaid balance, which is money, so it gets its own name.
/// Every other billing refusal keeps the existing `free_only_billed`.
pub(crate) fn free_only_skip_key(dep: &Deployment) -> &'static str {
    if dep.balance_consuming && !dep.billing.spends_money() {
        "free_only_balance_consuming"
    } else {
        "free_only_billed"
    }
}

impl Executor {
    /// Why a name the server would not route has no leg a free-only request
    /// could use. One reason per candidate, in the same vocabulary as the
    /// route's prefilter and the config's structural check, so statistics
    /// can tell a structural free-only refusal from an unknown model.
    /// `None` for a name the config does not know: no candidate exists to
    /// explain, so the two cases stay apart.
    pub(crate) fn refusal_selection(
        &self,
        req: &GatewayRequest,
    ) -> Option<request_log::CandidateSelection> {
        // The server's pre-routing check admits only `model_names`, and the
        // catch-all is never a lookup name, so an unknown name must not
        // borrow the catch-all's supply here either.
        let model_idx = *self.cfg.model_names.get(req.model.as_ref())?;
        let mut skip_reasons: std::collections::BTreeMap<&'static str, u64> =
            std::collections::BTreeMap::new();
        let mut total = 0usize;
        for idx in self.cfg.deployment_candidates(model_idx) {
            total += 1;
            let dep = &self.cfg.deployments[index(idx)];
            let eligible = if req.free_only {
                llmux_types::free_only_eligible(
                    dep.billing,
                    dep.balance_consuming,
                    req.owned_subscription,
                )
            } else {
                dep.billing.eligible(false, req.owned_subscription)
            };
            let reason = if !eligible {
                free_only_skip_key(dep)
            } else if dep.fallback {
                "fallback_leg"
            } else if self.cfg.credential_disabled.contains(&dep.credential)
                && !self.credential_admin_enabled(&dep.credential)
            {
                "disabled"
            } else if llmux_types::effective_expiry(dep).is_some_and(|end| SystemTime::now() >= end)
            {
                "expired"
            } else if !self.free_account_qualifies(idx) {
                "free_account_unqualified"
            } else {
                // The config offered this leg and the server still refused the
                // name, so a config/server disagreement stays visible in the
                // record instead of vanishing from the counts.
                "not_offered"
            };
            *skip_reasons.entry(reason).or_insert(0) += 1;
        }
        Some(request_log::CandidateSelection {
            total,
            considered: 0,
            max_attempts: self.cfg.routing.max_attempts,
            free_only: req.free_only,
            retry_after_ms: None,
            skip_reasons,
        })
    }
}

impl Executor {
    pub(super) async fn route(
        &self,
        req: GatewayRequest,
        replay: Option<Arc<SpooledBody>>,
        billed_allowed: bool,
        trace: &mut RouteTrace,
    ) -> Result<RoutedResponse, GatewayError> {
        let model_idx = self.resolve_model(&req)?;
        let model = &self.cfg.models[model_idx];
        if req.stream && !model.capabilities.stream {
            return Err(GatewayError::UnsupportedStream);
        }
        let order = &self.orders[model_idx];
        let needed =
            u64::from(req.est_input_tokens) + u64::from(req.max_output_tokens.unwrap_or(0));
        let check_context = needed > u64::from(order.min_context);
        let plan = Plan {
            model_idx,
            req: &req,
            replay: replay.as_ref(),
            billed_allowed,
            needed,
            check_context,
            deadline: Instant::now() + self.cfg.server.request_timeout,
        };
        let middle_out =
            req.context_overflow.unwrap_or(model.context_overflow) == ContextOverflow::MiddleOut;
        if let Some(limit) = self.context_limit(model_idx, &plan, middle_out) {
            if self.cfg.server.dashboard_key.is_some() {
                self.record_context_skips(model_idx, &plan);
            }
            return Err(GatewayError::ContextLengthExceeded {
                limit,
                prompt_tokens: req.est_input_tokens,
                max_output_tokens: req.max_output_tokens,
                middle_out,
            });
        }
        let (deployments, groups) = self.candidate_order(model_idx, &plan);
        trace.candidates_total = Some(deployments.len());
        let sequence = if groups.iter().any(|group| group.len() > 1) {
            cache_seed_for_request(&req, replay.as_ref(), plan.deadline)
                .await?
                .unwrap_or_else(|| order.next.fetch_add(1, Ordering::Relaxed))
        } else {
            0
        };
        let mut state = RouteState::new(self.cfg.routing.max_attempts as u32);
        'groups: for group in &groups {
            let shift = sequence % group.len();
            let (before, after) = deployments[group.clone()].split_at(shift);
            for &idx in after.iter().chain(before) {
                let idx = index(idx);
                trace.candidates_considered += 1;
                if let Some(prefiltered) = self.prefilter(idx, &plan, &mut state) {
                    trace.record_candidate_skip(prefiltered.0);
                    continue;
                }
                match self.run_candidate(idx, &plan, &mut state, trace).await? {
                    Flow::Next => {}
                    Flow::StopGroups => break 'groups,
                    Flow::Return(result) => return result,
                }
            }
        }
        self.exhausted(&plan, &mut state, trace)
    }

    /// Why the route skips a candidate before the attempt machine sees it:
    /// an isolated credit scope, a leg the key may not use, or a paid leg
    /// behind another leg's terminal quota cooldown. Also keeps the
    /// cooldown current for every candidate it sees.
    fn prefilter(
        &self,
        idx: usize,
        plan: &Plan<'_>,
        state: &mut RouteState,
    ) -> Option<Prefiltered> {
        let dep = &self.cfg.deployments[idx];
        let binding = &self.bindings[idx];
        let now = Instant::now();
        state.terminal_quota_until = state
            .terminal_quota_until
            .max(plan.terminal_quota_cooldown(binding, now));
        if binding.credit.is_some() && state.credit_blocked.contains(&Self::credit_scope(dep)) {
            state.unavailable = true;
            return Some(Prefiltered("credit_pool_isolated"));
        }
        if llmux_config::is_restricted_opencode_free_route(
            &dep.provider,
            dep.billing,
            &dep.base_url,
        ) {
            return Some(Prefiltered("free_provider_restricted"));
        }
        // Skipping a leg for billing is not dead evidence: only an
        // upstream's own model-not-found counts.
        if !plan.billing_eligible(dep) {
            return Some(Prefiltered(free_only_skip_key(dep)));
        }
        // An unconfirmed or refused account requirement is not an unknown
        // allowance: the account has no confirmed free offer at all, so the
        // leg is hidden rather than kept as unknown-allowance supply.
        if self.unqualified_free_account(plan, dep, idx) {
            return Some(Prefiltered("free_account_unqualified"));
        }
        if state.terminal_quota_until.is_some() && blocked_by_terminal_quota(dep) {
            return Some(Prefiltered("terminal_quota_billed"));
        }
        None
    }

    /// Whether free-only traffic cannot use this leg because its ledger
    /// does not confirm the account's offer. Unlike an unknown allowance,
    /// which main ranks as last-resort free supply, an unqualified account
    /// is no free supply until the operator confirms it.
    fn unqualified_free_account(&self, plan: &Plan<'_>, dep: &Deployment, idx: usize) -> bool {
        plan.req.free_only
            && dep.billing == Billing::Free
            && !self.free_account_qualifies(DeploymentIdx(idx as u32))
    }

    /// Drives one candidate through the machine until it is skipped, lands
    /// an outcome, or responds. `?` is only for the request-level errors
    /// the machine has no effect for: a timeout while reading the body, a
    /// refresh that ran out of time, an unbuildable request.
    async fn run_candidate(
        &self,
        idx: usize,
        plan: &Plan<'_>,
        state: &mut RouteState,
        trace: &mut RouteTrace,
    ) -> Result<Flow, GatewayError> {
        let dep = &self.cfg.deployments[idx];
        let binding = &self.bindings[idx];
        let support = binding.adapter.supports(plan.req.format);
        let (mut event, skip) = self.select_event(dep, binding, support, plan);
        state.machine.select();
        let mut attempt = Attempt {
            idx,
            dep,
            binding,
            support,
            skip,
            permit: None,
            built: None,
            attempt_request: None,
            sent: SentSecrets::default(),
            attempt_deadline: plan.deadline,
            result: Err(GatewayError::Internal),
            expiry: self.leg_expiry(dep),
        };
        loop {
            event = match state.machine.step(event) {
                Effect::StopGroups => return Ok(Flow::StopGroups),
                Effect::Skip {
                    unavailable: cooling,
                } => {
                    Self::record_skip(&attempt, cooling, state, trace);
                    return Ok(Flow::Next);
                }
                Effect::FailTimeout => return Err(GatewayError::Client(UpstreamError::Timeout)),
                Effect::Incompatible => {
                    binding.record_skip(SkipReason::UnsupportedConversion);
                    trace.record_candidate_skip("unsupported_conversion");
                    state.incompatible.push(idx);
                    return Ok(Flow::Next);
                }
                Effect::Admit => self.admit_step(plan, state, &mut attempt).await?,
                Effect::Build => self.build_step(plan, &mut attempt).await?,
                Effect::Gate => Self::gate_step(state, &mut attempt, plan.needed, plan.req.probe),
                Effect::Send => self.send_step(plan, state, &mut attempt, trace).await,
                Effect::Refresh => self.refresh_step(plan, state, &mut attempt).await?,
                Effect::Respond => {
                    // A success ends the leg's run of 5xx. It never reaches
                    // `apply_step`, where every other outcome is counted or
                    // reset, so it is reset here.
                    attempt.binding.consecutive_5xx.store(0, Ordering::Relaxed);
                    // A success likewise ends a run of missing-model
                    // refusals: the leg served the request, so it is alive.
                    attempt
                        .binding
                        .consecutive_model_missing
                        .store(0, Ordering::Relaxed);
                    // A real success is the only thing that ends a quarantine,
                    // and the only thing that ends the automatic park history
                    // a restart would read as "no success since".
                    self.release_quarantine(attempt.dep, attempt.binding);
                    // A success also proves the credential's key works: the
                    // auth history an earlier park left is stale, and a
                    // refusal after this instant must start a first window
                    // instead of renewing one. Only a key with a timed row
                    // pays for the write.
                    if !attempt.dep.credential.is_empty() {
                        self.record_auth_recovery_if_historic(
                            attempt.dep.id.as_ref(),
                            attempt.dep.credential.as_ref(),
                        );
                    }
                    // A catch-all response counts for the requested name.
                    if self.cfg.catch_all == Some(plan.model_idx) {
                        if let Some(stats) = &self.catch_all_stats {
                            stats.lock().unwrap().record(&plan.req.model);
                        }
                    }
                    return Ok(Flow::Return(Self::respond(state, &mut attempt)));
                }
                Effect::Abort => {
                    // A fatal upstream answer (an HTTP 400 the classifier
                    // calls `BadRequest`, a context-length refusal) ends the
                    // request here instead of reaching `apply_step`, where
                    // every other outcome is counted or reset. It is still an
                    // answered attempt, so it breaks a run of missing-model
                    // refusals: without this reset two 404s, a fatal answer
                    // and one more 404 would park the leg although the
                    // refusals were never consecutive. A request the leg
                    // never received — the build failed locally and nothing
                    // was sent — proves nothing about the model, so it leaves
                    // the run alone.
                    if matches!(&attempt.result, Err(GatewayError::Client(_))) {
                        binding
                            .consecutive_model_missing
                            .store(0, Ordering::Relaxed);
                    }
                    // A request-level refusal can still carry an account
                    // warning on an owned subscription.
                    if let Some(trip) = &binding.trip {
                        self.account_signal(trip, binding, dep, Outcome::Fatal, &attempt.result);
                    }
                    return Ok(Flow::Return(
                        attempt
                            .result
                            .map(|_| unreachable!("abort follows an error")),
                    ));
                }
                Effect::Apply {
                    outcome,
                    stop_groups,
                } => {
                    self.apply_step(plan, state, &mut attempt, outcome, trace);
                    return Ok(if stop_groups {
                        Flow::StopGroups
                    } else {
                        Flow::Next
                    });
                }
            };
        }
    }

    /// The machine's first event for a candidate, and the skip to record
    /// when it is refused.
    fn select_event(
        &self,
        dep: &Deployment,
        binding: &Binding,
        support: Support,
        plan: &Plan<'_>,
    ) -> (Event, Skip) {
        let now = Instant::now();
        if let Some(reason) = binding.skip_reason(
            support,
            plan.fits(dep),
            plan.output_fits(dep),
            self.leg_expiry(dep),
            plan.req.probe,
        ) {
            return (Event::Ineligible, Skip::new(reason));
        }
        if support != Support::Convert {
            if let Some(reason) = binding.cooldown_skip(now) {
                return (Event::Cooling, Skip::new(reason));
            }
            if self.devin_upstream_missing(dep) {
                return (Event::Cooling, Skip::new(SkipReason::UpstreamUnavailable));
            }
        }
        if now >= plan.deadline {
            return (Event::DeadlinePassed, Skip::ADMISSION);
        }
        (Event::Eligible, Skip::ADMISSION)
    }

    /// Records a skipped candidate and whether it leaves the request valid.
    fn record_skip(
        attempt: &Attempt<'_>,
        cooling: bool,
        state: &mut RouteState,
        trace: &mut RouteTrace,
    ) {
        if let Some(reason) = attempt.skip.reason {
            attempt.binding.record_skip(reason);
        }
        trace.record_candidate_skip(attempt.skip.log_key);
        // An ineligible candidate that is closed, parked or expired is
        // unavailable, not evidence that the request itself is invalid.
        if cooling
            || matches!(
                attempt.skip.reason,
                Some(
                    SkipReason::Disabled
                        | SkipReason::BudgetParked
                        | SkipReason::NotProvisioned
                        | SkipReason::Expired
                )
            )
        {
            state.unavailable = true;
        }
        // A cooling candidate says nothing about the request: it was not
        // asked. A transient that was never answered (a timeout, a 429 on
        // another leg) is dropped, since the cooling is the fresher fact;
        // a provider refusal is an answer the request did receive, and the
        // reliability spec promises the last refusal's status and body.
        if cooling
            && !matches!(
                state.last_transient,
                Some(UpstreamError::ProviderRejected { .. })
            )
        {
            state.last_transient = None;
        }
    }
}

/// Paid and fallback legs stay behind a terminal quota cooldown; free
/// exact legs do not.
fn blocked_by_terminal_quota(dep: &Deployment) -> bool {
    dep.billing != Billing::Free || dep.fallback
}

/// The effects: one function per `Effect` variant. Each takes what it
/// needs and returns the `Event` the machine gets next.
impl Executor {
    /// `Effect::Admit`: read the body if it was spooled and take a permit.
    /// A converting deployment admits later, after its build.
    async fn admit_step(
        &self,
        plan: &Plan<'_>,
        state: &mut RouteState,
        attempt: &mut Attempt<'_>,
    ) -> Step {
        if plan.replay.is_some() && attempt.attempt_request.is_none() {
            attempt.attempt_request = Some({
                let materialize = materialize_attempt_request(plan.req, plan.replay);
                tokio::pin!(materialize);
                let materialized = tokio::select! {
                    biased;
                    result = &mut materialize => Ok(result),
                    _ = tokio::time::sleep_until(plan.deadline) => Err(()),
                };
                match materialized {
                    Ok(Ok(request)) => request,
                    Ok(Err(error)) => return Err(error),
                    Err(()) => return Err(GatewayError::Client(UpstreamError::Timeout)),
                }
            });
        }
        if attempt.support != Support::Convert {
            Self::admit(state, attempt, plan.needed);
        }
        Ok(Event::Admit {
            permit: attempt.support == Support::Convert || attempt.permit.is_some(),
        })
    }

    /// `Effect::Build`: build the upstream request within the attempt's
    /// deadline; the result is kept until the send so a build failure can
    /// be told from a request that never went out.
    async fn build_step(&self, plan: &Plan<'_>, attempt: &mut Attempt<'_>) -> Step {
        if attempt.attempt_request.is_none() {
            attempt.attempt_request =
                Some(materialize_attempt_request(plan.req, plan.replay).await?);
        }
        let request = attempt.attempt_request.as_ref().expect("attempt request");
        attempt.attempt_deadline = plan.deadline.min(Instant::now() + attempt.dep.timeout);
        let built = timeout_at(
            attempt.attempt_deadline,
            Self::build_request(request, attempt.dep, attempt.binding),
        )
        .await;
        // The credential and sensitive headers the request was built with
        // are the ones on the wire; keep them for the log's redaction.
        if let Ok(Ok(built)) = &built {
            attempt.sent = SentSecrets {
                auth: built.auth.clone(),
                headers: built.sent_secrets.clone(),
            };
        }
        attempt.built = Some(built);
        Ok(Event::Built(match &attempt.built {
            Some(Ok(Err(BuildError::UnsupportedConversion))) => Built::Unsupported,
            // No usable credential material: a request built on it can never
            // reach upstream, so try one refresh instead of aborting the
            // whole request as `internal`. A source that has not signed in
            // yet is only being started, so the machine keeps its one
            // rotation for a later upstream refusal.
            Some(Ok(Err(BuildError::InvalidAuth))) => Built::Auth {
                initializing: attempt
                    .binding
                    .auth
                    .as_ref()
                    .is_some_and(|source| source.awaiting_login()),
            },
            _ => Built::Other,
        }))
    }

    /// `Effect::Gate`: a park or cooldown that landed while the body was
    /// read or the request built recalls the permit; a converting
    /// deployment takes its first permit here.
    fn gate_step(
        state: &mut RouteState,
        attempt: &mut Attempt<'_>,
        needed: u64,
        probe: bool,
    ) -> Event {
        if attempt
            .binding
            .parked_until(SystemTime::now(), probe)
            .is_some()
        {
            // A budget park that landed while the body was read or the
            // request built also recalls the permit: a parked leg is never
            // sent traffic.
            attempt.permit = None;
            attempt.skip.set(SkipReason::BudgetParked);
        } else if let Some(reason) = attempt.binding.cooldown_skip(Instant::now()) {
            // A cooldown that landed during the build recalls even a permit
            // granted before it, so a cooling deployment is never sent
            // traffic.
            attempt.permit = None;
            attempt.skip.set(reason);
        } else if attempt.permit.is_none() {
            // Convert deployments admit here, after a successful
            // conversion build.
            Self::admit(state, attempt, needed);
        }
        Event::Gate {
            permit: attempt.permit.is_some(),
        }
    }

    /// `Effect::Send`: send upstream, record the attempt, and classify the
    /// result for the machine.
    async fn send_step(
        &self,
        plan: &Plan<'_>,
        state: &mut RouteState,
        attempt: &mut Attempt<'_>,
        trace: &mut RouteTrace,
    ) -> Event {
        let built = attempt.built.take().expect("built before send");
        if matches!(
            built,
            Ok(Err(BuildError::InvalidBody
                | BuildError::UnsupportedFormat
                | BuildError::ProviderContractViolation))
        ) {
            attempt.result = Err(GatewayError::InvalidRequest);
            return Event::Result(Outcome::Fatal);
        }
        let attempt_model = attempt.binding.adapter.upstream_model_for_attempt(
            attempt.attempt_request.as_ref().expect("attempt request"),
            attempt.dep,
        );
        trace.upstream_model = Some(attempt_model.clone());
        trace.attempts = state.machine.attempts as _;
        if let Some(prev) = trace.last_attempted.filter(|prev| *prev != attempt.idx) {
            if let Some(stats) = &self.bindings[prev].stats {
                stats.record_handoff();
            }
        }
        trace.last_attempted = Some(attempt.idx);
        let timed_out = Err(GatewayError::Client(UpstreamError::Timeout));
        // A failed or timed-out build sent nothing upstream, so it leaves
        // no leg.
        let sent = matches!(built, Ok(Ok(_)));
        trace.resetless_402_generation = attempt
            .permit
            .as_ref()
            .and_then(Permit::resetless_402_generation);
        attempt.result = match built {
            Ok(Ok(built)) => timeout_at(
                attempt.attempt_deadline,
                self.attempt(
                    attempt.attempt_request.as_ref().expect("attempt request"),
                    attempt.dep,
                    attempt.binding,
                    built,
                    plan.needed,
                    trace,
                ),
            )
            .await
            .unwrap_or(timed_out),
            Ok(Err(build_error)) => {
                trace.build_error = Some(request_log::build_error_kind(&build_error));
                Err(GatewayError::Internal)
            }
            Err(_) => timed_out,
        };
        record_sent_attempt(attempt, trace, sent, &attempt_model);
        if sent {
            state
                .sent_secrets
                .extend(attempt_secrets(attempt).into_iter().map(str::to_owned));
            if let Some((quota, generation)) = attempt
                .binding
                .resetless_402
                .as_ref()
                .zip(trace.resetless_402_generation)
            {
                match &attempt.result {
                    Err(GatewayError::Client(
                        UpstreamError::QuotaExhausted { reset_at: None, .. }
                        | UpstreamError::DeploymentQuotaExhausted { reset_at: None, .. },
                    )) if trace.current_leg_status
                        == Some(http::StatusCode::PAYMENT_REQUIRED.as_u16()) =>
                    {
                        quota.refused(generation, self.cfg.cooldown.default, self.cfg.cooldown.max);
                    }
                    // A committed stream's final result drives the reset.
                    Ok(GatewayResponse::Stream(_)) => {}
                    _ => quota.reset(generation),
                }
            }
        }
        // A leg that answered, even with an error, is the request's own
        // evidence; an earlier transient is no longer the last word.
        state.last_transient = None;
        // A refresh decision is made after the upstream answer arrives,
        // not with the expiry snapshot the attempt had when it was
        // selected: a leg-state reload between those instants must win.
        let live_expiry = self.leg_expiry(attempt.dep);
        attempt.expiry = live_expiry;
        Event::Result(outcome_of(&self.cfg.routing.fallback_on, attempt))
    }

    /// `Effect::Refresh`: refresh the credential. A send-phase refresh
    /// retries a request upstream already saw, so its retry needs a fresh
    /// admission; a build-time refresh happens before anything is sent and
    /// keeps the original unsent admission so the same send is not charged
    /// twice.
    async fn refresh_step(
        &self,
        plan: &Plan<'_>,
        state: &RouteState,
        attempt: &mut Attempt<'_>,
    ) -> Step {
        if !state.machine.refresh_for_build {
            drop(attempt.permit.take());
        }
        // A client-version refusal re-reads the leg's version tracker (a
        // public feed, never a model call); a credential refresh re-reads the
        // key.
        let refreshed = if state.machine.refresh_for_version {
            match attempt.binding.adapter.version_tracker() {
                Some(tracker) => match timeout_at(plan.deadline, tracker.refresh()).await {
                    Ok(Ok(_)) => true,
                    Ok(Err(TrackerError::Unconfigured)) | Ok(Err(TrackerError::Unavailable)) => {
                        false
                    }
                    Err(_) => return Err(GatewayError::Client(UpstreamError::Timeout)),
                },
                None => false,
            }
        } else {
            match attempt.binding.auth.as_ref() {
                Some(source) => match timeout_at(plan.deadline, source.refresh()).await {
                    // The request ran out of time, not the credential: a refresh
                    // cut off here may still finish (Dahl rotation runs detached),
                    // so do not latch the credential disabled.
                    Ok(Err(AuthError::RefreshTimedOut)) | Err(_) => {
                        return Err(GatewayError::Client(UpstreamError::Timeout));
                    }
                    Ok(result) => result.is_ok(),
                },
                None => false,
            }
        };
        Ok(Event::Refreshed(refreshed))
    }

    /// `Effect::Apply`: release the permit, record what the outcome means
    /// for this leg and its credential, and keep the request-level facts
    /// the final error needs.
    fn apply_step(
        &self,
        plan: &Plan<'_>,
        state: &mut RouteState,
        attempt: &mut Attempt<'_>,
        outcome: Outcome,
        trace: &RouteTrace,
    ) {
        drop(attempt.permit.take());
        if attempt.binding.credit.is_some()
            && matches!(
                outcome,
                Outcome::Limited { .. } | Outcome::QuotaExhausted { .. }
            )
        {
            state.credit_limited(attempt.dep, attempt.binding);
        }
        if let Some(trip) = &attempt.binding.trip {
            self.account_signal(trip, attempt.binding, attempt.dep, outcome, &attempt.result);
        }
        let cooldowns = (
            self.cfg.cooldown.default,
            self.cfg.cooldown.max,
            self.cfg.cooldown.quota_max,
        );
        // The outcome owns the result from here: nothing reads it again.
        let result = std::mem::replace(&mut attempt.result, Err(GatewayError::Internal));
        self.count_5xx(attempt.dep, attempt.binding, &result);
        self.count_model_missing(attempt.dep, attempt.binding, &result);
        match (outcome, result) {
            (Outcome::AuthFatal, _) => {
                // An expired deployment must not poison the credential's
                // shared disabled flag.
                if self
                    .leg_expiry(attempt.dep)
                    .is_none_or(|end| SystemTime::now() < end)
                {
                    // A source still waiting for its sign-in to land has not
                    // been refused by the upstream: its legs fail over, and
                    // the next request's refresh can heal it. Parking it would
                    // make it wait out a re-check instead.
                    //
                    // A refused credential is closed by a park recorded in the
                    // leg state file, not by the in-memory flag alone: a
                    // redeploy starts with it still parked, and a re-check ends
                    // the park. A config-disabled credential gets no park.
                    let refused = !attempt
                        .binding
                        .auth
                        .as_ref()
                        .is_some_and(|source| source.awaiting_login());
                    if refused {
                        if attempt.dep.credential.is_empty() {
                            // A nameless leg shares the empty credential id with
                            // every other nameless leg, whatever its upstream:
                            // the park is its own alone, and names no credential.
                            self.park_auth_leg(attempt.dep);
                        } else {
                            self.park_credential_auth(&attempt.dep.credential);
                        }
                    }
                }
                // A credential that cannot be built or refreshed makes the
                // candidate unavailable, not the request invalid.
                state.unavailable = true;
            }
            (_, Err(GatewayError::Client(UpstreamError::RateLimited { retry_after, .. }))) => {
                rate_limited(
                    attempt.dep.billing,
                    &attempt.binding.limits,
                    &attempt.binding.key_peers,
                    retry_after,
                    cooldowns,
                )
            }
            (
                _,
                Err(GatewayError::Client(UpstreamError::DeploymentQuotaExhausted {
                    reset_at, ..
                })),
            ) => cool_deployment(
                &attempt.binding.limits,
                &attempt.binding.observed,
                attempt
                    .binding
                    .adapter
                    .deployment_quota_parks_supply_unit(attempt.dep),
                reset_at,
                self.cfg.cooldown.default,
                self.cfg.cooldown.max,
                self.cfg.cooldown.quota_max,
            ),
            (_, Err(GatewayError::Client(UpstreamError::QuotaExhausted { reset_at, .. }))) => {
                cool_credential(
                    &attempt.binding.limits,
                    &attempt.binding.observed,
                    &attempt.binding.key_peers,
                    reset_at,
                    self.cfg.cooldown.default,
                    self.cfg.cooldown.max,
                    self.cfg.cooldown.quota_max,
                );
                state.terminal_quota_until = state
                    .terminal_quota_until
                    .max(plan.terminal_quota_cooldown(attempt.binding, Instant::now()));
            }
            (
                _,
                Err(GatewayError::Client(UpstreamError::BalanceSpent {
                    subscription_only,
                    body,
                })),
            ) => {
                // A 402 whose body carries the free-tier quota metric is a
                // verdict about this model on the key (the free tier does
                // not serve it, or its allowance is used up), not about
                // the key's balance: only the leg that answered parks,
                // for a re-check, and the request moves to the next
                // candidate. The buyer is not refused.
                if llmux_types::free_tier_metric(&body) && !subscription_only {
                    self.park_free_tier_refused(
                        attempt.dep,
                        trace
                            .upstream_model
                            .as_deref()
                            .expect("attempt model before send"),
                    );
                    state.last_transient = Some(UpstreamError::BalanceSpent {
                        subscription_only,
                        body,
                    });
                    return;
                }
                // Any other 402 parks every leg on the credential through
                // the ledger: `balance_402` for a re-check, `subscription_only`
                // for good.
                self.park_balance_spent(&attempt.dep.credential, subscription_only);
                // The leg that answered is also recorded in the runtime
                // leg state file, with its upstream model, so a reader can
                // tell this leg is billed for this account. A
                // subscription-only 402 is a plan problem, not a spent
                // balance: it is not recorded.
                if !subscription_only {
                    // The model of the attempt, not the configured one: a
                    // catch-all deployment names `*`, the adapter resolves it
                    // (`send_step` put that value in the trace).
                    self.record_balance_spent(
                        &attempt.dep.id,
                        trace
                            .upstream_model
                            .as_deref()
                            .expect("attempt model before send"),
                        Some(SystemTime::now() + self.ledger_recheck),
                    );
                }
            }
            (Outcome::NotProvisioned, Err(GatewayError::Client(err))) => {
                // The credential itself works: only this leg is parked,
                // until the config reloads.
                attempt.binding.limits.mark_not_provisioned();
                state.incompatible.push(attempt.idx);
                state.last_transient = Some(err);
            }
            (Outcome::ModelNotFound, Err(GatewayError::Client(err))) => {
                // The provider says this id is gone, not that the request was
                // malformed: the leg is incompatible with the model and the
                // request fails over. A free or included-capacity leg is
                // also parked gone and recorded in the runtime leg state
                // file, because a dead leg must stop being a candidate
                // without an operator noticing a failing route first. The
                // park sits in the slot a catalog relist clears, so a relist
                // that no longer lists the model revives the leg with no
                // restart. A catch-all leg is left alone: only the model the
                // adapter resolved is gone, and the row is keyed by the leg
                // id alone.
                if matches!(attempt.dep.billing, Billing::Free | Billing::Included)
                    && attempt.dep.upstream_model.as_ref() != "*"
                {
                    let model = trace
                        .upstream_model
                        .as_deref()
                        .unwrap_or_else(|| attempt.dep.upstream_model.as_ref());
                    self.record_gone(attempt.dep.id.as_ref(), model);
                }
                state.incompatible.push(attempt.idx);
                state.last_transient = Some(err);
            }
            (_, Err(GatewayError::Client(err))) => state.last_transient = Some(err),
            _ => {}
        }
    }

    /// Count one upstream answer towards the automatic 5xx park of a free
    /// leg. Only a leg billed `free` or `included` is counted: the paid
    /// path keeps its fall back and cooldowns untouched. A success or any
    /// other outcome resets the count. When the count reaches
    /// [`FREE_5XX_PARK_AFTER`] the leg is parked for `free_5xx_park` and
    /// the park is queued for the leg state file, through the writer and
    /// the merge rule the spent-balance row uses, so a shorter automatic
    /// park never replaces a longer one already in the file.
    fn count_5xx(
        &self,
        dep: &Deployment,
        binding: &Binding,
        result: &Result<GatewayResponse, GatewayError>,
    ) {
        let is_5xx = matches!(
            result,
            Err(GatewayError::Client(UpstreamError::Server { status, .. }))
                if status.is_server_error()
        );
        if !matches!(dep.billing, Billing::Free | Billing::Included) || !is_5xx {
            binding.consecutive_5xx.store(0, Ordering::Relaxed);
            return;
        }
        let count = binding.consecutive_5xx.fetch_add(1, Ordering::Relaxed) + 1;
        if count < FREE_5XX_PARK_AFTER {
            return;
        }
        binding.consecutive_5xx.store(0, Ordering::Relaxed);
        let until = SystemTime::now() + self.free_5xx_park;
        // Register the state-file write before publishing the in-memory park.
        // A reload can race this path; it must see the write as pending rather
        // than clear the newly published deadline as an older recovery.
        self.record_5xx_park(dep.id.as_ref(), dep.upstream_model.as_ref(), until);
        self.park_deployment(&dep.id, ParkReason::Server5xx, Some(until));
    }

    /// Count one upstream answer towards the automatic missing-model park of
    /// a free leg. The evidence is a plain HTTP 404 with no
    /// `model_not_found` code, which the classifier files as
    /// `provider_rejected`: the upstream does not know this model, as in the
    /// incident this unit answers, where the gateway answered
    /// `{"status":404,"title":"Not Found","detail":"Function '…': Not found
    /// for account '…'"}` for a listed free model. Only a leg billed `free`
    /// or `included` is counted, and never a catch-all leg: one model the
    /// upstream cannot serve is not proof that a leg serving many models is
    /// dead. A success or any other outcome resets the count. An explicit
    /// `model_not_found` and a 410 keep their permanent `gone` park
    /// (`record_gone`); this counter never touches them. When the count
    /// reaches [`FREE_MODEL_MISSING_PARK_AFTER`] the leg is parked for
    /// `free_model_missing_park` and the park is queued for the leg state
    /// file, through the writer and the merge rule the spent-balance row
    /// uses, so a shorter automatic park never replaces a longer one already
    /// in the file.
    pub(crate) fn count_model_missing(
        &self,
        dep: &Deployment,
        binding: &Binding,
        result: &Result<GatewayResponse, GatewayError>,
    ) {
        let is_missing = matches!(
            result,
            Err(GatewayError::Client(UpstreamError::ProviderRejected { status, .. }))
                if *status == http::StatusCode::NOT_FOUND
        );
        if !matches!(dep.billing, Billing::Free | Billing::Included)
            || dep.upstream_model.as_ref() == "*"
            || !is_missing
        {
            binding
                .consecutive_model_missing
                .store(0, Ordering::Relaxed);
            return;
        }
        let count = binding
            .consecutive_model_missing
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if count < FREE_MODEL_MISSING_PARK_AFTER {
            return;
        }
        binding
            .consecutive_model_missing
            .store(0, Ordering::Relaxed);
        let now = SystemTime::now();
        // A leg whose calls spend the balance keeps the fixed window and is
        // never quarantined. Its model reaches buyers who pay that balance,
        // and they need the window PR #397 gives them; an open end is too
        // much to decide from a class the configuration already flags as a
        // billing mismatch, and the row would never say so.
        if self.automatic_park_repeats(dep, now) && !dep.balance_consuming {
            // The last automatic park of this same model has already run out
            // its window, and no success has removed it since: another timed
            // window would just repeat the cycle that brought the leg here.
            // The leg is quarantined instead, so buyers stop seeing it and
            // probes keep reaching it. One real success releases it.
            self.record_quarantine_park(dep.id.as_ref(), dep.upstream_model.as_ref());
            self.quarantine_deployment(&dep.id);
            return;
        }
        let until = now + self.free_model_missing_park;
        // Register the state-file write before publishing the in-memory park,
        // as the 5xx path does: a reload must see the write as pending rather
        // than clear the newly published deadline as an older recovery.
        self.record_model_missing_park(dep.id.as_ref(), dep.upstream_model.as_ref(), until);
        self.park_deployment(&dep.id, ParkReason::ModelMissing, Some(until));
    }

    /// `Effect::Respond`: a complete response settles the leg's limits; a
    /// stream keeps its permit until the stream ends.
    fn respond(
        state: &RouteState,
        attempt: &mut Attempt<'_>,
    ) -> Result<RoutedResponse, GatewayError> {
        let Ok(response) = std::mem::replace(&mut attempt.result, Err(GatewayError::Internal))
        else {
            unreachable!("respond follows success")
        };
        let complete = matches!(response, GatewayResponse::Complete { .. });
        let settle = (!complete).then(|| attempt.permit.as_ref().and_then(Permit::settle_hook));
        if complete {
            attempt.binding.limits.succeeded();
            let usage = match &response {
                GatewayResponse::Complete { body, .. } => request_log::usage_from_body(body),
                _ => None,
            };
            if let (Some(settle), Some(usage)) =
                (attempt.permit.as_ref().and_then(Permit::settle_hook), usage)
            {
                settle(&usage);
            }
        }
        Ok(RoutedResponse {
            deployment: attempt.dep.id.clone(),
            attempts: state.machine.attempts as _,
            response: match attempt.permit.take() {
                Some(permit) => hold_permit(response, permit),
                None => response,
            },
            settle: settle.flatten(),
        })
    }

    /// Takes a permit. A refusal is the candidate's skip, with its own log
    /// key; a credit refusal also blocks the scope and is remembered by
    /// ledger for the Retry-After hint.
    fn admit(state: &mut RouteState, attempt: &mut Attempt<'_>, needed: u64) {
        match attempt.binding.admit(needed) {
            Ok(permit) => attempt.permit = Some(permit),
            Err(denial) => {
                if denial.is_credit() {
                    state.credit_denied(attempt.dep, attempt.binding);
                }
                attempt.skip = Skip {
                    reason: Some(deny_reason(denial)),
                    log_key: denial.log_key(),
                };
            }
        }
    }
}

/// Missing or stale trusted credit input cannot recover as time passes; only
/// corrected operator input can admit the leg. Such a leg therefore neither
/// lends a retry instant nor widens a free-only request's context limit.
fn credit_needs_operator_input(binding: &Binding) -> bool {
    binding.credit.as_ref().is_some_and(|credit| {
        matches!(
            credit.denial(),
            Some(AdmissionDenial::CreditMissing | AdmissionDenial::CreditStale)
        )
    })
}

/// What a sent attempt's result means to the machine.
fn outcome_of(fallback_on: &[ErrorKind], attempt: &Attempt<'_>) -> Outcome {
    match &attempt.result {
        Ok(_) => Outcome::Success,
        Err(GatewayError::Client(UpstreamError::Auth { refreshable })) => {
            // Expired deployments never retry.
            Outcome::Refreshable {
                can_refresh: attempt.binding.auth.is_some()
                    && *refreshable
                    && attempt.expiry.is_none_or(|end| SystemTime::now() < end),
            }
        }
        Err(GatewayError::Client(UpstreamError::RateLimited { .. })) => Outcome::Limited {
            fallback: fallback_on.contains(&ErrorKind::RateLimited),
        },
        Err(GatewayError::Client(
            UpstreamError::QuotaExhausted { .. }
            | UpstreamError::DeploymentQuotaExhausted { .. }
            | UpstreamError::BalanceSpent { .. },
        )) => Outcome::QuotaExhausted {
            fallback: fallback_on.contains(&ErrorKind::QuotaExhausted)
                && attempt.binding.adapter.fallback_on_quota_exhausted(),
        },
        Err(GatewayError::Client(UpstreamError::ClientVersion)) => {
            // One re-read of the version tracker and one retry with the new
            // value; a refusal that persists parks the leg below.
            Outcome::StaleClientVersion
        }
        Err(GatewayError::Client(UpstreamError::NotProvisioned { .. })) => Outcome::NotProvisioned,
        Err(GatewayError::Client(UpstreamError::ModelNotFound { .. })) => Outcome::ModelNotFound,
        // The deployment refused the request as sent to it. The request
        // is fine, so the leg is left for this request and the next
        // candidate is tried; nothing is parked, since the refusal may be
        // specific to this request's shape.
        Err(GatewayError::Client(UpstreamError::ProviderRejected { .. })) => Outcome::Transient,
        Err(GatewayError::Client(
            UpstreamError::Server { .. }
            | UpstreamError::Timeout
            | UpstreamError::Connect
            | UpstreamError::StreamBroken { .. }
            | UpstreamError::NonSseStream,
        )) => Outcome::Transient,
        Err(_) => Outcome::Fatal,
    }
}

/// Records one upstream send in the stats and the request log.
fn record_sent_attempt(
    attempt: &Attempt<'_>,
    trace: &mut RouteTrace,
    sent: bool,
    attempt_model: &Arc<str>,
) {
    if let Err(GatewayError::Client(error)) = &attempt.result {
        trace.last_upstream_error_kind = Some(request_log::upstream_error_kind(error));
    }
    if let Some(stats) = &attempt.binding.stats {
        stats.record_attempt(attempt.result.as_ref().err());
    }
    if sent {
        trace.legs.push(request_log::AttemptLeg {
            deployment: attempt.dep.id.as_ref().into(),
            provider: attempt.dep.provider.0.as_ref().into(),
            upstream_model: attempt_model.as_ref().into(),
            outcome: attempt
                .result
                .as_ref()
                .map_or_else(request_log::error_kind, |_| "routed"),
            status: trace.current_leg_status,
            error_detail: attempt.result.as_ref().err().and_then(|error| match error {
                GatewayError::Client(error) => request_log::upstream_error_detail(error),
                _ => None,
            }),
            error_summary: attempt.result.as_ref().err().and_then(|error| match error {
                GatewayError::Client(error) => request_log::UpstreamErrorSummary::from_error(
                    error,
                    &attempt_secrets(attempt),
                    trace.current_leg_status,
                ),
                _ => None,
            }),
            upstream_request_id: trace.upstream_request_id.as_deref().map(Into::into),
            provider_error_code: attempt.result.as_ref().err().and_then(|error| match error {
                GatewayError::Client(error) => attempt
                    .binding
                    .adapter
                    .provider_error_code(attempt.dep, error),
                _ => None,
            }),
        });
    }
}

/// The refusal that ends the request, with every secret the request was
/// sent with masked from its body. The body otherwise reaches the gateway's
/// client as the provider wrote it, and a provider that echoes the key it
/// was given would hand that client the credential.
fn mask_refusal(error: UpstreamError, secrets: &[String]) -> UpstreamError {
    let mut body = match &error {
        UpstreamError::ProviderRejected { body, .. }
        | UpstreamError::BadRequest { body, .. }
        | UpstreamError::ModelNotFound { body, .. }
        | UpstreamError::Server { body, .. } => body.clone(),
        _ => return error,
    };
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    if secrets
        .iter()
        .any(|secret| body.as_ref() == secret.as_bytes() || contains(&body, secret))
    {
        // Only the secrets themselves go: the provider's JSON around them
        // stays readable by the gateway's client.
        body = request_log::mask_exact_secrets(&String::from_utf8_lossy(&body), &secrets).into();
    }
    match error {
        UpstreamError::ProviderRejected { status, .. } => {
            UpstreamError::ProviderRejected { status, body }
        }
        UpstreamError::BadRequest { status, .. } => UpstreamError::BadRequest { status, body },
        UpstreamError::ModelNotFound { status, .. } => {
            UpstreamError::ModelNotFound { status, body }
        }
        UpstreamError::Server { status, .. } => UpstreamError::Server { status, body },
        _ => unreachable!("the body was read from a refusal above"),
    }
}

/// Whether the UTF-8 text of `body` contains `secret`.
fn contains(body: &Bytes, secret: &str) -> bool {
    String::from_utf8_lossy(body).contains(secret)
}

/// The secret values of the credential the attempt was sent with, for
/// redaction from the request log. It is the material the request was
/// built with, never a fresh read: a credential that expired or rotated
/// since the send must not let the sent token through unmasked.
fn attempt_secrets<'a>(attempt: &'a Attempt<'_>) -> Vec<&'a str> {
    attempt.sent.secrets()
}

impl Executor {
    /// Every candidate was skipped or failed: the last upstream error, an
    /// invalid-request verdict when nothing was ever sent, or the
    /// exhausted aggregate with the soonest recovery as its hint.
    fn exhausted(
        &self,
        plan: &Plan<'_>,
        state: &mut RouteState,
        trace: &mut RouteTrace,
    ) -> Result<RoutedResponse, GatewayError> {
        if let Some(err) = state.last_transient.take() {
            return Err(GatewayError::Client(mask_refusal(err, &state.sent_secrets)));
        }
        if state.machine.attempts == 0 && !state.unavailable && !state.incompatible.is_empty() {
            return Err(GatewayError::InvalidRequest);
        }
        // The next request can use any compatible deployment, subject to a
        // terminal-quota cooldown that still blocks paid and fallback legs.
        let now = Instant::now();
        let earliest = self
            .recovery_candidates(plan, state)
            .filter_map(|(dep, binding)| self.recovery_instant(plan, dep, binding, state, now))
            .min();
        // The hint is the soonest recovery among the remaining candidates.
        // A spent pool without a reset in its input contributes no instant,
        // so a denial that is the only candidate leaves the header out
        // rather than promising `0`.
        let retry_after = earliest.map(|ready| ready.saturating_duration_since(Instant::now()));
        trace.candidate_retry_after = retry_after;
        Err(GatewayError::AllCandidatesExhausted {
            attempts: state.machine.attempts as _,
            retry_after,
        })
    }

    /// Candidates a later request could use, minus those this request
    /// proved unusable. An unknown-allowance free leg is lower in rank for
    /// free-only traffic but still usable, so it stays a recovery candidate
    /// by the same runtime rules as any other eligible leg. Missing or stale
    /// credit input instead needs corrected operator input, so those legs
    /// stay out even when an ordinary cooldown kept them from admission.
    fn recovery_candidates<'a>(
        &'a self,
        plan: &'a Plan<'_>,
        state: &'a RouteState,
    ) -> impl Iterator<Item = (&'a Deployment, &'a Binding)> + 'a {
        self.cfg
            .deployment_candidates(plan.model_idx)
            .filter(|idx| self.candidate_allowed_by_opencode_policy(plan.model_idx, *idx))
            .map(index)
            .filter(|idx| !state.incompatible.contains(idx))
            .filter(|idx| {
                let dep = &self.cfg.deployments[*idx];
                plan.billing_eligible(dep)
                    && plan.fits(dep)
                    && self
                        .leg_expiry(dep)
                        .is_none_or(|end| SystemTime::now() < end)
                    && !self.devin_upstream_missing(dep)
                    && !self.unqualified_free_account(plan, dep, *idx)
            })
            // A leg kept out by another pool's credit denial on the same
            // account scope cannot serve this request; its own unused credit
            // is not a recovery instant. The route that caused the block is
            // not kept out: a denied one carries the reset the hint must
            // name, and an upstream-limited one carries its cooldown.
            .filter(|idx| {
                let dep = &self.cfg.deployments[*idx];
                let binding = &self.bindings[*idx];
                let blocked_ledger = |ledgers: &[Arc<CreditLedger>]| {
                    ledgers.iter().any(|ledger| {
                        binding
                            .credit
                            .as_ref()
                            .is_some_and(|credit| Arc::ptr_eq(credit, ledger))
                    })
                };
                let isolated = binding.credit.is_some()
                    && state.credit_blocked.contains(&Self::credit_scope(dep))
                    && !blocked_ledger(&state.credit_denied)
                    && !blocked_ledger(&state.credit_limited);
                !isolated
            })
            .map(|idx| (&self.cfg.deployments[idx], &self.bindings[idx]))
            .filter(|(_, binding)| {
                !binding.closed()
                    && !binding.limits.not_provisioned()
                    && binding.adapter.supports(plan.req.format) != Support::No
                    && !credit_needs_operator_input(binding)
            })
    }

    /// When a candidate can take the next request. A credit denial carries
    /// its own honest wait, the pool's reset instant; a pool with no reset
    /// in its input never admits again on its own, so it contributes no
    /// instant (`now` here would tell the client to retry at once).
    fn recovery_instant(
        &self,
        plan: &Plan<'_>,
        dep: &Deployment,
        binding: &Binding,
        state: &RouteState,
        now: Instant,
    ) -> Option<Instant> {
        // A quarantine names no time-based recovery: only a success the
        // health sweep produces reopens the leg, and no client can schedule
        // that. Its untimed park is a far-future instant internally, and
        // handing that to a client as its `Retry-After` would tell it to stop
        // calling the model. A probe is the traffic that may reach the leg,
        // and it carries its own gates.
        if !plan.req.probe && quarantine_in_force(binding, SystemTime::now()) {
            return None;
        }
        // A credit denial carries its own honest wait: the pool's reset
        // instant. A pool with no reset in its input never admits again on
        // its own, so it contributes no instant; `now` here would tell the
        // client to retry at once.
        if state.credit_denied.iter().any(|ledger| {
            binding
                .credit
                .as_ref()
                .is_some_and(|credit| Arc::ptr_eq(credit, ledger))
        }) {
            return binding.credit.as_ref().and_then(|credit| {
                if !matches!(credit.denial(), Some(AdmissionDenial::CreditExhausted)) {
                    return None;
                }
                credit
                    .retry_at()
                    .and_then(|reset| reset.duration_since(SystemTime::now()).ok())
                    .map(|wait| now + wait)
            });
        }
        let ready = binding.available_at(now, plan.needed, plan.req.probe);
        Some(if blocked_by_terminal_quota(dep) {
            ready.max(state.terminal_quota_until.unwrap_or(now))
        } else {
            ready
        })
    }
}
