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

/// The request name B1 is about, the supply model the live pair opens and the
/// one supply leg the pair names.
const PAIR_REQUEST: &str = "deepseek-v4-flash";
const PAIR_SUPPLY: &str = "deepseek-v4-flash-0731";
const PAIR_SUPPLY_LEG: &str = "deepseek-v4-flash-0731-0";

/// The preserved candidate the B1 fix produces, rebuilt as text on the recorded
/// bytes: the request row the live slot carries only as a pair-opened shell,
/// and the `[[model_upgrades]]` pair that opens it. The recorded candidate has
/// neither, because the import dropped the row with its own legs and then
/// dropped the pair with it, and it states the empty pair list at the top; a
/// TOML document cannot add `[[model_upgrades]]` once that key is stated, so
/// the pair replaces the placeholder exactly as the fixed serializer emits it.
fn with_pair_opened_request(text: &str) -> String {
    let placeholder = "model_upgrades = []\n";
    let body = text
        .strip_prefix(placeholder)
        .expect("the recorded candidate states the empty pair list at the top");
    format!(
        "{body}\n[[models]]\nname = \"{PAIR_REQUEST}\"\n\n[[model_upgrades]]\n\
         request = \"{PAIR_REQUEST}\"\nsupply = \"{PAIR_SUPPLY}\"\n\
         supply_deployments = [\"{PAIR_SUPPLY_LEG}\"]\n"
    )
}

/// The scratch root the release evidence run uses: the recorded live bytes and
/// the repository's reviewed declarations, installed with the `.sha256` sidecar
/// the release writes from the bytes it installs.
fn real_root(source: &Path, scratch: &Scratch) -> PathBuf {
    let root = &scratch.0;
    let live = fs::read_to_string(source.join("llmux-b.toml")).unwrap();
    fs::write(root.join("llmux-b.toml"), live).unwrap();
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
    root.to_path_buf()
}

/// The loader and routing halves of the proof live beside this test: the
/// recorded candidate cannot be loaded as a runtime on a checkout, because the
/// slot's `/home/opc` secret files and the `autoclaw_portal` state file are
/// absent, and its own `client_keys` list omits the `client-1` key its key
/// policy names. `crates/llmux-config` and `crates/llmux-core` hold the same
/// shape as a runtime: a zero-leg request row beside the pair that opens it,
/// routing to the pair's selected supply leg.
#[test]
fn the_real_cutover_candidate_is_refused_for_the_pair_opened_name_it_dropped() {
    let Some(dir) = std::env::var_os("LLMUX_P1DIAG_DIR") else {
        eprintln!("skipped: no LLMUX_P1DIAG_DIR");
        return;
    };
    let source = PathBuf::from(dir);
    assert!(
        source.join("llmux-b.toml").is_file() && source.join("llmux-next.toml").is_file(),
        "LLMUX_P1DIAG_DIR must hold llmux-b.toml and llmux-next.toml"
    );
    let scratch = Scratch::new();
    let root = real_root(&source, &scratch);
    let recorded = fs::read_to_string(source.join("llmux-next.toml")).unwrap();
    let candidate = root.join("llmux-next.toml");
    fs::write(&candidate, recorded).unwrap();

    let error = check_inventory(&root, "b", &candidate)
        .expect_err("the recorded candidate drops a name the active slot serves")
        .to_string();
    println!("guard: Err on the recorded candidate:\n{error}");
    assert!(
        error.contains(PAIR_REQUEST),
        "the pair-opened name the candidate dropped must be named: {error}"
    );
    assert!(
        !error.contains("deployments dropped without sweep evidence")
            && !error.contains("credentials dropped"),
        "S1/S2/S3/S4 still explain every leg and credential at 0, so the name must be the \
         only loss: {error}"
    );
}

#[test]
fn the_real_cutover_candidate_passes_once_the_pair_opened_name_is_kept() {
    let Some(dir) = std::env::var_os("LLMUX_P1DIAG_DIR") else {
        eprintln!("skipped: no LLMUX_P1DIAG_DIR");
        return;
    };
    let source = PathBuf::from(dir);
    assert!(
        source.join("llmux-b.toml").is_file() && source.join("llmux-next.toml").is_file(),
        "LLMUX_P1DIAG_DIR must hold llmux-b.toml and llmux-next.toml"
    );
    let scratch = Scratch::new();
    let root = real_root(&source, &scratch);
    let recorded = fs::read_to_string(source.join("llmux-next.toml")).unwrap();
    let preserved = with_pair_opened_request(&without_duplicate_alias(&recorded));
    let candidate = root.join("llmux-next.toml");
    fs::write(&candidate, &preserved).unwrap();

    check_inventory(&root, "b", &candidate).unwrap_or_else(|error| {
        panic!("the preserved candidate is refused by the inventory guard:\n{error}")
    });
    println!("guard: Ok on the preserved candidate");

    // The inventory loader accepts the preserved shape and states the three
    // facts B1 is about: the name, the pair, and the supply leg the pair opens.
    // The routing half of the proof is the core test that serves a legless
    // request row through its pair.
    let inventory =
        llmux_config::ConfigInventory::load(&candidate).expect("the preserved candidate loads");
    let request = inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() == PAIR_REQUEST)
        .expect("the pair-opened request name is kept");
    assert!(
        request.deployments.is_empty(),
        "the preserved request row is the zero-leg shell the loader allows beside a pair"
    );
    let supply = inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() == PAIR_SUPPLY)
        .expect("the supply model is carried");
    assert!(
        supply
            .deployments
            .iter()
            .any(|leg| leg.id.as_ref() == PAIR_SUPPLY_LEG),
        "the supply leg the pair opens is carried"
    );
    let pair = inventory
        .model_upgrades
        .iter()
        .find(|upgrade| upgrade.request == PAIR_REQUEST)
        .expect("the pair that opens the request name is kept");
    assert_eq!(pair.supply, PAIR_SUPPLY);
    let opened: Vec<&str> = pair
        .supply_deployments
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(AsRef::as_ref)
        .collect();
    assert_eq!(
        opened,
        [PAIR_SUPPLY_LEG],
        "the pair opens the same supply leg the live slot named"
    );
    println!(
        "load: {PAIR_REQUEST} -> {} leg(s) of its own; pair {PAIR_REQUEST} -> {PAIR_SUPPLY} opens \
         {opened:?}",
        request.deployments.len()
    );
}
