//! The tracked snapshot producer: the dump and the drop-in that publishes it.
//!
//! The box's prune drop-in ran `dump-omniroute.js` inside the OmniRoute
//! container and published the result `0600`. The dump is the box's, copied
//! byte for byte (the work order keeps it under `originals/`); the tracked
//! drop-in is that dump step followed by the tracked `export-filter` and
//! `snapshot-record` stages, so it is not the box's old file. The hashes
//! below are their reviewed identity: a release ships these bytes beside the
//! tools, and nothing starts the drop-in until a site installs it on its own
//! prune unit.

use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const DUMP_SHA256: &str = "76efc7f42503a3bc4276433f231288a30de38287eba095450f4fc837f9217f3f";
const DROP_IN_SHA256: &str = "eaa2e322ef000bbc70d66f08cade4edfdabddc0c79155f0c31de92deba58b079";

fn path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("producer")
        .join(name)
}

fn sha256(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(fs::read(path).expect("read the tracked producer file"));
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[test]
fn the_tracked_dump_is_the_reviewed_producer() {
    assert_eq!(sha256(&path("dump-omniroute.js")), DUMP_SHA256);
}

#[test]
fn the_tracked_drop_in_publishes_the_snapshot_private() {
    let drop_in = path("refresh-export.conf");
    assert_eq!(sha256(&drop_in), DROP_IN_SHA256);
    let text = fs::read_to_string(&drop_in).unwrap();
    assert!(
        text.contains("umask 077"),
        "the drop-in must publish the snapshot as a private file: {text}"
    );
    let dump = text
        .find("dump-omniroute.js")
        .expect("the drop-in must run the tracked dump");
    let filter = text
        .find("export-filter")
        .expect("the drop-in must run the tracked filter");
    let record = text
        .find("snapshot-record")
        .expect("the drop-in must record the manifest");
    assert!(
        dump < filter && filter < record,
        "the drop-in must run dump, then filter, then manifest record: {text}"
    );
    assert!(
        text.contains("export.snapshot.json"),
        "the drop-in must publish the snapshot prune reads: {text}"
    );
    assert!(
        !text.contains("/export.json"),
        "the drop-in must not retain a raw dump under the reserved name: {text}"
    );
}
