//! The tracked snapshot producer: the dump and the drop-in that publishes it.
//!
//! The box's prune drop-in runs `dump-omniroute.js` inside the OmniRoute
//! container and publishes the result `0600`. Both files are copied byte for
//! byte from the box (the work order keeps them under `originals/`), and the
//! hashes below are their reviewed identity: a release ships these bytes
//! beside the tools, and nothing starts the drop-in until a site installs it
//! on its own prune unit.

use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const DUMP_SHA256: &str = "76efc7f42503a3bc4276433f231288a30de38287eba095450f4fc837f9217f3f";
const DROP_IN_SHA256: &str = "4bafdd7d6d7a9a2e4e4662624192af52430adf48a9654085f29da6a5c397d627";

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
fn the_tracked_drop_in_publishes_the_dump_private() {
    let drop_in = path("refresh-export.conf");
    assert_eq!(sha256(&drop_in), DROP_IN_SHA256);
    let text = fs::read_to_string(&drop_in).unwrap();
    assert!(
        text.contains("umask 077"),
        "the drop-in must publish the dump as a private file: {text}"
    );
    assert!(
        text.contains("dump-omniroute.js"),
        "the drop-in must run the tracked dump: {text}"
    );
}
