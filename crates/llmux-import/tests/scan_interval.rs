//! The discovery timer may fire more often than a provider should be read:
//! attempts throttle retries, while only a separately recorded completed
//! scan is fresh coverage. A bad file never starves a provider.

use llmux_import::discovery::{
    record_scan_attempt, record_scan_coverage, scan_interval_decision, ScanIntervalDecision,
};
use std::time::{Duration, SystemTime};

fn decision(
    path: &std::path::Path,
    provider: &str,
    min_interval: u64,
    now: SystemTime,
) -> ScanIntervalDecision {
    scan_interval_decision(path, provider, min_interval, now).unwrap()
}

#[test]
fn a_provider_read_inside_the_minimum_interval_is_skipped_and_the_rest_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // No file yet: nothing was read recently.
    assert_eq!(
        decision(&path, "kenari", 600, t0),
        ScanIntervalDecision::ReadNow
    );

    record_scan_coverage(&path, "kenari", t0).unwrap();
    // Each provider keeps its own time.
    record_scan_coverage(&path, "respan", t0 + Duration::from_secs(100)).unwrap();

    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(599)),
        ScanIntervalDecision::Skip {
            fresh_coverage: true
        }
    );
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(600)),
        ScanIntervalDecision::ReadNow
    );
    assert_eq!(
        decision(&path, "100milionseek", 600, t0 + Duration::from_secs(1)),
        ScanIntervalDecision::ReadNow
    );
    // The earlier write is kept.
    assert_eq!(
        decision(&path, "respan", 600, t0 + Duration::from_secs(699)),
        ScanIntervalDecision::Skip {
            fresh_coverage: true
        }
    );
    assert_eq!(
        decision(&path, "respan", 600, t0 + Duration::from_secs(700)),
        ScanIntervalDecision::ReadNow
    );
}

#[test]
fn an_attempt_without_a_completed_scan_throttles_but_is_not_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    record_scan_attempt(&path, "kenari", t0).unwrap();
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(1)),
        ScanIntervalDecision::Skip {
            fresh_coverage: false
        }
    );

    // A later failed attempt does not erase the earlier completion, but it
    // also does not extend that completion's freshness.
    record_scan_coverage(&path, "kenari", t0).unwrap();
    record_scan_attempt(&path, "kenari", t0 + Duration::from_secs(100)).unwrap();
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(500)),
        ScanIntervalDecision::Skip {
            fresh_coverage: true
        }
    );
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(601)),
        ScanIntervalDecision::Skip {
            fresh_coverage: false
        }
    );
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(700)),
        ScanIntervalDecision::ReadNow
    );
}

#[test]
fn a_completed_scan_times_the_interval_from_its_read_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // The read finished at t0; the leg-state write that proves coverage
    // finished one second later. The next read is still due at t0 + 900.
    record_scan_attempt(&path, "kenari", t0).unwrap();
    record_scan_coverage(&path, "kenari", t0 + Duration::from_secs(1)).unwrap();
    assert_eq!(
        decision(&path, "kenari", 900, t0 + Duration::from_secs(899)),
        ScanIntervalDecision::Skip {
            fresh_coverage: true
        }
    );
    assert_eq!(
        decision(&path, "kenari", 900, t0 + Duration::from_secs(900)),
        ScanIntervalDecision::ReadNow
    );
}

#[test]
fn a_legacy_scalar_is_an_attempt_not_retroactive_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::write(&path, "kenari = 1700000000\n").unwrap();
    assert_eq!(
        decision(&path, "kenari", 600, t0 + Duration::from_secs(1)),
        ScanIntervalDecision::Skip {
            fresh_coverage: false
        }
    );
}

#[test]
fn a_malformed_read_time_file_reads_rather_than_starves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    std::fs::write(&path, "kenari = \"not a time\"\n").unwrap();
    assert_eq!(
        decision(&path, "kenari", 600, SystemTime::now()),
        ScanIntervalDecision::ReadNow
    );
    std::fs::write(&path, "[broken\n").unwrap();
    assert_eq!(
        decision(&path, "kenari", 600, SystemTime::now()),
        ScanIntervalDecision::ReadNow
    );
}
