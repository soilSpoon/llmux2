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
/// The configured leg's own id is still listed, so nothing is parked.
#[test]
fn a_new_free_variant_inside_the_range_is_marked_for_adoption() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![
        free("recursive/flint-v1.1"),
        free("recursive/flint-v1.1:free"),
    ];
    let (file, diff) =
        reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![OverlayDiff::Adopt {
            id: "recursive/flint-v1.1:free".into(),
            for_leg: "kilo-flint-1-1".into(),
        }]
    );
    // The configured leg is untouched while the adoption is pending.
    assert_eq!(
        file.leg("kilo-flint-1-1").expect("row").state,
        LegState::Active
    );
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
/// is listed: the leg parks `gone` and the variant is reported as the
/// adoption that would replace it.
#[test]
fn a_gone_leg_and_its_free_replacement_are_both_reported() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![free("recursive/flint-v1.1:free")];
    let (_, diff) = reconcile_with_diff(&configured, &scan, &LegStateFile::default(), observed());
    assert_eq!(
        diff,
        vec![
            OverlayDiff::Parked {
                id: "kilo-flint-1-1".into(),
                reason: ParkReason::Gone,
            },
            OverlayDiff::Adopt {
                id: "recursive/flint-v1.1:free".into(),
                for_leg: "kilo-flint-1-1".into(),
            },
        ]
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
