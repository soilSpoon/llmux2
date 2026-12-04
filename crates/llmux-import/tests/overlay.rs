//! The discovery loop's runtime overlay: one scan of a provider's catalog
//! becomes the leg state file the server re-reads without a redeploy.
//!
//! Every case here is a 2026-12-04 production observation. The id, the
//! verdict and the free offer's end come from the provider's own catalog
//! metadata; the overlay only decides what each one does to a leg.

use llmux_import::discovery::overlay::{
    reconcile, reconcile_with_diff, ConfiguredLeg, OverlayDiff,
};
use llmux_types::{LegRow, LegState, LegStateFile, ParkReason, ProbeOutcome};
use std::time::{Duration, SystemTime};

const OBSERVED: SystemTime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);

fn at(secs: u64) -> SystemTime {
    OBSERVED + Duration::from_secs(secs)
}

fn row(id: &str, listed: bool, verdict: ProbeOutcome) -> ScanRowBuilder {
    ScanRowBuilder {
        id: id.into(),
        listed,
        verdict: Some(verdict),
        free_until: None,
        free_until_source: None,
    }
}

struct ScanRowBuilder {
    id: String,
    listed: bool,
    verdict: Option<ProbeOutcome>,
    free_until: Option<SystemTime>,
    free_until_source: Option<&'static str>,
}

impl ScanRowBuilder {
    fn free_until(mut self, until: SystemTime, source: &'static str) -> Self {
        self.free_until = Some(until);
        self.free_until_source = Some(source);
        self
    }
    fn build(self) -> llmux_import::discovery::ScanRow {
        llmux_import::discovery::ScanRow {
            id: self.id,
            evidence: "in catalog".into(),
            listed: self.listed,
            verdict: self.verdict.map(|v| v.into()),
            park_reason: None,
            free_until: self.free_until,
            free_until_source: self.free_until_source,
        }
    }
}

fn configured(id: &str, upstream_model: &str, billing: Billing) -> ConfiguredLeg {
    ConfiguredLeg {
        id: id.into(),
        upstream_model: upstream_model.into(),
        billing,
    }
}

use llmux_types::Billing;

fn kilo_leg(id: &str, upstream_model: &str) -> ConfiguredLeg {
    configured(id, upstream_model, Billing::Free)
}

/// Today's Kilo catalog: eleven models carry `expiration_date`; the ones
/// named here are the ones the operator's config routes.
fn kilo_scan() -> Vec<llmux_import::discovery::ScanRow> {
    vec![
        row("openai/gpt-5", true, ProbeOutcome::Free)
            .free_until(at(3600), "expiration_date")
            .build(),
        row("z-ai/glm-4.5", true, ProbeOutcome::Free)
            .free_until(at(7200), "retires_on")
            .build(),
        row("mistral/mistral-medium-3-5", true, ProbeOutcome::Free)
            .free_until(at(10_800), "expiration_date")
            .build(),
        row("recursive/flint-v1.1:free", false, ProbeOutcome::Free).build(),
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
        OBSERVED,
    );
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.free_until, Some(at(3600)));
    assert_eq!(gpt.free_until_source.as_deref(), Some("expiration_date"));
    let glm = file.leg("kilo-glm-45").expect("row");
    assert_eq!(glm.free_until, Some(at(7200)));
    assert_eq!(glm.free_until_source.as_deref(), Some("retires_on"));
}

/// (iii) The free offer's end has passed: the leg parks as `expired` with
/// nothing to revive it but a later `free_until`.
#[test]
fn a_leg_whose_free_until_has_passed_is_parked_expired() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![row("openai/gpt-5", true, ProbeOutcome::Free)
        .free_until(OBSERVED - Duration::from_secs(1), "expiration_date")
        .build()];
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.state, LegState::Parked);
    assert_eq!(gpt.reason, Some(ParkReason::Expired));
    assert_eq!(gpt.free_until, Some(OBSERVED - Duration::from_secs(1)));
}

/// (iii) A later `free_until` on the same offer revives an expired leg.
#[test]
fn a_later_free_until_revives_an_expired_leg() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let previous = LegStateFile {
        leg: vec![LegRow::parked(
            "kilo-gpt-5",
            ParkReason::Expired,
            None,
            OBSERVED,
        )],
        ..Default::default()
    };
    let scan = vec![row("openai/gpt-5", true, ProbeOutcome::Free)
        .free_until(at(86_400), "expiration_date")
        .build()];
    let file = reconcile(&configured, &scan, &previous, OBSERVED);
    let gpt = file.leg("kilo-gpt-5").expect("row");
    assert_eq!(gpt.state, LegState::Active);
    assert_eq!(gpt.reason, None);
    assert_eq!(gpt.free_until, Some(at(86_400)));
}

/// A changed `expiration_date` is a diff the operator can see: the row's
/// `free_until` moves and the previous value is reported.
#[test]
fn a_changed_free_until_is_reported_as_a_diff() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let previous = reconcile(
        &configured,
        &kilo_scan(),
        &LegStateFile::default(),
        OBSERVED,
    );
    let scan = vec![row("openai/gpt-5", true, ProbeOutcome::Free)
        .free_until(at(7_200), "expiration_date")
        .build()];
    let (file, diff) = reconcile_with_diff(&configured, &scan, &previous, OBSERVED);
    assert_eq!(
        diff,
        vec![OverlayDiff::FreeUntil {
            id: "kilo-gpt-5".into(),
            from: Some(at(3600)),
            to: Some(at(7200)),
        }]
    );
    assert_eq!(file.leg("kilo-gpt-5").unwrap().free_until, Some(at(7_200)));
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
    let scan = vec![row("nvidia/nemotron-3-ultra:free", true, ProbeOutcome::Free).build()];
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    let gone = file.leg("numes-kimi-k31-pro").expect("row");
    assert_eq!(gone.state, LegState::Parked);
    assert_eq!(gone.reason, Some(ParkReason::Gone));
    let kept = file.leg("numes-nemotron-3-ultra").expect("row");
    assert_eq!(kept.state, LegState::Active);
}

/// A retired id that the catalog lists again revives by itself.
#[test]
fn a_relended_id_revives_a_gone_leg() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let previous = LegStateFile {
        leg: vec![LegRow::parked(
            "numes-kimi-k31-pro",
            ParkReason::Gone,
            None,
            OBSERVED,
        )],
        ..Default::default()
    };
    let scan = vec![row("kimi/kimi-k3.1-pro:free", true, ProbeOutcome::Free).build()];
    let file = reconcile(&configured, &scan, &previous, OBSERVED);
    assert_eq!(
        file.leg("numes-kimi-k31-pro").unwrap().state,
        LegState::Active
    );
}

/// A free id that now costs money parks as `paid_now` until the price is
/// zero again.
#[test]
fn a_free_id_that_now_costs_money_parks_paid_now() {
    let configured = vec![kilo_leg("kilo-gpt-5", "openai/gpt-5")];
    let scan = vec![row("openai/gpt-5", true, ProbeOutcome::Billed).build()];
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    let gpt = file.leg("kilo-gpt-5").unwrap();
    assert_eq!(gpt.state, LegState::Parked);
    assert_eq!(gpt.reason, Some(ParkReason::PaidNow));
}

/// 429 and 402 are exhaustion, not termination: the leg parks and is never
/// deleted, and the 402 park lapses at `parked_until`.
#[test]
fn quota_refusals_park_the_leg_and_lapse() {
    let configured = vec![kilo_leg("numes-kimi-k31-pro", "kimi/kimi-k3.1-pro:free")];
    let mut scan = Vec::new();
    for outcome in [ProbeOutcome::Quota, ProbeOutcome::Billed] {
        let mut builder = row("kimi/kimi-k3.1-pro:free", true, outcome);
        builder.id = "kimi/kimi-k3.1-pro:free".into();
        scan.push(builder.build());
    }
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    // The 402 (a `Billed` probe with a park reason) parks with a lapsed park.
    let leg = file.leg("numes-kimi-k31-pro").expect("row");
    assert_eq!(leg.state, LegState::Parked);
    assert_eq!(leg.reason, Some(ParkReason::Balance402));
    assert!(leg.parked_until.is_some(), "a 402 park lapses by itself");
}

/// (v) A billed row the catalog now shows at price 0 becomes a
/// free-correction candidate, never an automatic free leg.
#[test]
fn a_billed_row_the_catalog_prices_at_zero_is_a_correction_candidate() {
    let configured = vec![configured(
        "runcrate-gpt-oss-120b",
        "openai/gpt-oss-120b",
        Billing::Billed,
    )];
    let scan = vec![row("openai/gpt-oss-120b", true, ProbeOutcome::Free).build()];
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    let leg = file.leg("runcrate-gpt-oss-120b").expect("row");
    assert_eq!(leg.state, LegState::Candidate);
    assert_eq!(leg.reason, Some(ParkReason::CorrectionToFree));
}

/// (ii) A new free variant inside the allowed substitution range is
/// adopted after one probe. The overlay marks it for adoption; the probe
/// itself is the caller's step.
#[test]
fn a_new_free_variant_inside_the_range_is_marked_for_adoption() {
    let configured = vec![kilo_leg("kilo-flint-1-1", "recursive/flint-v1.1")];
    let scan = vec![row("recursive/flint-v1.1:free", false, ProbeOutcome::Free).build()];
    let (file, diff) = reconcile_with_diff(&configured, &scan, &LegStateFile::default(), OBSERVED);
    assert_eq!(
        diff,
        vec![OverlayDiff::Adopt {
            id: "recursive/flint-v1.1:free".into(),
            for_leg: "kilo-flint-1-1".into()
        }]
    );
    // Nothing is parked while the adoption is pending.
    assert!(
        file.leg("kilo-flint-1-1").is_none()
            || file.leg("kilo-flint-1-1").unwrap().state == LegState::Active
    );
}

/// A new free variant outside the range (a different version number) is
/// reported as a candidate only: it is never adopted by name alone.
#[test]
fn a_new_free_variant_outside_the_range_is_a_candidate_only() {
    let configured = vec![kilo_leg("kilo-flint-1-2", "recursive/flint-v1.2")];
    let scan = vec![row("recursive/flint-v1.1:free", false, ProbeOutcome::Free).build()];
    let file = reconcile(&configured, &scan, &LegStateFile::default(), OBSERVED);
    let candidate = file
        .leg("recursive/flint-v1.1:free")
        .expect("candidate row");
    assert_eq!(candidate.state, LegState::Candidate);
    assert_eq!(candidate.reason, Some(ParkReason::OutOfSubstitutionRange));
}
