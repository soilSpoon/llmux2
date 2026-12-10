//! The discovery loop's runtime overlay: what one scan of a provider's
//! catalog does to the leg state file the server re-reads.
//!
//! [`reconcile_with_diff`] is pure. It takes the configured legs that
//! share a provider, the scan's rows and the previous state, and returns
//! the next state plus the diff that explains every change. It never
//! deletes a leg (park-only policy), never probes and never touches the
//! network; whether an adoption candidate is probed is the caller's step.
//!
//! Rows the scan gives no evidence about (a `None` verdict: no key was
//! given) are left exactly as they were.

use super::{ProbeVerdict, ScanRow, NO_FREE_SIGNAL_IN_CATALOG};
use llmux_types::{
    judge_substitution, Billing, LegRow, LegState, LegStateFile, ParkReason, RecoverySignal,
    SubstitutionVerdict,
};
use std::time::{Duration, SystemTime};

/// How long a `balance_402` park lasts before the runtime re-checks the
/// credential (the server's `ledger_recheck_secs` default).
pub const BALANCE_402_RECHECK: Duration = Duration::from_secs(6 * 60 * 60);

/// One configured leg as the overlay sees it: enough to match a scan row
/// and to judge a new free variant, nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredLeg {
    pub id: String,
    pub upstream_model: String,
    pub billing: Billing,
    /// The operator-reviewed free end from the config. It is precedence
    /// input for expiry decisions only; a scan row's provider-stated end is
    /// still stored as the offer evidence.
    pub free_until: Option<SystemTime>,
    /// Whether this scan's probe evidence is about this leg's credential.
    /// Catalog metadata is shared by every account; a probe's 402, denial
    /// or price observation is about the one credential it was sent with.
    pub probe_scope: bool,
    /// Whether verdicts from a shared (public catalog) read apply to this
    /// leg. `probe_scope` additionally admits account-probe evidence.
    pub shared_verdicts: bool,
}

/// One change the scan made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayDiff {
    Parked {
        id: String,
        reason: ParkReason,
    },
    Recovered {
        id: String,
    },
    /// The free offer's end moved; `to = None` means the provider no
    /// longer states one.
    FreeUntil {
        id: String,
        from: Option<SystemTime>,
        to: Option<SystemTime>,
    },
    /// A free id inside the allowed substitution range of a configured
    /// leg: probe it once, then adopt.
    Adopt {
        id: String,
        for_leg: String,
    },
    /// A free id outside the range, or a billed leg now priced at zero:
    /// listed for review, never adopted by the loop.
    Candidate {
        id: String,
        reason: ParkReason,
    },
}

/// Reconcile without a diff.
pub fn reconcile(
    configured: &[ConfiguredLeg],
    scan: &[ScanRow],
    previous: &LegStateFile,
    now: SystemTime,
) -> LegStateFile {
    reconcile_with_diff(configured, scan, previous, now).0
}

/// The next leg state after one scan.
pub fn reconcile_with_diff(
    configured: &[ConfiguredLeg],
    scan: &[ScanRow],
    previous: &LegStateFile,
    now: SystemTime,
) -> (LegStateFile, Vec<OverlayDiff>) {
    reconcile_with_diff_kind(configured, scan, previous, now, false)
}

/// [`reconcile_with_diff`] for a partial scan, such as a promotion page
/// that names only promoted ids. A configured leg missing from such a scan
/// is unknown, not gone: its row stays exactly as it was.
pub fn reconcile_partial_with_diff(
    configured: &[ConfiguredLeg],
    scan: &[ScanRow],
    previous: &LegStateFile,
    now: SystemTime,
) -> (LegStateFile, Vec<OverlayDiff>) {
    reconcile_with_diff_kind(configured, scan, previous, now, true)
}

fn reconcile_with_diff_kind(
    configured: &[ConfiguredLeg],
    scan: &[ScanRow],
    previous: &LegStateFile,
    now: SystemTime,
    partial_scan: bool,
) -> (LegStateFile, Vec<OverlayDiff>) {
    let mut file = previous.clone();
    let mut diff = Vec::new();
    for leg in configured {
        let prior = previous.leg(&leg.id).cloned();
        let matched = leg_scan_row(scan, leg);
        let scoped_row;
        let row = if let Some(row) = matched {
            // `scan_catalog` composes a shared price with account-keyed
            // `balance_402`. For a leg outside `probe_scope`, restore the
            // shared verdict; the public price applies, this account's 402
            // does not.
            if !leg.probe_scope
                && leg.shared_verdicts
                && row.verdict == Some(ProbeVerdict::Billed)
                && row.park_reason == Some(super::ParkReason::Balance402)
            {
                let mut restored = row.clone();
                restored.verdict = Some(ProbeVerdict::Free);
                restored.park_reason = None;
                scoped_row = restored;
                Some(&scoped_row)
            } else {
                Some(row)
            }
        } else {
            None
        };
        if partial_scan && row.is_none() {
            continue;
        }
        let next = decide(leg, row, prior.as_ref(), now, &mut diff, !partial_scan);
        upsert(&mut file, next);
    }
    // Free ids no configured leg uses: adoption candidates or review
    // candidates. Rows for other providers' legs are left alone.
    for row in scan {
        if row.verdict != Some(ProbeVerdict::Free) || row.park_reason.is_some() {
            continue;
        }
        if configured
            .iter()
            .any(|leg| leg_scan_row(scan, leg).is_some_and(|matched| std::ptr::eq(matched, row)))
        {
            continue;
        }
        if let Some(candidate) = candidate_for(row, configured, now, &mut diff) {
            upsert(&mut file, candidate);
        }
    }
    file.leg.sort_by(|a, b| a.id.cmp(&b.id));
    file.leg.dedup_by(|a, b| a.id == b.id);
    (file, diff)
}

/// The park row this scan writes for a leg already in the file: the scan
/// decides the state and the reason, and the merge rule of the runtime
/// writer decides the rest, so the row keeps its upstream model and a
/// longer park already in the file (with the reason that goes with it).
fn parked_over(
    id: &str,
    reason: ParkReason,
    until: Option<SystemTime>,
    prior: &LegRow,
    now: SystemTime,
) -> LegRow {
    let mut file = LegStateFile {
        leg: vec![prior.clone()],
        ..Default::default()
    };
    let mut row = LegRow::parked(id, reason, until, now);
    // The upstream model is a fact about the leg, not about this park.
    row.upstream_model = prior.upstream_model.clone();
    // A park until the recovery signal has no end of its own. Over a park
    // the operator ended, it must not drop that end: the leg stays parked
    // until then, and the reason says why it is parked now. But `gone`
    // and `paid_now` recover only on a recovery signal, so a prior
    // timed park cannot lend them a finite end.
    if row.parked_until.is_none()
        && prior.state == LegState::Parked
        && !matches!(reason, ParkReason::Gone | ParkReason::PaidNow)
    {
        row.parked_until = prior.parked_until;
    }
    LegStateFile::merge_park(&mut file, row);
    file.leg.remove(0)
}

/// [`parked_over`] for a candidate row: the upstream model is the leg's,
/// not the verdict's.
fn candidate_over(id: &str, reason: ParkReason, prior: &LegRow, now: SystemTime) -> LegRow {
    let mut candidate = LegRow::candidate(id, reason, now);
    candidate.upstream_model = prior.upstream_model.clone();
    candidate
}

fn upsert(file: &mut LegStateFile, row: LegRow) {
    match file.leg.iter_mut().find(|r| r.id == row.id) {
        Some(existing) => *existing = row,
        None => file.leg.push(row),
    }
}

fn active_row(id: &str, observed_at: SystemTime) -> LegRow {
    LegRow {
        id: id.into(),
        state: LegState::Active,
        reason: None,
        park_cause: None,
        parked_until: None,
        free_until: None,
        free_until_source: None,
        upstream_model: None,
        credential: None,
        observed_at,
    }
}

/// The row one configured leg gets after this scan.
fn decide(
    leg: &ConfiguredLeg,
    row: Option<&ScanRow>,
    prior: Option<&LegRow>,
    now: SystemTime,
    diff: &mut Vec<OverlayDiff>,
    complete_scan: bool,
) -> LegRow {
    let prior = prior.cloned();
    let was_parked = prior.as_ref().is_some_and(|p| p.state == LegState::Parked);
    let parked_reason = prior.as_ref().and_then(|p| p.reason).filter(|_| was_parked);

    // The free offer's end. A scan row that states one corrects the leg;
    // a row that states none says nothing about it, and the end already
    // recorded for the leg stands (as `merge_park` keeps it for the
    // runtime writer). The same for the row-less case below.
    let prior_free_until = prior.as_ref().and_then(|p| p.free_until);
    let free_until = match row {
        Some(row) => row.free_until.or(prior_free_until),
        None => prior_free_until,
    };
    let prior_source = prior.as_ref().and_then(|p| p.free_until_source.clone());
    let free_until_source = match row {
        Some(row) => row.free_until_source.map(str::to_owned).or(prior_source),
        None => prior_source,
    };
    let mut next = prior.clone().unwrap_or_else(|| active_row(&leg.id, now));
    if next.free_until != free_until
        || (free_until.is_some() && next.free_until_source != free_until_source)
    {
        diff.push(OverlayDiff::FreeUntil {
            id: leg.id.clone(),
            from: next.free_until,
            to: free_until,
        });
    }
    next.free_until = free_until;
    next.free_until_source = free_until_source;
    next.observed_at = now;

    // 1. Gone from the catalog: the scan has no row for the id at all.
    //    Only a scan that could see it proves absence; a `None` verdict
    //    row is a row without evidence and changes nothing.
    let Some(row) = row else {
        if parked_reason == Some(ParkReason::Gone) {
            return next;
        }
        // A park only the operator lifts is also one only the operator
        // replaces. That the id is gone is worth nothing to it: the leg
        // stays parked, with its reason and its end, until the operator
        // acts. (The scan does not lift these parks either, see 4.)
        if parked_reason.is_some_and(|reason| reason.recovery_signal() == RecoverySignal::Operator)
        {
            return next;
        }
        diff.push(OverlayDiff::Parked {
            id: leg.id.clone(),
            reason: ParkReason::Gone,
        });
        return parked_over(&leg.id, ParkReason::Gone, None, &next, now);
    };
    let Some(verdict) = row
        .verdict
        .clone()
        .filter(|_| leg.probe_scope || leg.shared_verdicts)
    else {
        // No evidence for this credential (no key, or a probe sent with
        // another account): keep the prior state, refresh catalog metadata.
        return next;
    };

    // 2. Expired: the free offer's end has passed. Nothing but a later
    //    `free_until` revives it. Only an end this scan states can park:
    //    a row without one says nothing about the end, so the prior end,
    //    kept for the record, is not this scan's verdict. A billed leg is
    //    priced as the operator routes it, and a park only the operator
    //    lifts is theirs to replace (see 1 and 4).
    //
    //    A config-only end is enforced by the runtime's expiry reader
    //    (`leg_free_until` + `leg_expiry`); the scan must not persist a
    //    second, independent park for it. That park would outlive the
    //    override and no later undated scan could lift it.
    let scan_free_until = row.free_until;
    // Expiry follows the same precedence as the runtime: the operator's
    // reviewed config end wins over the provider-stated scan end. The row
    // still stores the provider end above as evidence; this value decides
    // only whether the scan revives or parks an expired offer.
    let expiry_free_until = leg.free_until.or(scan_free_until);
    let operator_park =
        parked_reason.is_some_and(|reason| reason.recovery_signal() == RecoverySignal::Operator);
    if scan_free_until.is_some_and(|end| end <= now)
        && expiry_free_until.is_some_and(|end| end <= now)
        && leg.billing == Billing::Free
        && !operator_park
    {
        if parked_reason != Some(ParkReason::Expired) {
            diff.push(OverlayDiff::Parked {
                id: leg.id.clone(),
                reason: ParkReason::Expired,
            });
        }
        let mut expired = parked_over(&leg.id, ParkReason::Expired, None, &next, now);
        expired.free_until = free_until;
        expired.free_until_source = next.free_until_source.clone();
        return expired;
    }
    // An expired park lifts on a later end. Without a configured end,
    // only an end stated by this scan counts; a past end cannot revive
    // what it expired, and an undated scan states no expiry fact.
    // A legacy park with no recorded provider end carries no contrary
    // evidence. An expired park that does carry an end stays until a
    // later end revives it.
    let recovery_free_until = leg.free_until.or(scan_free_until);
    let recovery_end_is_future = recovery_free_until.is_some_and(|end| end > now);
    if parked_reason == Some(ParkReason::Expired) && recovery_end_is_future {
        diff.push(OverlayDiff::Recovered { id: leg.id.clone() });
        next.state = LegState::Active;
        next.reason = None;
        next.parked_until = None;
    }

    // 3. A billing park from the scan (a 402): park with a lapse, never
    //    delete. The park lifts by itself at `parked_until`.
    if let Some(reason) = row.park_reason.filter(|_| leg.probe_scope) {
        let map = |r: super::ParkReason| match r {
            super::ParkReason::SubscriptionOnly => ParkReason::SubscriptionOnly,
            super::ParkReason::Balance402 => ParkReason::Balance402,
        };
        let reason = map(reason);
        if parked_reason != Some(reason) {
            diff.push(OverlayDiff::Parked {
                id: leg.id.clone(),
                reason,
            });
        }
        let until = (reason == ParkReason::Balance402).then(|| now + BALANCE_402_RECHECK);
        let mut parked = parked_over(&leg.id, reason, until, &next, now);
        parked.free_until = free_until;
        parked.free_until_source = next.free_until_source.clone();
        return parked;
    }

    match verdict {
        // 4. Free again (or still free): a parked leg revives by its
        //    recovery signal. A free row is that signal for `gone`,
        //    `paid_now` and `expired` alone; a park only the operator
        //    lifts stays, as `ParkReason::recovery_signal` says. A billed
        //    leg priced at zero is a correction candidate, never an
        //    automatic free leg.
        ProbeVerdict::Free => {
            let correction_listed = next.state == LegState::Candidate
                && next.reason == Some(ParkReason::CorrectionToFree);
            // A zero price corrects only a leg the operator routes as
            // billed: included capacity already serves at a flat rate, so
            // the observation is not a billing correction. And an
            // unexpired operational park (a 5xx cooldown) is not review
            // input the catalog can erase; it lifts by its own signal.
            let live_cooldown = was_parked
                && prior
                    .as_ref()
                    .and_then(|p| p.parked_until)
                    .is_some_and(|until| until > now);
            if leg.billing == Billing::Billed
                && !operator_park
                && !correction_listed
                && !live_cooldown
            {
                diff.push(OverlayDiff::Candidate {
                    id: leg.id.clone(),
                    reason: ParkReason::CorrectionToFree,
                });
                let mut candidate =
                    candidate_over(&leg.id, ParkReason::CorrectionToFree, &next, now);
                candidate.free_until = free_until;
                candidate.free_until_source = next.free_until_source.clone();
                return candidate;
            }
            // `balance_402` recovery checks one account; a shared price
            // does not prove that account's credit returned. Other parks
            // recover by shared catalog evidence; `operator` parks were
            // already returned above.
            let balance_402_scoped =
                parked_reason != Some(ParkReason::Balance402) || leg.probe_scope;
            if was_parked && free_row_lifts(parked_reason) && balance_402_scoped {
                diff.push(OverlayDiff::Recovered { id: leg.id.clone() });
                next.state = LegState::Active;
                next.reason = None;
                next.parked_until = None;
            }
            next
        }
        // 5. The price is no longer zero. Only a leg the operator routes
        //    as free can start billing: a leg routed as billed, or as
        //    included capacity, is priced as the operator expects. A
        //    correction candidate written while the price was zero is
        //    stale review input now; the row returns to active.
        ProbeVerdict::Billed => {
            let correction_listed = next.state == LegState::Candidate
                && next.reason == Some(ParkReason::CorrectionToFree);
            // An operator park is never replaced by a scan, only by the
            // operator; catalog price metadata still updates above.
            if operator_park {
                return next;
            }
            if leg.billing != Billing::Free {
                if correction_listed {
                    diff.push(OverlayDiff::Recovered { id: leg.id.clone() });
                    next.state = LegState::Active;
                    next.reason = None;
                    next.parked_until = None;
                }
                return next;
            }
            if parked_reason != Some(ParkReason::PaidNow) {
                diff.push(OverlayDiff::Parked {
                    id: leg.id.clone(),
                    reason: ParkReason::PaidNow,
                });
            }
            let mut parked = parked_over(&leg.id, ParkReason::PaidNow, None, &next, now);
            parked.free_until = free_until;
            parked.free_until_source = next.free_until_source.clone();
            parked
        }
        // 6. Unavailable (404 / model_not_allowed): the provider no longer
        //    serves the id.
        ProbeVerdict::Unavailable(_) => {
            if parked_reason != Some(ParkReason::Gone) {
                diff.push(OverlayDiff::Parked {
                    id: leg.id.clone(),
                    reason: ParkReason::Gone,
                });
            }
            let mut parked = parked_over(&leg.id, ParkReason::Gone, None, &next, now);
            parked.free_until = free_until;
            parked.free_until_source = next.free_until_source.clone();
            parked
        }
        // 7. Unknown: no price or expiry fact; keep the prior state. A
        //    complete scan still proves the id is relisted, which clears a
        //    `gone` park for catalogs without a price signal; other parks
        //    stay until their own recovery.
        ProbeVerdict::Unknown(reason) => {
            if complete_scan
                && parked_reason == Some(ParkReason::Gone)
                && row.park_reason.is_none()
                && reason == NO_FREE_SIGNAL_IN_CATALOG
            {
                diff.push(OverlayDiff::Recovered { id: leg.id.clone() });
                next.state = LegState::Active;
                next.reason = None;
                next.parked_until = None;
            }
            next
        }
    }
}

/// Whether a catalog id and a configured leg's upstream model are the same
/// model. The free marker is a price tag, not a version: it is written on
/// whichever side names the free offer, so it comes off both before the
/// comparison. Without this a leg configured as `x-1.2:free` was gone as
/// soon as the catalog listed `x-1.2` (or the other way round).
fn same_model(catalog_id: &str, upstream_model: &str) -> bool {
    strip_free_marker(catalog_id) == strip_free_marker(upstream_model)
}

/// The parks a free catalog row lifts: those whose recovery signal in
/// `ParkReason::recovery_signal` is a fact this scan sees — the catalog
/// (`gone`, `expired`), the price (`paid_now`) or a key that is billed
/// again (`balance_402`: this scan is the re-check). A park only the
/// operator lifts (`manual`, `subscription_only`, `allowance`) stays.
fn free_row_lifts(parked_reason: Option<ParkReason>) -> bool {
    matches!(
        parked_reason,
        Some(ParkReason::Gone | ParkReason::PaidNow | ParkReason::Balance402)
    )
}

/// The catalog row that is this leg's. A provider can list a model
/// twice, once billed and once `:free`; the marker tells the two rows
/// apart, so a leg configured as `x:free` follows the free row even when
/// the billed row comes first. When the catalog has one row for the
/// model, that row is the leg's whichever side carries the marker (D3).
fn leg_scan_row<'a>(scan: &'a [ScanRow], leg: &ConfiguredLeg) -> Option<&'a ScanRow> {
    let same_model = |r: &&ScanRow| same_model(&r.id, &leg.upstream_model);
    let same_marker = |r: &&ScanRow| has_free_marker(&r.id) == has_free_marker(&leg.upstream_model);
    scan.iter()
        .find(|r| same_model(r) && same_marker(r))
        .or_else(|| scan.iter().find(same_model))
}

/// Whether an id ends in a provider's free marker.
fn has_free_marker(id: &str) -> bool {
    id.len() != strip_free_marker(id).len()
}

/// The price markers providers append to a free id. They say the id is
/// free, not which version it is, so they come off before the #248
/// version comparison (`x-1.2:free` may stand in for `x-1.2`).
fn strip_free_marker(id: &str) -> &str {
    [":free", "-free"]
        .iter()
        .find_map(|marker| id.strip_suffix(marker))
        .unwrap_or(id)
}

/// The row for a free id that no configured leg uses.
fn candidate_for(
    row: &ScanRow,
    configured: &[ConfiguredLeg],
    now: SystemTime,
    diff: &mut Vec<OverlayDiff>,
) -> Option<LegRow> {
    // A configured leg whose canonical model this id may stand in for:
    // same version after the grade suffixes are removed (#248 rule).
    let substitute = configured.iter().find(|leg| {
        judge_substitution(&leg.upstream_model, strip_free_marker(&row.id))
            == SubstitutionVerdict::Allowed
    });
    let mut candidate = LegRow::candidate(&row.id, ParkReason::OutOfSubstitutionRange, now);
    candidate.free_until = row.free_until;
    candidate.free_until_source = row.free_until_source.map(str::to_owned);
    match substitute {
        Some(leg) => {
            diff.push(OverlayDiff::Adopt {
                id: row.id.clone(),
                for_leg: leg.id.clone(),
            });
            // The adoption is the diff: no state row calls the same id out
            // of the substitution range the judgment just allowed.
            None
        }
        None => {
            diff.push(OverlayDiff::Candidate {
                id: row.id.clone(),
                reason: ParkReason::OutOfSubstitutionRange,
            });
            Some(candidate)
        }
    }
}
