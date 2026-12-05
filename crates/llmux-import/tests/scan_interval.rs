//! The discovery timer may fire more often than a provider should be read:
//! the read-time file keeps providers apart, and a bad file never starves
//! one.

use llmux_import::discovery::{record_scan_read, scan_skipped_for_interval};
use std::time::{Duration, SystemTime};

#[test]
fn a_provider_read_inside_the_minimum_interval_is_skipped_and_the_rest_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // No file yet: nothing was read recently.
    assert!(!scan_skipped_for_interval(&path, "kenari", 600, t0).unwrap());

    record_scan_read(&path, "kenari", t0).unwrap();
    // Each provider keeps its own time.
    record_scan_read(&path, "respan", t0 + Duration::from_secs(100)).unwrap();

    assert!(
        scan_skipped_for_interval(&path, "kenari", 600, t0 + Duration::from_secs(599)).unwrap()
    );
    assert!(
        !scan_skipped_for_interval(&path, "kenari", 600, t0 + Duration::from_secs(600)).unwrap()
    );
    assert!(
        !scan_skipped_for_interval(&path, "100milionseek", 600, t0 + Duration::from_secs(1))
            .unwrap()
    );
    // The earlier write is kept.
    assert!(
        scan_skipped_for_interval(&path, "respan", 600, t0 + Duration::from_secs(699)).unwrap()
    );
    assert!(
        !scan_skipped_for_interval(&path, "respan", 600, t0 + Duration::from_secs(700)).unwrap()
    );
}

#[test]
fn a_malformed_read_time_file_reads_rather_than_starves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan-read.toml");
    std::fs::write(&path, "kenari = \"not a time\"\n").unwrap();
    assert!(!scan_skipped_for_interval(&path, "kenari", 600, SystemTime::now()).unwrap());
    std::fs::write(&path, "[broken\n").unwrap();
    assert!(!scan_skipped_for_interval(&path, "kenari", 600, SystemTime::now()).unwrap());
}
