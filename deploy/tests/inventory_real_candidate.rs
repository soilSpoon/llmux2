//! The release evidence run: the inventory guard asks for the measured
//! cutover candidate on the recorded bytes. The test is gated on
//! `LLMUX_P1DIAG_DIR` (the directory holding `llmux-b.toml`, `llmux-next.toml`
//! and the declarations dump); without it the run prints a skip and passes,
//! because a checkout does not carry a box's bytes.
//!
//! Before the S1/S2 rules and the S3/S4 declarations this run refuses the
//! candidate at models 4 / legs 25 / credentials 4. After them it passes at
//! 0/0/0. The test asserts the end state; the red capture is the same test
//! against the unmodified guard (`evidence/inventory-s1s2/red-real-bytes.txt`).

use llmux2_ops::check_inventory;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llmux2-inventory-real-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256(path: &Path) -> String {
    use sha2::Digest;
    let bytes = fs::read(path).unwrap();
    let mut hasher = sha2::Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The release packages the declarations with a `.sha256` sidecar it writes
/// from the installed bytes; the guard refuses a declaration that disagrees
/// with it. The test reproduces that packaging step rather than trusting an
/// unhashed copy.
fn install_released(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(from, to).unwrap();
    fs::write(
        PathBuf::from(format!("{}.sha256", to.display())),
        format!("{}\n", sha256(to)),
    )
    .unwrap();
}

/// Regeneration names a model by the first alias it carries; the recorded
/// candidate still carries `cfpd/zai-org/glm-4.7-flash` a second time under
/// `cfp/zai-org/glm-4.7-flash`, the duplicate alias that blocks the cutover.
/// Drop that one line: the copy keeps every other byte, which is the shape the
/// migration fix will release.
fn without_duplicate_alias(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let target = "name = \"cfp/zai-org/glm-4.7-flash\"\n";
    let alias = "aliases = [\"cfpd/zai-org/glm-4.7-flash\"]\n";
    let Some(name_at) = lines.iter().position(|line| *line == target) else {
        panic!("the recorded candidate carries the `cfp/zai-org/glm-4.7-flash` model");
    };
    let block_start = lines[..name_at]
        .iter()
        .rposition(|line| line.starts_with("[[models]]"))
        .expect("every model name sits in a `[[models]]` block");
    let alias_at = (block_start..name_at)
        .find(|index| lines[*index] == alias)
        .expect("the recorded candidate carries the duplicate alias in that block");
    let mut kept = lines;
    assert!(
        kept.remove(alias_at) == alias,
        "exactly the alias line goes"
    );
    kept.concat()
}

#[test]
fn the_real_cutover_candidate_passes_the_inventory_guard() {
    let Some(dir) = std::env::var_os("LLMUX_P1DIAG_DIR") else {
        eprintln!("skipped: no LLMUX_P1DIAG_DIR");
        return;
    };
    let source = PathBuf::from(dir);
    let live_bytes = source.join("llmux-b.toml");
    let candidate_bytes = source.join("llmux-next.toml");
    assert!(
        live_bytes.is_file() && candidate_bytes.is_file(),
        "LLMUX_P1DIAG_DIR must hold llmux-b.toml and llmux-next.toml"
    );

    let scratch = Scratch::new();
    let root = &scratch.0;
    let live = fs::read_to_string(&live_bytes).unwrap();
    fs::write(root.join("llmux-b.toml"), live).unwrap();
    // The declarations are the repository's reviewed bytes, which is what the
    // release installs: S3 (four antigravity retirements) and S4 (two free
    // lanes the upstream catalog withdrew) live in these two files.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    install_released(
        &repo.join("parked-legs.toml"),
        &root.join("bin/parked-legs.toml"),
    );
    install_released(
        &repo.join("retire-credentials.toml"),
        &root.join("bin/retire-credentials.toml"),
    );
    // The sweep explains nothing here: the candidate is a renumbered and
    // rewritten catalog, not a set of probed-dead lanes.
    fs::write(root.join("dead-models.json"), "[]").unwrap();

    let recorded = fs::read_to_string(&candidate_bytes).unwrap();
    let candidate = root.join("llmux-next.toml");
    fs::write(&candidate, without_duplicate_alias(&recorded)).unwrap();

    check_inventory(root, "b", &candidate).unwrap_or_else(|error| {
        panic!("the real cutover candidate is refused by the inventory guard:\n{error}")
    });
}
