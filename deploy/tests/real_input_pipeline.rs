//! The pair the box wrote on 2026-12-28, replayed through the stages this
//! repository owns: the declared catalogue in `deploy/site-patch.toml` applied
//! to the real candidate, then the post-patch trusted guard on the result.
//!
//! A hand-written fixture states the shapes a test author thought of. These
//! bytes state the shapes the box actually serves, so a rule that reads a lane,
//! an expiry or a priority the wrong way shows up here.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

/// The serving slot on the box, copied byte for byte.
const SERVED: &str = include_str!("fixtures/real-20261228/llmux-a.toml");

/// The next candidate the box stated, copied byte for byte.
const CANDIDATE: &str = include_str!("fixtures/real-20261228/llmux-next.toml");

/// The clock the box's own replay stated, so every expiry rule reads the same
/// window the run did: 2026-12-26 03:43:43 UTC.
const NOW: u64 = 1_798_256_623;

struct RealPair {
    root: PathBuf,
    served: PathBuf,
    candidate: PathBuf,
    secrets: PathBuf,
}

impl RealPair {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-real-pair-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let served = root.join("llmux-a.toml");
        let candidate = root.join("llmux-next.toml");
        let secrets = root.join("secrets");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&secrets).unwrap();
        fs::write(&served, SERVED).unwrap();
        fs::write(&candidate, CANDIDATE).unwrap();
        Self {
            root,
            served,
            candidate,
            secrets,
        }
    }

    /// The tracked catalogue, applied the way `prune.sh` applies it.
    fn site_patch(&self) -> String {
        let patch = Path::new(env!("CARGO_MANIFEST_DIR")).join("site-patch.toml");
        let now = NOW.to_string();
        let output = Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "site-patch",
                "--config",
                self.candidate.to_str().unwrap(),
                "--patch",
                patch.to_str().unwrap(),
                "--now",
                now.as_str(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "the patch stage failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn verify(&self) -> Result<Vec<String>, String> {
        llmux_import::verify_trusted_config(
            &self.candidate,
            &self.served,
            &self.secrets,
            None,
            None,
        )
    }
}

impl Drop for RealPair {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The real candidate survives the real catalogue and the guard: every lane the
/// patch reclassifies still carries the supply the slot serves, so a refusal
/// here would mean a rule and the guard disagree about the box's own config.
#[test]
fn the_box_pair_passes_the_declared_catalogue_and_the_guard() {
    let pair = RealPair::new();
    let patched = pair.site_patch();
    assert!(
        patched.contains("site patch") || patched.contains("regen"),
        "the patch stage must report what it did: {patched}"
    );
    let text = fs::read_to_string(&pair.candidate).unwrap();
    toml::from_str::<toml::Value>(&text).expect("the patch stage writes a parseable candidate");
    assert!(
        text.contains("[[models]]"),
        "the patched candidate must still carry its models"
    );
    let warnings = pair
        .verify()
        .expect("the box's own pair must pass the trusted free-route guard");
    for warning in &warnings {
        assert!(!warning.is_empty(), "a warning must say what it saw");
    }
}
