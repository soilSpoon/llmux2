//! The discovery loop's runtime overlay: one scan of a provider's catalog
//! becomes the leg state file the server re-reads without a redeploy.
//!
//! Every case here is a 2026-12-04 production observation. The id, the
//! verdict and the free offer's end come from the provider's own catalog
//! metadata; the overlay only decides what each one does to a leg.

use llmux_import::discovery::overlay::{
    reconcile, reconcile_with_diff, ConfiguredLeg, OverlayDiff, BALANCE_402_RECHECK,
};
use llmux_import::discovery::{ParkReason as ScanParkReason, ProbeVerdict, ScanRow};
use llmux_types::{Billing, LegRow, LegState, LegStateFile, ParkReason};
use std::time::{Duration, SystemTime};

/// The instant every test scans at: a fixed point so `free_until` values
/// are comparable. Not a `const`: `SystemTime + Duration` is not const.
fn observed() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000)
}

fn at(secs: u64) -> SystemTime {
    observed() + Duration::from_secs(secs)
}

fn scan_row(id: &str, verdict: ProbeVerdict) -> ScanRow {
    ScanRow {
        id: id.into(),
        evidence: "in catalog".into(),
        listed: false,
        verdict: Some(verdict),
        park_reason: None,
        free_until: None,
        free_until_source: None,
        quota_multiplier_milli: None,
    }
}

fn free(id: &str) -> ScanRow {
    scan_row(id, ProbeVerdict::Free)
}

fn free_until(mut row: ScanRow, until: SystemTime, source: &'static str) -> ScanRow {
    row.free_until = Some(until);
    row.free_until_source = Some(source);
    row
}

fn billed(id: &str) -> ScanRow {
    scan_row(id, ProbeVerdict::Billed)
}

fn configured(id: &str, upstream_model: &str, billing: Billing) -> ConfiguredLeg {
    ConfiguredLeg {
        id: id.into(),
        upstream_model: upstream_model.into(),
        billing,
        free_until: None,
        probe_scope: true,
        shared_verdicts: true,
    }
}

fn kilo_leg(id: &str, upstream_model: &str) -> ConfiguredLeg {
    configured(id, upstream_model, Billing::Free)
}

fn parked(id: &str, reason: ParkReason) -> LegStateFile {
    LegStateFile {
        leg: vec![LegRow::parked(id, reason, None, observed())],
        ..Default::default()
    }
}

/// Today's Kilo catalog: eleven models carry `expiration_date`; the ones
/// named here are the ones the operator's config routes.
fn kilo_scan() -> Vec<ScanRow> {
    vec![
        free_until(free("openai/gpt-5"), at(3600), "expiration_date"),
        free_until(free("z-ai/glm-4.5"), at(7200), "retires_on"),
        free_until(
            free("mistral/mistral-medium-3-5"),
            at(10_800),
            "expiration_date",
        ),
    ]
}

/// (i) Kilo states an `expiration_date` and the config states none: the
/// overlay records it as the leg's `free_until`.
#[test]
fn a_provider_expiration_date_becomes_the_leg_free_until() {
    let configured = vec![
        kilo_leg("kilo-gpt-5", "openai/gpt-5"),
        kilo_leg("kilo-glm-45", "z-ai/glm-4.5"),
    ];
    let file = reconcile(
        &configured,
        &kilo_scan(),
        &LegStateFile::default(),
        observed(),
    );
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.free_until, Some(at(3600)));
    assert_eq!(gpt.free_until_source.as_deref(), Some("expiration_date"));
    assert_eq!(gpt.state, LegState::Active);
    let glm = file.leg("kilo-glm-45").expect("row");
    assert_eq!(glm.free_until, Some(at(7200)));
    assert_eq!(glm.free_until_source.as_deref(), Some("retires_on"));
}

/// (iii) The free offer's end has passed: the leg parks as `expired` with
/// nothing to revive it but a later `free_until`.
#[test]
fn a_leg_whose_free_until_has_passed_is_parked_expired() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![free_until(
        free("openai/gpt-5"),
        observed() - Duration::from_secs(1),
        "expiration_date",
    )];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.state, LegState::Parked);
    assert_eq!(gpt.reason, Some(ParkReason::Expired));
    assert_eq!(gpt.free_until, Some(observed() - Duration::from_secs(1)));
    assert_eq!(
        diff,
        vec![
            OverlayDiff::FreeUntil {
                id: "kilo-gpt-5".into(),
                from: None,
                to: Some(observed() - Duration::from_secs(1))
            },
            OverlayDiff::Parked {
                id: "kilo-gpt-5".into(),
                reason: ParkReason::Expired
            }
        ]
    );
}

/// An already-expired leg reports no second park on the next scan.
#[test]
fn an_expired_leg_is_not_reported_expired_twice() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![free_until(
        free("openai/gpt-5"),
        observed() - Duration::from_secs(1),
        "expiration_date",
    )];
    let (_, diff) = reconcile_with_diff(
        &configured,
        &scan,
        &parked("kilo-gpt-5", ParkReason::Expired),
        observed(),
    );
    assert_eq!(
        diff,
        vec![OverlayDiff::FreeUntil {
            id: "kilo-gpt-5".into(),
            from: None,
            to: Some(observed() - Duration::from_secs(1))
        }]
    );
}

/// (iii) A later `free_until` on the same offer revives an expired leg.
#[test]
fn a_later_free_until_revives_an_expired_leg() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![free_until(
        free("openai/gpt-5"),
        at(86_400),
        "expiration_date",
    )];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &scan,
        &parked("kilo-gpt-5", ParkReason::Expired),
        observed(),
    );
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.state, LegState::Active);
    assert_eq!(gpt.reason, None);
    assert_eq!(gpt.free_until, Some(at(86_400)));
    assert!(
        diff.contains(&OverlayDiff::Recovered {
            id: "kilo-gpt-5".into()
        }),
        "{diff:?}"
    );
}

/// A scan row that states no end is unknown, not an endless offer: it does
/// not revive a leg parked `expired` on an earlier stated end.
#[test]
fn a_row_without_a_free_end_does_not_revive_an_expired_leg() {
    let mut before = parked("leg", ParkReason::Expired);
    before.leg[0].free_until = Some(observed() - Duration::from_secs(1));
    let (file, diff) =
        reconcile_with_diff(&[kilo_leg("leg", "x")], &[free("x")], &before, observed());
    let row = file.leg("leg").expect("row");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.reason, Some(ParkReason::Expired));
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Recovered { .. })),
        "unknown is not recovery evidence: {diff:?}"
    );
}

/// A hand-reviewed configured free end wins over the stale provider end
/// that parked the leg. When the next scan still states no end, the scan
/// has no new expiry fact; the configured future end is the recovery fact.
#[test]
fn a_future_configured_free_end_revives_an_expired_leg_when_the_scan_states_none() {
    let mut leg = kilo_leg("kilo-gpt-5", "openai/gpt-5");
    leg.free_until = Some(at(86_400));
    let mut before = parked("kilo-gpt-5", ParkReason::Expired);
    before.leg[0].free_until = Some(observed() - Duration::from_secs(1));
    before.leg[0].free_until_source = Some("expiration_date".into());
    let (file, diff) = reconcile_with_diff(&[leg], &[free("openai/gpt-5")], &before, observed());
    let row = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(row.state, LegState::Active, "the configured end wins");
    assert_eq!(row.reason, None);
    assert_eq!(
        row.free_until,
        Some(observed() - Duration::from_secs(1)),
        "the provider-stated end remains stored as evidence"
    );
    assert!(
        diff.contains(&OverlayDiff::Recovered {
            id: "kilo-gpt-5".into()
        }),
        "{diff:?}"
    );
}

/// A changed `expiration_date` is a diff the operator can see: the row's
/// `free_until` moves and the previous value is reported.
#[test]
fn a_changed_free_until_is_reported_as_a_diff() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![free_until(
        free("openai/gpt-5"),
        at(7200),
        "expiration_date",
    )];
    let previous = reconcile(
        &configured,
        &kilo_scan(),
        &LegStateFile::default(),
        observed(),
    );
    let (file, diff) = reconcile_with_diff(&configured, &scan, &previous, observed());
    assert_eq!(
        diff,
        vec![OverlayDiff::FreeUntil {
            id: "kilo-gpt-5".into(),
            from: Some(at(3600)),
            to: Some(at(7200))
        }]
    );
    assert_eq!(file.leg("kilo-gpt-5").unwrap().free_until, Some(at(7200)));
}

/// (iv) numes retired four `:free` ids on 2026-12-04. A configured free
/// leg whose id left the catalog parks as `gone`; nothing is deleted.
#[test]
fn a_free_id_that_left_the_catalog_parks_gone_and_is_not_deleted() {
    let configured = vec![
        kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free"),
        kilo_leg("numes-nemotron-3-ultra", "nvidia/nemotron-3-ultra:free"),
    ];
    // The catalog still lists one of them.
    let scan = vec![free("nvidia/nemotron-3-ultra:free")];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    let gone = file
        .leg("numes-kimi-k31-pro")
        .expect("row: parked, not deleted");
    assert_eq!(gone.state, LegState::Parked);
    assert_eq!(gone.reason, Some(ParkReason::Gone));
    assert_eq!(
        file.leg("numes-nemotron-3-ultra").expect("row").state,
        LegState::Active
    );
    assert_eq!(
        diff,
        vec![OverlayDiff::Parked {
            id: "numes-kimi-k31-pro".into(),
            reason: ParkReason::Gone
        }]
    );
}

/// A retired id that the catalog lists again revives by itself.
#[test]
fn a_relisted_id_revives_a_gone_leg() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let scan = vec![free("kimi/kimi-k3.1-pro:free")];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &scan,
        &parked("numes-kimi-k31-pro", ParkReason::Gone),
        observed(),
    );
    assert_eq!(
        file.leg("numes-kimi-k31-pro").unwrap().state,
        LegState::Active
    );
    assert_eq!(
        diff,
        vec![OverlayDiff::Recovered {
            id: "numes-kimi-k31-pro".into()
        }]
    );
}

/// A relisted id answers the catalog's `gone` park, not the quarantine the
/// missing-model rounds left: the marker names no end, and only a request
/// that served releases it. The scan clears the reason the marker absorbed
/// and leaves the leg parked behind the marker, so a leg every buyer was
/// hidden from is not handed back before a probe proves it serves.
#[test]
fn a_relisted_id_does_not_lift_a_quarantine() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let scan = vec![free("kimi/kimi-k3.1-pro:free")];
    let mut prior =
        LegRow::quarantined("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free", observed());
    prior.reason = Some(ParkReason::Gone);
    let mut previous = LegStateFile::default();
    previous.leg.push(prior);
    let (file, diff) = reconcile_with_diff(&configured, &scan, &previous, observed());
    let row = file.leg("numes-kimi-k31-pro").expect("the marker stays");
    assert_eq!(row.state, LegState::Parked, "{row:?}");
    assert!(row.quarantine, "only a success ends the marker: {row:?}");
    assert_eq!(
        row.reason, None,
        "the relist answers the gone park: {row:?}"
    );
    assert_eq!(
        diff,
        vec![],
        "the leg is still hidden, so no recovery is reported"
    );
}

/// The scan's later free end revives the expiry park it wrote, but not a
/// quarantine the marker sits on: the marker names no end, and only a
/// request that served releases it. The scan clears the reason and leaves
/// the leg parked behind the marker, so neither an operator's reviewed end
/// nor a provider's extension hands a 404 leg back to buyers.
#[test]
fn a_later_free_end_does_not_lift_a_quarantine() {
    let now = observed();
    for (config_end, scan_end) in [(Some(at(3600)), None), (None, Some(at(3600)))] {
        let mut leg = kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free");
        leg.free_until = config_end;
        let scan_row = match scan_end {
            Some(end) => free_until(free("kimi/kimi-k3.1-pro:free"), end, "expiration_date"),
            None => free("kimi/kimi-k3.1-pro:free"),
        };
        let mut prior = LegRow::quarantined("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free", now);
        prior.reason = Some(ParkReason::Expired);
        let mut previous = LegStateFile::default();
        previous.leg.push(prior);
        let (file, diff) = reconcile_with_diff(&[leg], &[scan_row], &previous, now);
        let row = file.leg("numes-kimi-k31-pro").expect("the marker stays");
        assert_eq!(row.state, LegState::Parked, "{row:?}");
        assert!(row.quarantine, "only a success ends the marker: {row:?}");
        assert_eq!(
            row.reason, None,
            "the later end answers the expiry: {row:?}"
        );
        assert!(
            !diff
                .iter()
                .any(|d| matches!(d, OverlayDiff::Recovered { .. })),
            "the leg is still hidden, so no recovery is reported: {diff:?}"
        );
    }
}

/// A 402 park merged onto the marker recovers by the account's re-check, but
/// the marker itself still ends only on a served request: the scan's free
/// row clears the reason and keeps the leg parked behind the marker.
#[test]
fn a_balance_402_on_a_quarantine_keeps_the_marker() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let now = observed();
    let mut prior = LegRow::quarantined("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free", now);
    prior.reason = Some(ParkReason::Balance402);
    let mut previous = LegStateFile::default();
    previous.leg.push(prior);
    let (file, diff) = reconcile_with_diff(
        &configured,
        &[free("kimi/kimi-k3.1-pro:free")],
        &previous,
        now,
    );
    let row = file.leg("numes-kimi-k31-pro").expect("the marker stays");
    assert_eq!(row.state, LegState::Parked, "{row:?}");
    assert!(row.quarantine, "only a success ends the marker: {row:?}");
    assert_eq!(row.reason, None, "the re-check answers the 402: {row:?}");
    assert!(
        !diff
            .iter()
            .any(|d| matches!(d, OverlayDiff::Recovered { .. })),
        "the leg is still hidden, so no recovery is reported: {diff:?}"
    );
}

/// A price park does not lift on a later free end: the catalog states a
/// billed price, and only that price returning to zero wakes the leg. The
/// end stays on the row as evidence for the scan that can act on it.
#[test]
fn a_price_park_holds_through_a_later_free_end() {
    let now = observed();
    let mut prior = LegRow::parked("kilo-gpt-5", ParkReason::PaidNow, None, now);
    prior.free_until = Some(at(3600));
    prior.free_until_source = Some("expiration_date".into());
    let mut previous = LegStateFile::default();
    previous.leg.push(prior);
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let (file, diff) = reconcile_with_diff(&configured, &[billed("openai/gpt-5")], &previous, now);
    let row = file.leg("kilo-gpt-5").expect("the price park stays");
    assert_eq!(row.state, LegState::Parked, "{row:?}");
    assert_eq!(row.reason, Some(ParkReason::PaidNow), "{row:?}");
    assert_eq!(
        row.free_until,
        Some(at(3600)),
        "the end stays as evidence: {row:?}"
    );
    assert_eq!(
        row.parked_until, None,
        "only the zero price lifts this park: {row:?}"
    );
    assert!(
        !diff
            .iter()
            .any(|d| matches!(d, OverlayDiff::Recovered { .. })),
        "the price did not return to zero, so no recovery is reported: {diff:?}"
    );
}

/// A free id that now costs money parks as `paid_now` until the price is
/// zero again.
#[test]
fn a_free_id_that_now_costs_money_parks_paid_now() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &[billed("openai/gpt-5")],
        &LegStateFile::default(),
        observed(),
    );
    let gpt = file.leg("kilo-gpt-5").unwrap();
    assert_eq!(gpt.state, LegState::Parked);
    assert_eq!(gpt.reason, Some(ParkReason::PaidNow));
    assert_eq!(diff.len(), 1, "{diff:?}");
}

/// The price returns to zero: the `paid_now` park lifts.
#[test]
fn price_zero_again_revives_a_paid_now_leg() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let (file, _) = reconcile_with_diff(
        &configured,
        &[free("openai/gpt-5")],
        &parked("kilo-gpt-5", ParkReason::PaidNow),
        observed(),
    );
    assert_eq!(file.leg("kilo-gpt-5").unwrap().state, LegState::Active);
}

/// A 402 parks the leg with a lapse and is never a deletion; the park
/// lifts by itself at `parked_until`.
#[test]
fn a_balance_402_parks_the_leg_and_lapses() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let mut row = billed("kimi/kimi-k3.1-pro:free");
    row.park_reason = Some(ScanParkReason::Balance402);
    let (file, diff) =
        reconcile_with_diff(&configured, &[row], &LegStateFile::default(), observed());
    let leg = file.leg("numes-kimi-k31-pro").expect("row");
    assert_eq!(leg.state, LegState::Parked);
    assert_eq!(leg.reason, Some(ParkReason::Balance402));
    assert_eq!(leg.parked_until, Some(observed() + BALANCE_402_RECHECK));
    assert_eq!(
        diff,
        vec![OverlayDiff::Parked {
            id: "numes-kimi-k31-pro".into(),
            reason: ParkReason::Balance402
        }]
    );
}

/// A subscription 402 parks without a lapse: only an operator revives it.
#[test]
fn a_subscription_402_parks_without_a_lapse() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let mut row = billed("kimi/kimi-k3.1-pro:free");
    row.park_reason = Some(ScanParkReason::SubscriptionOnly);
    let file = reconcile(&configured, &[row], &LegStateFile::default(), observed());
    let leg = file.leg("numes-kimi-k31-pro").expect("row");
    assert_eq!(leg.reason, Some(ParkReason::SubscriptionOnly));
    assert_eq!(leg.parked_until, None);
}

/// The scan no longer reports a 402 for the id: the balance park lifted,
/// and the leg is active again.
#[test]
fn a_balance_402_park_lifts_when_the_scan_stops_reporting_it() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &[free("kimi/kimi-k3.1-pro:free")],
        &parked("numes-kimi-k31-pro", ParkReason::Balance402),
        observed(),
    );
    assert_eq!(
        file.leg("numes-kimi-k31-pro").unwrap().state,
        LegState::Active
    );
    assert_eq!(
        diff,
        vec![OverlayDiff::Recovered {
            id: "numes-kimi-k31-pro".into()
        }]
    );
}

/// (v) A billed leg the catalog prices at zero becomes a free-correction
/// candidate, never an automatic free leg.
#[test]
fn a_billed_leg_the_catalog_prices_at_zero_is_a_correction_candidate() {
    let configured = vec![configured(
        "runcrate-gpt-oss-120b",
        "openai/gpt-oss-120b",
        Billing::Billed,
    )];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &[free("openai/gpt-oss-120b")],
        &LegStateFile::default(),
        observed(),
    );
    let leg = file.leg("runcrate-gpt-oss-120b").expect("row");
    assert_eq!(leg.state, LegState::Candidate);
    assert_eq!(leg.reason, Some(ParkReason::CorrectionToFree));
    assert_eq!(
        diff,
        vec![OverlayDiff::Candidate {
            id: "runcrate-gpt-oss-120b".into(),
            reason: ParkReason::CorrectionToFree
        }]
    );
}

/// (ii) A new free variant inside the allowed substitution range is
/// reported for adoption after one probe; the probe is the caller's step.
/// The configured leg's own exact id is still listed, so nothing is parked.
/// The variant is the same version in another grade, not merely the same
/// exact id with or without the free marker.
#[test]
fn a_new_free_variant_inside_the_range_is_marked_for_adoption() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![
        free("recursive/flint-v1.1"),
        free("recursive/flint-v1.1-fast:free"),
    ];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![OverlayDiff::Adopt {
            id: "recursive/flint-v1.1-fast:free".into(),
            for_leg: "kilo-flint-1-1".into(),
        }]
    );
    // The configured leg is untouched while the adoption is pending.
    assert_eq!(
        file.leg("kilo-flint-1-1").expect("row").state,
        LegState::Active
    );
}

/// A separately listed free offer is not consumed by the billed row of the
/// same base id. The configured leg follows its own billed row; the free
/// offer is still reported for reviewed adoption.
#[test]
fn a_separate_free_offer_row_is_not_consumed_by_the_base_row() {
    let configured = vec![configured(
        "paid-flint",
        "recursive/flint-v1.1",
        Billing::Billed,
    )];
    let scan = vec![
        billed("recursive/flint-v1.1"),
        free("recursive/flint-v1.1:free"),
    ];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert!(
        diff.contains(&OverlayDiff::Adopt {
            id: "recursive/flint-v1.1:free".into(),
            for_leg: "paid-flint".into(),
        }),
        "{diff:?}"
    );
    assert_eq!(file.leg("paid-flint").expect("row").state, LegState::Active);
}

/// A new free variant outside the range (a different model) is a
/// candidate only: it is never adopted by name alone.
#[test]
fn a_new_free_variant_outside_the_range_is_a_candidate_only() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![
        free("recursive/flint-v1.1"),
        free("baidu/ernie-5.5-flash-preview:free"),
    ];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![OverlayDiff::Candidate {
            id: "baidu/ernie-5.5-flash-preview:free".into(),
            reason: ParkReason::OutOfSubstitutionRange,
        }]
    );
    let candidate = file
        .leg("baidu/ernie-5.5-flash-preview:free")
        .expect("candidate row");
    assert_eq!(candidate.state, LegState::Candidate);
    assert_eq!(candidate.reason, Some(ParkReason::OutOfSubstitutionRange));
}

/// The configured leg's id is gone and a free variant of the same version
/// in another grade is listed: the leg parks `gone` and the variant is
/// reported as the adoption that would replace it. The variant is another
/// grade (`-fast`); a row differing only by the free marker is a different
/// exact capacity ref (see
/// `exact_free_id_marker_on_one_side_only_is_a_different_capacity_ref`).
#[test]
fn a_gone_leg_and_its_free_replacement_are_both_reported() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![free("recursive/flint-v1.1-fast:free")];
    let (_, diff) = reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![
            OverlayDiff::Parked {
                id: "kilo-flint-1-1".into(),
                reason: ParkReason::Gone,
            },
            OverlayDiff::Adopt {
                id: "recursive/flint-v1.1-fast:free".into(),
                for_leg: "kilo-flint-1-1".into(),
            },
        ]
    );
}

/// The retired flint v1.0 is never renamed into the listed v1.1. A version
/// change is outside the substitution range even inside one model family:
/// the configured leg parks `gone`, and v1.1 remains a candidate for the
/// operator rather than an automatic replacement.
#[test]
fn a_retired_v1_0_is_not_automatically_reassigned_to_v1_1() {
    let configured = vec![kilo_leg("kilo-flint-1-0", "recursive/flint-v1.0")];
    let scan = vec![free("recursive/flint-v1.1:free")];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![
            OverlayDiff::Parked {
                id: "kilo-flint-1-0".into(),
                reason: ParkReason::Gone,
            },
            OverlayDiff::Candidate {
                id: "recursive/flint-v1.1:free".into(),
                reason: ParkReason::OutOfSubstitutionRange,
            },
        ]
    );
    let gone = file.leg("kilo-flint-1-0").expect("gone row");
    assert_eq!(gone.state, LegState::Parked);
    assert_eq!(gone.reason, Some(ParkReason::Gone));
    let candidate = file
        .leg("recursive/flint-v1.1:free")
        .expect("candidate row");
    assert_eq!(candidate.state, LegState::Candidate);
    assert_eq!(candidate.reason, Some(ParkReason::OutOfSubstitutionRange));
}

/// The 2026-12-09 404 audit, using the deployment ids in the regenerated
/// production-shaped config. Four exposed model ids carried nine free legs;
/// every one of those legs points at `ai-gateway.kilo.ai`, even when the
/// public model id starts with `openrouter/`. `kilo-anonymous` is the shared
/// quota pool of the keyless legs, not a credential id. The four
/// `north-mini-code` rows from the same sweep already have no configured
/// legs, so their previous recovery rows must simply survive the scan.
#[test]
fn the_exposed_kilo_404_legs_park_gone_without_losing_their_recovery_source() {
    let flint = "recursive/flint-v1.0:free";
    let ling = "inclusionai/ling-3.2-flash:free";
    let ids = [
        ("openrouter-recursive-flint-v1.0-free-0", flint),
        ("openrouter-recursive-flint-v1.0-free-1", flint),
        ("kilo-inclusionai-ling-3.2-flash-free-0", ling),
        ("kilo-inclusionai-ling-3.2-flash-free-1", ling),
        ("kilo-inclusionai-ling-3-2-flash-free", ling),
        (
            "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-0",
            ling,
        ),
        (
            "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c-inclusionai-ling-3.2-flash-free-1",
            ling,
        ),
        ("openrouter-inclusionai-ling-3.2-flash-free-0", ling),
        ("openrouter-inclusionai-ling-3.2-flash-free-1", ling),
    ];
    let configured: Vec<_> = ids
        .iter()
        .map(|(id, upstream)| kilo_leg(id, upstream))
        .collect();
    let scan = vec![free("recursive/flint-v1.1:free")];
    let north_keys = [
        "kilo-north-mini-code:free",
        "kilo/cohere/north-mini-code:free",
        "north-mini-code",
        "openai-compatible-chat-2e133c3b-cc87-43c0-82c4-fec1381c4e1c/cohere/north-mini-code:free",
    ];
    let previous = LegStateFile {
        leg: north_keys
            .iter()
            .map(|id| LegRow::parked(*id, ParkReason::Gone, None, observed()))
            .collect(),
        ..Default::default()
    };

    let (file, diff) = reconcile_with_diff(&configured, &scan, &previous, observed());

    for (id, _) in ids {
        let row = file.leg(id).unwrap_or_else(|| panic!("{id} row deleted"));
        assert_eq!(row.state, LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(ParkReason::Gone), "{id}");
        assert!(
            diff.contains(&OverlayDiff::Parked {
                id: id.into(),
                reason: ParkReason::Gone,
            }),
            "{id} park missing from {diff:?}"
        );
    }
    assert_eq!(
        diff.iter()
            .filter(|change| matches!(change, OverlayDiff::Parked { .. }))
            .count(),
        9,
        "{diff:?}"
    );
    for id in north_keys {
        let row = file
            .leg(id)
            .unwrap_or_else(|| panic!("{id} recovery row deleted"));
        assert_eq!(row.state, LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(ParkReason::Gone), "{id}");
    }
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Adopt { .. })),
        "no dead v1.0 or ling id is automatically replaced: {diff:?}"
    );
    assert!(
        diff.contains(&OverlayDiff::Candidate {
            id: "recursive/flint-v1.1:free".into(),
            reason: ParkReason::OutOfSubstitutionRange,
        }),
        "{diff:?}"
    );
    assert_eq!(
        file.leg("recursive/flint-v1.1:free").unwrap().state,
        LegState::Candidate
    );
}

/// A scan with no key gives rows without a verdict: that is no evidence,
/// so a parked leg stays parked and an active leg stays active.
#[test]
fn a_row_without_a_verdict_changes_nothing() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![scan_row(
        "openai/gpt-5",
        ProbeVerdict::Unknown("no key".into()),
    )];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &scan,
        &parked("kilo-gpt-5", ParkReason::Gone),
        observed(),
    );
    assert_eq!(file.leg("kilo-gpt-5").unwrap().state, LegState::Parked);
    assert!(diff.is_empty(), "{diff:?}");
}

/// Rows of other providers' legs in the same state file are kept.
#[test]
fn rows_the_scan_does_not_cover_are_kept() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let mut previous = parked("numes-kimi-k31-pro", ParkReason::Gone);
    previous.leg.push(LegRow::parked(
        "manual-leg",
        ParkReason::Manual,
        None,
        observed(),
    ));
    let file = reconcile(&configured, &[free("openai/gpt-5")], &previous, observed());
    assert_eq!(
        file.leg("numes-kimi-k31-pro").unwrap().reason,
        Some(ParkReason::Gone)
    );
    assert_eq!(
        file.leg("manual-leg").unwrap().reason,
        Some(ParkReason::Manual)
    );
}

// --- The scan is one provider's; a row keeps what the scan does not
// decide; the free marker is part of the exact upstream id --------------

/// A config with two providers. `or-gemma` is on OpenRouter, the scanned
/// provider; `numes-kimi` and `numes-deepseek` are on Numes, which the
/// scan does not look at.
fn config_two_providers(dir: &std::path::Path) -> String {
    // Secrets are `env:` or `file:` references; the gateway refuses literal
    // values. The same synthetic key stands in for both providers.
    let key = dir.join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let key = format!("file:{}", key.display());
    format!(
        r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{key}"]

[[credentials]]
id = "or-key"
kind = "api_key"
provider = "openai_compat"
key = "{key}"

[[credentials]]
id = "numes-key"
kind = "api_key"
provider = "openai_compat"
key = "{key}"

[[models]]
name = "gemma"
[[models.deployments]]
id = "or-gemma"
credential = "or-key"
base_url = "https://openrouter.ai/api/v1"
upstream_model = "google/gemma-4-31b-it:free"
billing = "free"

[[models]]
name = "kimi"
[[models.deployments]]
id = "numes-kimi"
credential = "numes-key"
base_url = "https://api.numes.ai/api/v1"
upstream_model = "moonshotai/kimi-k2.5"

[[models]]
name = "deepseek"
[[models.deployments]]
id = "numes-deepseek"
credential = "numes-key"
base_url = "https://api.numes.ai/api/v1"
upstream_model = "deepseek/deepseek-v4"
"#
    )
}

/// The leg state before the scan: Numes's `kimi` leg is parked by an
/// operator until a stated end, `deepseek` is active; OpenRouter's leg is
/// active.
fn state_before_the_scan() -> String {
    r#"
[[leg]]
id = "numes-kimi"
state = "parked"
reason = "manual"
parked_until = 2026-12-13T00:00:00Z
observed_at = 2026-12-05T00:00:00Z

[[leg]]
id = "numes-deepseek"
state = "active"
observed_at = 2026-12-05T00:00:00Z

[[leg]]
id = "or-gemma"
state = "active"
observed_at = 2026-12-05T00:00:00Z
"#
    .to_owned()
}

/// The command-line scan of OpenRouter, with the config and the leg state
/// file the server re-reads, against a local copy of the catalog.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_of_one_provider_leaves_the_legs_of_another_provider_as_they_were() {
    use llmux_testkit::TestServer;
    let catalog_path = format!(
        "{}/tests/fixtures/discovery/openrouter.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let catalog = std::fs::read_to_string(&catalog_path).unwrap();
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(move || {
            let catalog = catalog.clone();
            async move { catalog }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    let config = dir.path().join("llmux.toml");
    std::fs::write(&leg_state, state_before_the_scan()).unwrap();
    std::fs::write(&config, config_two_providers(dir.path())).unwrap();
    let before = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Read the file back, as the server does on its next reload.
    let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
    for id in ["numes-kimi", "numes-deepseek"] {
        let (was, now) = (before.leg(id).unwrap(), after.leg(id).unwrap());
        assert_eq!(now.state, was.state, "{id}: state");
        assert_eq!(now.reason, was.reason, "{id}: reason");
        assert_eq!(now.parked_until, was.parked_until, "{id}: parked_until");
        assert_eq!(
            now.upstream_model, was.upstream_model,
            "{id}: upstream_model"
        );
    }
    // The scanned provider's own leg is reconciled even though its
    // credential uses the openai_compatible protocol: the scan observed it,
    // and a free row leaves it active.
    let or_gemma = after.leg("or-gemma").unwrap();
    assert_eq!(or_gemma.state, LegState::Active);
    assert_ne!(
        or_gemma.observed_at,
        before.leg("or-gemma").unwrap().observed_at,
        "the scan must not skip an openai_compatible OpenRouter leg"
    );
}

/// A scan-parked leg, with its upstream model in the row, that the scan
/// parks for its own reason keeps the model; an event-driven park does not
/// inherit a prior timed park's end.
#[test]
fn a_scan_park_keeps_upstream_model_without_inheriting_a_timed_end() {
    let mut prior = LegRow::parked("kilo-glm", ParkReason::Gone, Some(at(86_400)), observed());
    prior.upstream_model = Some("z-ai/glm-4.5".into());
    let mut previous = LegStateFile::default();
    previous.leg.push(prior);
    let configured = vec![kilo_leg("kilo-glm", "z-ai/glm-4.5")];
    let (file, diff) = reconcile_with_diff(
        &configured,
        &[billed("z-ai/glm-4.5")],
        &previous,
        observed(),
    );
    let row = file.leg("kilo-glm").unwrap();
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.reason, Some(ParkReason::PaidNow));
    assert_eq!(
        row.upstream_model.as_deref(),
        Some("z-ai/glm-4.5"),
        "the upstream model in the row is kept"
    );
    assert_eq!(row.parked_until, None);
    assert!(
        diff.iter().any(|change| matches!(
            change,
            OverlayDiff::Parked {
                reason: ParkReason::PaidNow,
                ..
            }
        )),
        "the scan's park is still reported"
    );
}

/// An operator park is only lifted by the operator. Price changes cannot
/// replace it with `PaidNow`, and a later free price cannot then recover
/// what was never replaced; original reason and deadline survive.
#[test]
fn billed_to_free_scans_do_not_reopen_operator_parks() {
    for parked_until in [Some(at(3600)), None] {
        let mut previous = LegStateFile::default();
        previous.upsert_leg(LegRow::parked(
            "k-two",
            ParkReason::Manual,
            parked_until,
            observed(),
        ));
        let (after_billed, _) = reconcile_with_diff(
            &[kilo_leg("k-two", "x")],
            &[billed("x")],
            &previous,
            observed(),
        );
        let (after_free, _) = reconcile_with_diff(
            &[kilo_leg("k-two", "x")],
            &[free("x")],
            &after_billed,
            observed(),
        );
        let row = after_free.leg("k-two").expect("row");
        assert_eq!(row.state, LegState::Parked);
        assert_eq!(row.reason, Some(ParkReason::Manual));
        assert_eq!(row.parked_until, parked_until);
    }
}

/// The exact upstream id is the capacity ref. A row that differs only by
/// the free marker is a different catalog row: it neither keeps the exact
/// leg alive nor resurrects it. The scan parks the configured exact id
/// `gone`; whether the markerless row is itself worth adoption is a
/// separate reviewed-candidate decision.
#[test]
fn exact_free_id_marker_on_one_side_only_is_a_different_capacity_ref() {
    let empty = LegStateFile::default();
    for (leg_model, catalog_model) in [("x-1.2:free", "x-1.2"), ("x-1.2", "x-1.2:free")] {
        let configured = vec![kilo_leg("leg", leg_model)];
        let (file, diff) =
            reconcile_with_diff(&configured, &[free(catalog_model)], &empty, observed());
        let row = file.leg("leg").expect("leg row");
        assert_eq!(
            row.state,
            LegState::Parked,
            "{catalog_model} is not the exact upstream id {leg_model}"
        );
        assert_eq!(row.reason, Some(ParkReason::Gone), "{leg_model}");
        assert!(
            diff.iter().any(|change| matches!(
                change,
                OverlayDiff::Parked {
                    reason: ParkReason::Gone,
                    ..
                }
            )),
            "{leg_model} is gone, not substituted: {diff:?}"
        );
    }
    let exact = reconcile_with_diff(
        &[kilo_leg("leg", "x-1.2:free")],
        &[free("x-1.2:free")],
        &empty,
        observed(),
    )
    .0;
    assert_eq!(
        exact.leg("leg").unwrap().state,
        LegState::Active,
        "the exact free row is the leg's row"
    );
}

/// The catalog answers with JSON of an unknown shape (a maintenance page
/// that is not a catalog). The scan has no evidence, so a run that would
/// write the leg state fails and leaves the file as it was: no leg of the
/// provider is parked `gone`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_of_unknown_shape_changes_no_leg() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async move { r#"{"status":"maintenance"}"# }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    let config = dir.path().join("llmux.toml");
    let before = state_before_the_scan();
    std::fs::write(&leg_state, &before).unwrap();
    std::fs::write(&config, config_two_providers(dir.path())).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a failed read must not end as a successful scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Read the file back, as the server does on its next reload.
    let after = std::fs::read_to_string(&leg_state).unwrap();
    assert_eq!(after, before, "the state file is not rewritten");
    let after = llmux_types::LegStateFile::parse(&after).unwrap().0;
    let before = llmux_types::LegStateFile::parse(&before).unwrap().0;
    assert_eq!(
        after.leg("or-gemma").unwrap().state,
        LegState::Active,
        "an unknown catalog shape is not evidence that the scanned provider's model is gone"
    );
    for row in &before.leg {
        assert_eq!(
            after.leg(&row.id),
            Some(row),
            "{}: the scan had no evidence, so the row is as it was",
            row.id
        );
    }
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("returned an unknown shape"),
        "the scan says what came back: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An empty catalog is not proof that every model is gone. A writing scan
/// fails the read and leaves the runtime state byte-for-byte unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_catalog_read_changes_no_leg() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async move { r#"{"data":[]}"# }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    let config = dir.path().join("llmux.toml");
    let before = state_before_the_scan();
    std::fs::write(&leg_state, &before).unwrap();
    std::fs::write(&config, config_two_providers(dir.path())).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "an empty catalog must not end as a successful scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&leg_state).unwrap(),
        before,
        "the state file is not rewritten"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("returned an empty catalog"),
        "the scan says what came back: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn assert_malformed_id_catalog_changes_no_leg(body: &'static str) {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(move || async move { body }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    let config = dir.path().join("llmux.toml");
    let before = state_before_the_scan();
    std::fs::write(&leg_state, &before).unwrap();
    std::fs::write(&config, config_two_providers(dir.path())).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a catalog without a usable id must not end as a successful scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&leg_state).unwrap(),
        before,
        "the state file is not rewritten"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("returned an empty catalog"),
        "the scan says the catalog has no usable row: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_string_id_catalog_read_changes_no_leg() {
    assert_malformed_id_catalog_changes_no_leg(r#"{"data":[{"id":""}]}"#).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whitespace_only_id_catalog_read_changes_no_leg() {
    assert_malformed_id_catalog_changes_no_leg(r#"{"data":[{"id":" \t\n"}]}"#).await;
}

/// A leg the operator routes as billed stays active when the catalog
/// agrees that it costs money: the scan only parks a free leg that
/// started billing.
#[test]
fn a_billed_leg_the_catalog_bills_stays_active() {
    let (file, diff) = reconcile_with_diff(
        &[configured("paid", "openai/gpt-5", Billing::Billed)],
        &[billed("openai/gpt-5")],
        &LegStateFile::default(),
        observed(),
    );
    let leg = file.leg("paid").expect("row");
    assert_eq!(leg.state, LegState::Active, "a billed leg is not parked");
    assert_eq!(leg.reason, None);
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Parked { .. })),
        "no park is reported"
    );
}

/// The catalog lists the paid id before its `:free` twin. The free leg
/// follows the row that matches its own price tag, not the first row of
/// the model.
#[test]
fn a_free_leg_follows_the_free_row_of_a_model_listed_billed_first() {
    let (file, diff) = reconcile_with_diff(
        &[kilo_leg("leg", "x:free")],
        &[billed("x"), free("x:free")],
        &LegStateFile::default(),
        observed(),
    );
    let leg = file.leg("leg").expect("row");
    assert_eq!(leg.state, LegState::Active, "the free leg stays active");
    assert_eq!(leg.reason, None);
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Parked { .. })),
        "the billed row of the paid id is not the leg's"
    );
}

/// Only the operator lifts a manual, subscription-only or allowance park.
/// A free catalog row is the recovery signal of `gone`, `paid_now` and
/// `expired` alone, as `ParkReason::recovery_signal` says.
#[test]
fn a_free_row_does_not_lift_an_operator_park() {
    for reason in [
        ParkReason::Manual,
        ParkReason::SubscriptionOnly,
        ParkReason::Allowance,
    ] {
        let (file, diff) = reconcile_with_diff(
            &[kilo_leg("leg", "x")],
            &[free("x")],
            &parked("leg", reason),
            observed(),
        );
        let leg = file.leg("leg").expect("row");
        assert_eq!(leg.state, LegState::Parked, "{reason:?} stays parked");
        assert_eq!(leg.reason, Some(reason), "{reason:?} keeps its reason");
        assert!(
            !diff
                .iter()
                .any(|change| matches!(change, OverlayDiff::Recovered { .. })),
            "{reason:?} is not reported as recovered"
        );
    }
}

/// An id that left the catalog is `gone` for a leg the scan parked. A leg
/// the operator parked (`manual`, `subscription_only`, `allowance`) keeps
/// its reason and its end: the scan neither lifts those parks (D7) nor
/// writes over them.
#[test]
fn a_gone_id_does_not_write_over_an_operator_park() {
    for reason in [
        ParkReason::Manual,
        ParkReason::SubscriptionOnly,
        ParkReason::Allowance,
    ] {
        let mut before = parked("leg", reason);
        before.leg[0].parked_until = Some(at(86_400));
        let (file, diff) = reconcile_with_diff(&[kilo_leg("leg", "x")], &[], &before, observed());
        assert_eq!(
            file.leg("leg"),
            before.leg("leg"),
            "{reason:?}: the operator's park is the row, as it was"
        );
        assert!(
            diff.is_empty(),
            "{reason:?}: nothing is reported for a row that did not change"
        );
    }
}

/// A scan row that states no free end says nothing about it: the free
/// end already recorded for the leg stays, on every park the scan writes.
#[test]
fn a_park_from_a_row_without_a_free_end_keeps_the_legs_free_end() {
    // The leg is active and its free end is known from an earlier scan.
    let before = reconcile(
        &[kilo_leg("leg", "x")],
        &[free_until(free("x"), at(3_600), "expiration_date")],
        &LegStateFile::default(),
        observed(),
    );
    assert_eq!(before.leg("leg").unwrap().free_until, Some(at(3_600)));
    let cases: Vec<(&str, Vec<ScanRow>, ParkReason)> = vec![
        ("gone", Vec::new(), ParkReason::Gone),
        ("paid_now", vec![billed("x")], ParkReason::PaidNow),
        (
            "balance_402",
            {
                let mut r = billed("x");
                r.park_reason = Some(ScanParkReason::Balance402);
                vec![r]
            },
            ParkReason::Balance402,
        ),
        (
            "unavailable",
            vec![scan_row("x", ProbeVerdict::Unavailable("404".into()))],
            ParkReason::Gone,
        ),
    ];
    for (name, scan, reason) in cases {
        let (file, _) = reconcile_with_diff(&[kilo_leg("leg", "x")], &scan, &before, observed());
        let leg = file.leg("leg").expect("row");
        assert_eq!(leg.reason, Some(reason), "{name}: the park is written");
        assert_eq!(
            leg.free_until,
            Some(at(3_600)),
            "{name}: the free end already known is kept"
        );
        assert_eq!(
            leg.free_until_source.as_deref(),
            Some("expiration_date"),
            "{name}"
        );
    }
}

/// A leg parked by the operator, whose free end has passed, then scanned
/// with a row that states no end. The row says nothing about the end, so
/// the scan has no fact to act on: the operator's park stays as it was.
#[test]
fn a_row_without_a_free_end_does_not_expire_an_operator_park() {
    for reason in [
        ParkReason::Manual,
        ParkReason::SubscriptionOnly,
        ParkReason::Allowance,
    ] {
        let mut before = parked("leg", reason);
        before.leg[0].parked_until = Some(at(86_400));
        before.leg[0].free_until = Some(observed() - Duration::from_secs(1));
        before.leg[0].free_until_source = Some("expiration_date".into());
        let (file, diff) =
            reconcile_with_diff(&[kilo_leg("leg", "x")], &[free("x")], &before, observed());
        assert_eq!(
            file.leg("leg"),
            before.leg("leg"),
            "{reason:?}: the operator's park is the row, as it was"
        );
        assert!(diff.is_empty(), "{reason:?}: nothing changed: {diff:?}");
    }
}

/// A billed leg whose recorded free end has passed, scanned with a billed
/// row that states no end. The leg is priced as the operator routes it
/// and stays active: an end the row does not state cannot park it.
#[test]
fn a_row_without_a_free_end_does_not_expire_a_billed_leg() {
    let mut before = LegStateFile::default();
    let mut row = LegRow::parked("leg", ParkReason::Expired, None, observed());
    row.state = LegState::Active;
    row.reason = None;
    row.free_until = Some(observed() - Duration::from_secs(1));
    row.free_until_source = Some("expiration_date".into());
    before.upsert_leg(row);
    let (file, diff) = reconcile_with_diff(
        &[configured("leg", "x", Billing::Billed)],
        &[billed("x")],
        &before,
        observed(),
    );
    let leg = file.leg("leg").expect("row");
    assert_eq!(leg.state, LegState::Active, "a billed leg stays routable");
    assert_eq!(leg.reason, None);
    assert_eq!(
        leg.free_until,
        Some(observed() - Duration::from_secs(1)),
        "the recorded end is kept, not rewritten"
    );
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Parked { .. })),
        "no park is reported: {diff:?}"
    );
}

/// The server parks a deployment until the `parked_until` of a parked row
/// in its leg state file. A row that states no free end must not write an
/// `expired` park, or that past end would hold the leg whatever a later
/// config says.
#[test]
fn a_row_without_a_free_end_writes_no_expired_park() {
    let mut before = LegStateFile::default();
    let mut row = LegRow::parked("leg", ParkReason::Expired, None, observed());
    row.state = LegState::Active;
    row.reason = None;
    row.free_until = Some(observed() - Duration::from_secs(1));
    before.upsert_leg(row);
    let (file, diff) =
        reconcile_with_diff(&[kilo_leg("leg", "x")], &[free("x")], &before, observed());
    let leg = file.leg("leg").expect("row");
    assert_ne!(
        leg.state,
        LegState::Parked,
        "no park from a row with no end"
    );
    assert_ne!(leg.reason, Some(ParkReason::Expired));
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Parked { .. })),
        "no park is reported: {diff:?}"
    );
}

/// A billed leg that already has a state row still becomes a correction
/// candidate when the catalog prices it at zero. The row's existence is
/// not evidence that the operator reviewed the price change.
#[test]
fn a_billed_leg_with_a_prior_row_priced_at_zero_is_a_correction_candidate() {
    let mut previous = LegStateFile::default();
    previous.upsert_leg(LegRow {
        id: "paid".into(),
        state: LegState::Active,
        reason: None,
        park_cause: None,
        drift_cause: None,
        parked_until: None,
        free_until: None,
        free_until_source: None,
        upstream_model: Some("openai/gpt-oss-120b".into()),
        credential: None,
        quarantine: false,
        missing_model_park: false,
        observed_at: observed(),
    });
    let (file, diff) = reconcile_with_diff(
        &[configured("paid", "openai/gpt-oss-120b", Billing::Billed)],
        &[free("openai/gpt-oss-120b")],
        &previous,
        observed(),
    );
    let leg = file.leg("paid").expect("row");
    assert_eq!(leg.state, LegState::Candidate);
    assert_eq!(leg.reason, Some(ParkReason::CorrectionToFree));
    assert!(
        diff.contains(&OverlayDiff::Candidate {
            id: "paid".into(),
            reason: ParkReason::CorrectionToFree,
        }),
        "{diff:?}"
    );
}

/// A billed leg already parked `paid_now` does not recover straight to
/// active when the price returns to zero: the price correction is review
/// input, so the row becomes a correction candidate instead.
#[test]
fn a_billed_leg_parked_paid_now_priced_at_zero_is_a_correction_candidate() {
    let mut previous = LegStateFile::default();
    previous.upsert_leg(LegRow::parked(
        "paid",
        ParkReason::PaidNow,
        None,
        observed(),
    ));
    let (file, diff) = reconcile_with_diff(
        &[configured("paid", "openai/gpt-oss-120b", Billing::Billed)],
        &[free("openai/gpt-oss-120b")],
        &previous,
        observed(),
    );
    let leg = file.leg("paid").expect("row");
    assert_eq!(leg.state, LegState::Candidate);
    assert_eq!(leg.reason, Some(ParkReason::CorrectionToFree));
    assert!(
        !diff
            .iter()
            .any(|change| matches!(change, OverlayDiff::Recovered { .. })),
        "a correction is not a recovery: {diff:?}"
    );
}

/// An adoption diff is not written as an out-of-range candidate row: the
/// substitution judgment already says the id is inside the range, so that
/// reason would contradict the diff. The operator acts on the adoption
/// diff; no state row is invented for it.
#[test]
fn an_adoption_candidate_is_not_written_with_an_out_of_range_reason() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![
        free("recursive/flint-v1.1"),
        free("recursive/flint-v1.1-fast:free"),
    ];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert!(
        diff.contains(&OverlayDiff::Adopt {
            id: "recursive/flint-v1.1-fast:free".into(),
            for_leg: "kilo-flint-1-1".into(),
        }),
        "{diff:?}"
    );
    assert_eq!(
        file.leg("recursive/flint-v1.1-fast:free"),
        None,
        "no row says the adoptable id is out of range"
    );
}

/// Experlabs' promotion page is a partial scan: it names only promoted
/// ids, not the provider's whole catalog. An id missing from that page is
/// therefore not evidence that the configured leg is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_experlabs_promo_scan_does_not_park_missing_legs_gone() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(
        axum::Router::new()
            .route(
                "/models",
                axum::routing::get(|| async { r#"{"promotion":"Free as promoted-only:free"}"# }),
            )
            .route(
                "/v1/models",
                axum::routing::get(|| async { r#"{"data":[]}"# }),
            ),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "xp-key"
kind = "api_key"
provider = "experlabs"
key = "{keyref}"

[[models]]
name = "alpha"
[[models.deployments]]
id = "xp-alpha"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "configured-alpha:free"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "experlabs"])
        .arg("--scan-page-url")
        .arg(format!("{}/models", server.url()))
        .arg("--scan-probe-base")
        .arg(format!("{}/v1", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
    if let Some(row) = after.leg("xp-alpha") {
        assert_ne!(row.state, LegState::Parked, "a partial scan is not absence");
        assert_ne!(row.reason, Some(ParkReason::Gone));
    }
}

/// `--leg-state` alone is a read-only scan: an unreadable catalog is a
/// warning and a failed scan result, not a write error. Only a run asked
/// to rewrite the state file (`--scan-config` as well) fails on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_leg_state_scan_tolerates_an_unreadable_catalog() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async move { r#"{"status":"maintenance"}"# }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    let before = state_before_the_scan();
    std::fs::write(&leg_state, &before).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "read-only scan must not fail as a write run: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&leg_state).unwrap(),
        before,
        "the state file is not rewritten"
    );
}

/// A catalog response that was read but not recognized still starts the
/// scan interval: the provider was contacted, so the timer must not retry
/// it on every tick merely because the rows were unusable.
/// `--scan-credential` scopes account probes, not public catalog pricing:
/// two keys on the same offer see the same price change; only probe-only
/// parks are limited to the named key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_credential_does_not_hide_shared_catalog_price_changes() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async {
            r#"{"data":[{"id":"hy4-flash","pricing":{"free":false}}]}"#
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    let legs: String = ["k-one", "k-two"]
        .iter()
        .map(|cred| {
            format!(
                r#"
[[models.deployments]]
id = "leg-{cred}"
credential = "{cred}"
base_url = "https://api.kenari.dev/v1"
upstream_model = "hy4-flash"
billing = "free"
"#
            )
        })
        .collect();
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "k-one"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[credentials]]
id = "k-two"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
{legs}"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "kenari"])
        .arg("--scan-page-url")
        .arg(format!("{}/v1/models", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .arg("--scan-credential")
        .arg("k-one")
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
    for id in ["leg-k-one", "leg-k-two"] {
        let row = after.leg(id).expect("row");
        assert_eq!(row.state, LegState::Parked, "{id}");
        assert_eq!(row.reason, Some(ParkReason::PaidNow), "{id}");
    }
}

/// A complete scan that lists another id parks the absent id `gone`; a
/// later complete scan that lists the id again clears it. Confirmed relisting
/// is recovery evidence, and `Unknown` price is not a reason to keep a
/// catalog park. An empty catalog is a read failure, so it cannot park here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relisted_no_signal_model_recovers_gone_on_a_complete_scan() {
    use llmux_testkit::TestServer;
    let body = std::sync::Arc::new(std::sync::Mutex::new(
        r#"{"data":[{"id":"another-model"}]}"#.to_string(),
    ));
    let body_for_route = std::sync::Arc::clone(&body);
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = std::sync::Arc::clone(&body_for_route);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "https://100milionseek.com/v1"
upstream_model = "deepseek-v4.1-flash-free"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let run = || {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", "100milionseek"])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run();
    let parked = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let row = parked.leg("serving-leg").expect("row");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.reason, Some(ParkReason::Gone));
    *body.lock().unwrap() = r#"{"data":[{"id":"deepseek-v4.1-flash-free"}]}"#.to_string();
    run();
    let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let row = after.leg("serving-leg").expect("row");
    assert_eq!(row.state, LegState::Active, "relisting lifts `gone`");
    assert_eq!(row.reason, None);
}

/// An unrecognized read does not park anything; this test pins that a
/// failed read stays a failure while a recognized empty catalog can prove
/// absence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrecognized_catalog_read_records_the_scan_time() {
    use llmux_testkit::TestServer;
    let server = TestServer::start(axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async move { r#"{"status":"maintenance"}"# }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let last_read = dir.path().join("scan-read.toml");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--scan-min-interval")
        .arg("900")
        .arg("--scan-last-read")
        .arg(&last_read)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded =
        std::fs::read_to_string(&last_read).expect("the completed catalog read records its time");
    assert!(recorded.contains("openrouter"), "{recorded}");
}

/// A config-only free end is enforced by the runtime's expiry reader; the
/// scan must not persist a second, independent `expired` park for it. The
/// provider row states no end, so the scan has no expiry evidence of its own.
#[test]
fn a_config_only_free_end_does_not_write_an_expired_park() {
    let mut leg = kilo_leg("kilo-gpt-5", "openai/gpt-5");
    leg.free_until = Some(observed() - Duration::from_secs(1));
    let (file, diff) = reconcile_with_diff(
        &[leg],
        &[free("openai/gpt-5")],
        &LegStateFile::default(),
        observed(),
    );
    let row = file.leg("kilo-gpt-5").expect("row");
    assert_ne!(
        row.state,
        LegState::Parked,
        "config expiry is not a scan park"
    );
    assert_ne!(row.reason, Some(ParkReason::Expired));
    assert!(
        !diff.iter().any(|change| matches!(
            change,
            OverlayDiff::Parked {
                reason: ParkReason::Expired,
                ..
            }
        )),
        "the scan must not persist config-only expiry: {diff:?}"
    );
}

/// Compatibility cleanup for rows written before that rule: a config-only
/// expired park carries no provider-stated end. Once the config override is
/// removed, an undated free row may clear that legacy row. An undated row
/// still must not clear an expired park that carries provider-stated expiry
/// evidence (covered above).
#[test]
fn removing_a_config_only_end_leaves_no_expired_park_to_recover() {
    let mut leg = kilo_leg("leg", "x");
    leg.free_until = Some(observed() - Duration::from_secs(1));
    let (before, _) =
        reconcile_with_diff(&[leg], &[free("x")], &LegStateFile::default(), observed());
    let (file, _) = reconcile_with_diff(&[kilo_leg("leg", "x")], &[free("x")], &before, observed());
    let row = file.leg("leg").expect("row");
    assert_eq!(row.state, LegState::Active);
    assert_eq!(row.reason, None);
}

/// Scope account-specific evidence without hiding shared pricing.
#[test]
fn one_accounts_402_does_not_bill_another_account() {
    let mut row = free("x");
    row.verdict = Some(ProbeVerdict::Billed);
    row.park_reason = Some(ScanParkReason::Balance402);
    let (file, _) = reconcile_with_diff(
        &[
            ConfiguredLeg {
                probe_scope: true,
                ..kilo_leg("k-one", "x")
            },
            ConfiguredLeg {
                probe_scope: false,
                ..kilo_leg("k-two", "x")
            },
        ],
        &[row],
        &LegStateFile::default(),
        observed(),
    );
    assert_eq!(
        file.leg("k-one").unwrap().reason,
        Some(ParkReason::Balance402)
    );
    assert_eq!(file.leg("k-two").unwrap().state, LegState::Active);
    assert_eq!(file.leg("k-two").unwrap().reason, None);
}

#[test]
fn shared_price_does_not_erase_another_accounts_balance_cooldown() {
    let mut previous = LegStateFile::default();
    previous.upsert_leg(LegRow::parked(
        "k-two",
        ParkReason::Balance402,
        Some(at(3600)),
        observed(),
    ));
    let (file, _) = reconcile_with_diff(
        &[
            ConfiguredLeg {
                probe_scope: true,
                ..kilo_leg("k-one", "x")
            },
            ConfiguredLeg {
                probe_scope: false,
                ..kilo_leg("k-two", "x")
            },
        ],
        &[free("x")],
        &previous,
        observed(),
    );
    let row = file.leg("k-two").expect("row");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.reason, Some(ParkReason::Balance402));
    assert_eq!(row.parked_until, Some(at(3600)));
}

/// `CorrectionToFree` is for a leg the operator marked `Billed`. Included
/// capacity is already a flat-rate/free-serving lane, so a zero-price catalog
/// row is not a billing correction; and an unexpired operational 5xx cooldown
/// is never review noise for the scan to erase.
#[test]
fn a_free_row_neither_corrects_included_capacity_nor_erases_a_live_5xx_cooldown() {
    for (reason, parked_until) in [
        (Some(ParkReason::Server5xx), Some(at(3600))),
        (None, Some(at(3600))),
    ] {
        let mut row = LegRow::parked("included", ParkReason::Server5xx, parked_until, observed());
        row.reason = reason;
        let mut previous = LegStateFile::default();
        previous.upsert_leg(row);
        let (file, diff) = reconcile_with_diff(
            &[configured("included", "x", Billing::Included)],
            &[free("x")],
            &previous,
            observed(),
        );
        let row = file.leg("included").expect("row");
        assert_eq!(row.state, LegState::Parked, "the cooldown survives");
        assert_eq!(row.parked_until, Some(at(3600)));
        assert_ne!(row.reason, Some(ParkReason::CorrectionToFree));
        assert!(
            !diff.iter().any(|change| matches!(
                change,
                OverlayDiff::Candidate {
                    reason: ParkReason::CorrectionToFree,
                    ..
                }
            )),
            "no correction candidate replaces the cooldown: {diff:?}"
        );
    }

    let (file, diff) = reconcile_with_diff(
        &[configured("included", "x", Billing::Included)],
        &[free("x")],
        &LegStateFile::default(),
        observed(),
    );
    let row = file.leg("included").expect("row");
    assert_eq!(
        row.state,
        LegState::Active,
        "included capacity needs no correction"
    );
    assert_ne!(row.reason, Some(ParkReason::CorrectionToFree));
    assert!(
        !diff.iter().any(|change| matches!(
            change,
            OverlayDiff::Candidate {
                reason: ParkReason::CorrectionToFree,
                ..
            }
        )),
        "{diff:?}"
    );
}

/// When the catalog price returns to billed, the correction marker written
/// while it was priced at zero is stale review input. The row returns to
/// active instead of advertising a correction that no longer exists.
#[test]
fn a_billed_verdict_clears_a_prior_correction_to_free_candidate() {
    let mut previous = LegStateFile::default();
    previous.upsert_leg(LegRow::candidate(
        "paid",
        ParkReason::CorrectionToFree,
        observed(),
    ));
    let (file, diff) = reconcile_with_diff(
        &[configured("paid", "openai/gpt-oss-120b", Billing::Billed)],
        &[billed("openai/gpt-oss-120b")],
        &previous,
        observed(),
    );
    let row = file.leg("paid").expect("row");
    assert_eq!(row.state, LegState::Active);
    assert_eq!(row.reason, None);
    assert!(
        diff.contains(&OverlayDiff::Recovered { id: "paid".into() }),
        "{diff:?}"
    );
}

/// Kenari and 100milionseek serve deployments on hosts different from their
/// catalog URLs. The scan's service matching must include those reviewed
/// serving hosts, or a complete catalog read that omits the deployment cannot
/// park it. An empty catalog is a read failure and proves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serving_host_aliases_are_scanned_for_kenari_and_100milionseek() {
    use llmux_testkit::TestServer;
    for (provider, serving, upstream) in [
        ("kenari", "https://api.kenari.dev/v1", "hy4-flash:free"),
        (
            "100milionseek",
            "https://100milionseek.com/v1",
            "deepseek-v4.1-flash-free",
        ),
    ] {
        let server = TestServer::start(axum::Router::new().route(
            "/v1/models",
            axum::routing::get(|| async {
                r#"{"data":[{"id":"another-model","pricing":{"free":false}}]}"#
            }),
        ))
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("synthetic-key");
        std::fs::write(&key, "synthetic").unwrap();
        let keyref = format!("file:{}", key.display());
        let config = dir.path().join("llmux.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "{serving}"
upstream_model = "{upstream}"
billing = "free"
"#
            ),
        )
        .unwrap();
        let leg_state = dir.path().join("llmux-leg-state.toml");
        std::fs::write(&leg_state, "").unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", provider])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{provider}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
        let row = after
            .leg("serving-leg")
            .unwrap_or_else(|| panic!("{provider}: the serving-host deployment was scanned"));
        assert_eq!(row.state, LegState::Parked, "{provider}");
        assert_eq!(row.reason, Some(ParkReason::Gone), "{provider}");
    }
}

/// An Experlabs probe is made with exactly one account key. Its 402 is
/// evidence about that credential, not about every deployment of the same
/// model under other credentials.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_experlabs_probe_result_is_scoped_to_the_named_credential() {
    use axum::{http::StatusCode, response::Json, routing::post};
    use llmux_testkit::TestServer;
    let server = TestServer::start(
        axum::Router::new()
            .route(
                "/models",
                axum::routing::get(|| async { r#"{"promotion":"Free as promoted-only:free"}"# }),
            )
            .route(
                "/v1/models",
                axum::routing::get(|| async { r#"{"data":[]}"# }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(serde_json::json!({"error":{"message":"subscription required"}})),
                    )
                }),
            ),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "xp-key-one"
kind = "api_key"
provider = "experlabs"
key = "{keyref}"

[[credentials]]
id = "xp-key-two"
kind = "api_key"
provider = "experlabs"
key = "{keyref}"

[[models]]
name = "promoted"
[[models.deployments]]
id = "xp-one"
credential = "xp-key-one"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "promoted-only:free"
billing = "free"

[[models.deployments]]
id = "xp-two"
credential = "xp-key-two"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "promoted-only:free"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "experlabs"])
        .arg("--scan-page-url")
        .arg(format!("{}/models", server.url()))
        .arg("--scan-probe-base")
        .arg(format!("{}/v1", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .arg("--scan-credential")
        .arg("xp-key-one")
        .arg("--leg-state")
        .arg(&leg_state)
        .arg("--scan-config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let probed = after.leg("xp-one").expect("the probed credential's row");
    assert_eq!(probed.state, LegState::Parked);
    assert_eq!(probed.reason, Some(ParkReason::SubscriptionOnly));
    let other = after.leg("xp-two").expect("the other credential's row");
    assert_ne!(
        other.state,
        LegState::Parked,
        "one key's 402 is not the other key's"
    );
    assert_ne!(other.reason, Some(ParkReason::SubscriptionOnly));
}

/// Loopback XPLabs metadata for the bare-flash entitlement scan. `entitled`
/// stands for the catalog row's current-plan discount; the chat counter must
/// stay at zero because entitlement evidence is metadata, never a probe.
async fn xplabs_entitlement_fixture() -> (
    llmux_testkit::TestServer,
    std::sync::Arc<std::sync::Mutex<bool>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use axum::{response::Json, routing::get, routing::post};
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    let entitled = Arc::new(Mutex::new(false));
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let credit_auth = Arc::new(Mutex::new(Vec::new()));

    let entitled_for_discounts = Arc::clone(&entitled);
    let chat_for_probe = Arc::clone(&chat_calls);
    let auth_for_credits = Arc::clone(&credit_auth);
    let server = llmux_testkit::TestServer::start(
        axum::Router::new()
            .route(
                "/models",
                get(|| async { r#"{"promotion":"no current free promotion"}"# }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    r#"{"data":[{"id":"deepseek-v4.1-flash"},{"id":"deepseek-v4.1-flash-1017"}]}"#
                }),
            )
            .route(
                "/api/v1/credits",
                get(move |headers: axum::http::HeaderMap| {
                    let auth_for_credits = Arc::clone(&auth_for_credits);
                    async move {
                        let authorization = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        auth_for_credits.lock().unwrap().push(authorization);
                        Json(json!({
                            "data": {
                                "plan": {
                                    "tier": "free",
                                    "free_core": {
                                        "models": [
                                            {"slug": "clef"},
                                            {"slug": "deepseek-v4.1-flash-1017"},
                                            {"slug": "gpt-6-luna"},
                                            {"slug": "jev-latest"}
                                        ]
                                    }
                                },
                                "included_models": [],
                                "continue_on_credits": false,
                                "total_credits": 1.0,
                                "total_usage": 1.003299744
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/plan-discounts",
                get(move || {
                    let entitled = Arc::clone(&entitled_for_discounts);
                    async move {
                        let flash_free = if *entitled.lock().unwrap() { 100.0 } else { 0.0 };
                        Json(json!({
                            "models": [
                                {"slug":"deepseek-v4.1-flash","free":flash_free,"pro":50.0,"max":75.0,"ultra":100.0},
                                {"slug":"deepseek-v4.1-flash-1017","free":0.0,"pro":100.0,"max":100.0,"ultra":100.0}
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let chat_calls = Arc::clone(&chat_for_probe);
                    async move {
                        chat_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"id":"probe","object":"chat.completion","choices":[]}))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    (server, entitled, chat_calls, credit_auth)
}

/// The bare XPLabs flash upstream is not hard-free merely because the importer
/// once reviewed it: it serves only while the account's metadata says this plan
/// receives it at zero marginal cost. The normal and fast deployments share the
/// exact bare upstream id, so one evidence row must park and recover both;
/// `deepseek-v4.1-flash-1017` is a different exact id and must never be caught
/// by that row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xplabs_bare_flash_follows_entitlement_loss_and_return_without_a_probe() {
    use std::sync::atomic::Ordering;

    let (server, entitled, chat_calls, credit_auth) = xplabs_entitlement_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let scan_key = dir.path().join("scan-key");
    std::fs::write(&scan_key, "synthetic-xplabs-scan\n").unwrap();
    let provider_key = dir.path().join("provider-key");
    std::fs::write(&provider_key, "synthetic-xplabs-provider\n").unwrap();
    let keyref = format!("file:{}", provider_key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "xp-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "deepseek-v4.1-flash"
[[models.deployments]]
id = "deepseek-v4.1-flash-0"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "deepseek-v4.1-flash"
priority = 0
billing = "free"

[[models]]
name = "deepseek-v4.1-flash-fast"
[[models.deployments]]
id = "deepseek-v4.1-flash-fast-1"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "deepseek-v4.1-flash"
priority = 1
billing = "free"

[[models]]
name = "experlabs/deepseek-v4.1-flash"
[[models.deployments]]
id = "experlabs-deepseek-v4.1-flash-0"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "deepseek-v4.1-flash"
priority = 0
billing = "free"

[[models]]
name = "deepseek-v4.1-flash-1017"
[[models.deployments]]
id = "deepseek-v4.1-flash-1017-0"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "deepseek-v4.1-flash-1017"
priority = 0
billing = "free"

[[models]]
name = "gpt-6-luna"
[[models.deployments]]
id = "gpt-6-luna-0"
credential = "xp-key"
base_url = "https://api.experientiallabs.ai/v1"
upstream_model = "gpt-6-luna"
priority = 0
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();

    let run_scan = |use_scan_key_file: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"));
        command
            .args(["--scan-free", "experlabs"])
            .arg("--scan-page-url")
            .arg(format!("{}/models", server.url()))
            .arg("--scan-probe-base")
            .arg(format!("{}/v1", server.url()))
            .arg("--scan-metadata-only");
        if use_scan_key_file {
            command.arg("--scan-key-file").arg(&scan_key);
        }
        let out = command
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    fn flash_rows(file: &LegStateFile) -> Vec<&LegRow> {
        [
            "deepseek-v4.1-flash-0",
            "deepseek-v4.1-flash-fast-1",
            "experlabs-deepseek-v4.1-flash-0",
        ]
        .iter()
        .map(|id| {
            file.leg(id)
                .unwrap_or_else(|| panic!("missing row for {id}"))
        })
        .collect()
    }
    let assert_1017_not_parked = |file: &LegStateFile| {
        let row = file.leg("deepseek-v4.1-flash-1017-0");
        assert!(
            row.is_none_or(|row| row.state != LegState::Parked),
            "1017 must never inherit the bare flash entitlement decision: {row:?}"
        );
    };

    // Entitlement absent from the start: every exact bare-flash leg parks as
    // paid_now, with no probe and no effect on 1017.
    run_scan(true);
    let initial = LegStateFile::load(&leg_state).unwrap();
    for row in flash_rows(&initial) {
        assert_eq!(row.state, LegState::Parked, "{row:?}");
        assert_eq!(row.reason, Some(ParkReason::PaidNow), "{row:?}");
    }
    assert_1017_not_parked(&initial);
    assert_ne!(
        initial.leg("gpt-6-luna-0").map(|row| row.state),
        Some(LegState::Parked),
        "a model the account metadata directly includes stays out of the flash park"
    );

    // The catalog/entitlement evidence returns: the same exact legs recover,
    // whatever customer-facing name they carry; no `:free` twin or model rewrite
    // is involved.
    *entitled.lock().unwrap() = true;
    run_scan(false);
    let restored = LegStateFile::load(&leg_state).unwrap();
    for row in flash_rows(&restored) {
        assert_eq!(row.state, LegState::Active, "{row:?}");
        assert_eq!(row.reason, None, "{row:?}");
    }
    assert_1017_not_parked(&restored);

    // Losing the entitlement parks the same legs again.
    *entitled.lock().unwrap() = false;
    run_scan(true);
    let lost = LegStateFile::load(&leg_state).unwrap();
    for row in flash_rows(&lost) {
        assert_eq!(row.state, LegState::Parked, "{row:?}");
        assert_eq!(row.reason, Some(ParkReason::PaidNow), "{row:?}");
    }
    assert_1017_not_parked(&lost);
    assert_eq!(
        lost.leg("experlabs-deepseek-v4.1-flash-0")
            .map(|row| row.state),
        Some(LegState::Parked),
        "an adjacent alias of the same upstream spelling is inside this guard"
    );

    assert_eq!(
        chat_calls.load(Ordering::SeqCst),
        0,
        "entitlement evidence must be metadata only; no chat-completion probe"
    );
    assert_eq!(
        credit_auth.lock().unwrap().as_slice(),
        [
            "Bearer synthetic-xplabs-scan",
            "Bearer synthetic-xplabs-provider",
            "Bearer synthetic-xplabs-scan"
        ],
        "an explicit scan key wins, and without one the scan uses the target leg's configured credential"
    );
}

/// Tiny nonzero scalar prices must not look like a free recovery. Positive
/// tiny evidence keeps a `paid_now` park because the row is billed; negative
/// tiny evidence keeps it because the row is unknown. Valid zero evidence is
/// the control that does revive the leg.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr358_tiny_decimal_scalar_prices_do_not_revive_a_paid_now_leg() {
    use llmux_testkit::TestServer;

    let positive_normal =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0.1}}]}"#.to_owned();
    let body = std::sync::Arc::new(std::sync::Mutex::new(positive_normal.clone()));
    let route_body = std::sync::Arc::clone(&body);
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = std::sync::Arc::clone(&route_body);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "https://api.kenari.dev/v1"
upstream_model = "scalar-price-model"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let scan = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", "kenari"])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap()
    };
    let parked_paid_now = || {
        let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
        let row = state.leg("serving-leg").expect("serving-leg row");
        row.state == LegState::Parked && row.reason == Some(ParkReason::PaidNow)
    };

    let out = scan();
    assert!(
        out.status.success(),
        "initial park: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(parked_paid_now(), "the ordinary positive price must park");

    let catalog = |pricing: String| {
        format!(r#"{{"data":[{{"id":"scalar-price-model","pricing":{pricing}}}]}}"#)
    };
    let mut cases: Vec<(String, String)> = Vec::new();
    for (index, key) in [
        "input",
        "output",
        "prompt",
        "completion",
        "cache_read",
        "cache_write",
    ]
    .iter()
    .enumerate()
    {
        let magnitude = if index % 2 == 0 { "1e-999" } else { "1e-324" };
        for (sign, label) in [("", "positive"), ("-", "negative")] {
            cases.push((
                format!("{label} tiny numeric {key}"),
                catalog(format!(r#"{{"free":true,"{key}":{sign}{magnitude}}}"#)),
            ));
        }
    }
    cases.push((
        "positive tiny string prices".to_owned(),
        catalog(
            r#"{"free":true,"input":"1e-999","output":"1e-324","prompt":"1e-999","completion":"1e-324","cache_read":"1e-999","cache_write":"1e-324"}"#
                .to_owned(),
        ),
    ));
    cases.push((
        "negative tiny string prices".to_owned(),
        catalog(
            r#"{"free":true,"input":"-1e-999","output":"-1e-324","prompt":"-1e-999","completion":"-1e-324","cache_read":"-1e-999","cache_write":"-1e-324"}"#
                .to_owned(),
        ),
    ));
    let mut failures = Vec::new();
    for (name, catalog) in cases {
        *body.lock().unwrap() = positive_normal.clone();
        let out = scan();
        assert!(
            out.status.success(),
            "{name} repark: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            parked_paid_now(),
            "{name}: the ordinary positive repark failed"
        );
        *body.lock().unwrap() = catalog;
        let out = scan();
        assert!(
            out.status.success(),
            "{name} scan: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !parked_paid_now() {
            failures.push(format!("{name}: the paid_now park did not survive"));
        }
    }

    *body.lock().unwrap() = r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0e999,"output":-0,"prompt":"0e999","completion":"-0.0","cache_read":0,"cache_write":"0"}}]}"#.to_owned();
    let out = scan();
    assert!(
        out.status.success(),
        "zero control: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
    assert_eq!(
        state.leg("serving-leg").expect("serving-leg row").state,
        LegState::Active,
        "zero control must revive the leg"
    );
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// A malformed number spelling is not price evidence. `0e1.0` is invalid JSON;
/// the parked `paid_now` leg must stay parked because the scan fails before it
/// writes any leg state, not revive on a truncated `0e1` prefix read as 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr358_malformed_number_price_does_not_revive_a_paid_now_leg() {
    use llmux_testkit::TestServer;

    let positive_normal =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0.1}}]}"#.to_owned();
    let body = std::sync::Arc::new(std::sync::Mutex::new(positive_normal.clone()));
    let route_body = std::sync::Arc::clone(&body);
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = std::sync::Arc::clone(&route_body);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "https://api.kenari.dev/v1"
upstream_model = "scalar-price-model"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let scan = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", "kenari"])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap()
    };
    let parked_paid_now = || {
        let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
        let row = state.leg("serving-leg").expect("serving-leg row");
        row.state == LegState::Parked && row.reason == Some(ParkReason::PaidNow)
    };

    let out = scan();
    assert!(
        out.status.success(),
        "initial park: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(parked_paid_now(), "the ordinary positive price must park");

    *body.lock().unwrap() =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0e1.0,"output":0}}]}"#
            .to_owned();
    let out = scan();
    assert!(
        !out.status.success(),
        "a malformed catalog number must be no evidence: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        parked_paid_now(),
        "a failed scan must leave the parked leg unchanged"
    );
}

/// A zero-mantissa exponent in non-price metadata states no date. `0e0` is
/// binary zero at every exponent, so it must not become integer `0` (1970);
/// the free leg stays active, not parked expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr358_zero_exponent_expiration_does_not_park_a_free_leg() {
    use llmux_testkit::TestServer;

    let free_pricing = r#"{"free":true,"input":0,"output":0}"#;
    let free_row =
        format!(r#"{{"data":[{{"id":"scalar-price-model","pricing":{free_pricing}}}]}}"#);
    let body = std::sync::Arc::new(std::sync::Mutex::new(free_row));
    let route_body = std::sync::Arc::clone(&body);
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = std::sync::Arc::clone(&route_body);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "https://api.kenari.dev/v1"
upstream_model = "scalar-price-model"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let scan = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", "kenari"])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap()
    };

    let out = scan();
    assert!(
        out.status.success(),
        "free seed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
    assert_eq!(
        state.leg("serving-leg").expect("serving-leg row").state,
        LegState::Active,
        "free seed must keep the leg active"
    );

    *body.lock().unwrap() = format!(
        r#"{{"data":[{{"id":"scalar-price-model","pricing":{free_pricing},"expiration_date":0e0}}]}}"#
    );
    let out = scan();
    assert!(
        out.status.success(),
        "expiration scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let row = state.leg("serving-leg").expect("serving-leg row");
    assert_eq!(
        row.state,
        LegState::Active,
        "0e0 is not a date and must not park the leg"
    );
    assert_ne!(row.reason, Some(ParkReason::Expired));
    assert_eq!(row.free_until, None, "0e0 states no free end");
}

/// A JSON key escape is decoded by serde before the Kenari reader sees it, so
/// an escaped `input` key must be the same price evidence as its plain
/// spelling. A tiny positive price is billed evidence and must keep the
/// `paid_now` park. An escaped non-price key is still metadata: its `0e0`
/// states no date and must not park a free leg.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr358_escaped_price_key_underflow_does_not_revive_paid_now_leg() {
    use llmux_testkit::TestServer;

    let positive_normal =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0.1}}]}"#.to_owned();
    let body = std::sync::Arc::new(std::sync::Mutex::new(positive_normal));
    let route_body = std::sync::Arc::clone(&body);
    let server = TestServer::start(axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = std::sync::Arc::clone(&route_body);
            async move { body.lock().unwrap().clone() }
        }),
    ))
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("synthetic-key");
    std::fs::write(&key, "synthetic").unwrap();
    let keyref = format!("file:{}", key.display());
    let config = dir.path().join("llmux.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen = "127.0.0.1:0"
client_keys = ["{keyref}"]

[[credentials]]
id = "scan-key"
kind = "api_key"
provider = "openai_compat"
key = "{keyref}"

[[models]]
name = "m"
[[models.deployments]]
id = "serving-leg"
credential = "scan-key"
base_url = "https://api.kenari.dev/v1"
upstream_model = "scalar-price-model"
billing = "free"
"#
        ),
    )
    .unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, "").unwrap();
    let scan = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
            .args(["--scan-free", "kenari"])
            .arg("--scan-page-url")
            .arg(format!("{}/v1/models", server.url()))
            .arg("--scan-key-file")
            .arg(&key)
            .arg("--leg-state")
            .arg(&leg_state)
            .arg("--scan-config")
            .arg(&config)
            .output()
            .unwrap()
    };
    let parked_paid_now = || {
        let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
        let row = state.leg("serving-leg").expect("serving-leg row");
        row.state == LegState::Parked && row.reason == Some(ParkReason::PaidNow)
    };

    let out = scan();
    assert!(
        out.status.success(),
        "initial park: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(parked_paid_now(), "the ordinary positive price must park");

    *body.lock().unwrap() =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"in\u0070ut":1e-999}}]}"#
            .to_owned();
    let out = scan();
    assert!(
        out.status.success(),
        "escaped price scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        parked_paid_now(),
        "an escaped price key must not revive the paid_now leg"
    );

    *body.lock().unwrap() =
        r#"{"data":[{"id":"scalar-price-model","pricing":{"free":true,"input":0,"output":0,"expiration_d\u0061te":0e0}}]}"#.to_owned();
    let out = scan();
    assert!(
        out.status.success(),
        "escaped metadata scan: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = llmux_types::LegStateFile::load(&leg_state).unwrap();
    let row = state.leg("serving-leg").expect("serving-leg row");
    assert_eq!(
        row.state,
        LegState::Active,
        "a zero-price free row revives the leg"
    );
    assert_ne!(row.reason, Some(ParkReason::Expired));
    assert_eq!(
        row.free_until, None,
        "an escaped 0e0 metadata key states no free end"
    );
}
