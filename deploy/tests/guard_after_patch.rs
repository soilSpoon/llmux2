//! The trusted free-route guard as `prune.sh` runs it: the released importer
//! writes the candidate, the released patch stage applies the declared rules,
//! and `--verify-trusted` decides the config that would ship.
//!
//! The importer repairs the routes regeneration lost, but a declared site rule
//! owns the class, credential and address of a leg it names and rewrites them
//! after the import. A served free route that still carries another supply
//! after the patch is a regression; the same difference before the patch is the
//! rule's input. These tests drive the real parser, the real importer and the
//! real rule engine, so a hand-written patched document cannot stand in for the
//! pipeline.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

/// The serving slot. One free route on the model, exactly the shape the
/// surface reports after a billed leg is reclassified.
const SERVED: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0
"#;

/// What the export and the site overlay state before any rule runs: the same
/// leg, billed, plus a paid sibling so a rule that removes the free class still
/// leaves a servable model.
const CANDIDATE_BEFORE_RULES: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[credentials]]
id = "paid-sibling"
kind = "api_key"
provider = "openai_compat"
key = "env:PAID_SIBLING_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "haiku-paid-5-5"
credential = "paid-sibling"
upstream_model = "claude-haiku-5-5"
base_url = "https://paid.example/v1"
billing = "billed"
priority = 1
"#;

/// The declared rule that owns this leg's class, stated as the site states it.
const RULE_THAT_FIXES_THE_CLASS: &str = r#"schema_version = 2

[[class_leg]]
base_url = "https://deepai.example/v1"
credential = "deepai-free"
billing_from = "billed"
billing_to = "free"
"#;

/// A rule that leaves the model servable but drops the only free class: the
/// loss the guard exists to refuse.
const RULE_THAT_DROPS_THE_FREE_CLASS: &str = r#"schema_version = 2

[[remove_row]]
model = "claude-haiku-5.5"
id = "deepai-claude-haiku-5-5"
upstream = "claude-haiku-5-5"
"#;

const EXPORT: &str = include_str!("fixtures/db-dump.json");
/// Pinned so an expiry rule can never make the comparison depend on the clock.
const NOW: u64 = 1_798_416_000;

struct Fixture {
    root: PathBuf,
    trusted: PathBuf,
    secrets: PathBuf,
    candidate: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-guard-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let trusted = root.join("llmux-a.toml");
        let secrets = root.join("secrets");
        let candidate = root.join("llmux-next.toml");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&secrets).unwrap();
        fs::write(&trusted, SERVED).unwrap();
        fs::write(root.join("site.toml"), CANDIDATE_BEFORE_RULES).unwrap();
        Self {
            root,
            trusted,
            secrets,
            candidate,
        }
    }

    /// The released importer over the export and the site overlay, with the
    /// served slot as the trusted input.
    fn import(&self) {
        let overlay = self.root.join("site.toml");
        llmux_import::import_with_options(
            EXPORT,
            &self.candidate,
            Some(&self.secrets),
            &llmux_import::ImportOptions {
                overlay: Some(&overlay),
                trusted_config: Some(&self.trusted),
                ..Default::default()
            },
        )
        .expect("the importer writes the candidate");
    }

    fn site_patch(&self, rules: &str) {
        let patch = self.root.join("site-patch.toml");
        fs::write(&patch, rules).unwrap();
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
    }

    fn verify(&self) -> Result<Vec<String>, String> {
        llmux_import::verify_trusted_config(
            &self.candidate,
            &self.trusted,
            &self.secrets,
            None,
            None,
        )
    }

    fn candidate(&self) -> String {
        fs::read_to_string(&self.candidate).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn leg_billing(document: &toml::Value, id: &str) -> Option<String> {
    document
        .get("models")?
        .as_array()?
        .iter()
        .flat_map(|model| {
            model
                .get("deployments")
                .and_then(toml::Value::as_array)
                .map(|deployments| deployments.as_slice())
                .unwrap_or_default()
        })
        .find(|deployment| deployment.get("id").and_then(toml::Value::as_str) == Some(id))
        .and_then(|deployment| deployment.get("billing"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
}

/// The candidate the rules run on is not what ships: the guard must judge the
/// same bytes only after the declared rules had their say. This is the path
/// `prune.sh` takes, in order.
#[test]
fn the_guard_reads_the_patched_candidate() {
    let fixture = Fixture::new();
    fixture.import();
    let before: toml::Value = toml::from_str(&fixture.candidate()).unwrap();
    assert_eq!(
        leg_billing(&before, "deepai-claude-haiku-5-5"),
        Some("billed".to_owned()),
        "the importer must not overwrite the regenerated class with the served one"
    );
    let refusal = fixture
        .verify()
        .expect_err("a served free route that still carries a paid class must be refused");
    assert!(
        refusal.contains("trusted free route") && refusal.contains("conflict"),
        "{refusal}"
    );

    fixture.site_patch(RULE_THAT_FIXES_THE_CLASS);
    let after: toml::Value = toml::from_str(&fixture.candidate()).unwrap();
    assert_eq!(
        leg_billing(&after, "deepai-claude-haiku-5-5"),
        Some("free".to_owned()),
        "the declared rule owns this leg's class"
    );
    fixture
        .verify()
        .expect("the declared rule restored the served free route, so the guard must pass");
}

/// The counter-test: a real regression is still refused on the patched copy.
/// A rule that drops the only free route leaves the model servable through a
/// paid sibling, which is exactly the loss the guard reports.
#[test]
fn a_patched_config_that_lost_the_free_route_is_refused() {
    let fixture = Fixture::new();
    fixture.import();
    fixture.site_patch(RULE_THAT_DROPS_THE_FREE_CLASS);
    let patched = fixture.candidate();
    assert!(
        !patched.contains("deepai-claude-haiku-5-5"),
        "the rule must have removed the leg: {patched}"
    );
    let refusal = fixture
        .verify()
        .expect_err("a model left without its served free route must be refused");
    assert!(
        refusal.contains("would be lost by regeneration"),
        "{refusal}"
    );
}

/// An expiry or park the site declares is its decision, not a regression: the
/// same removal with an expiry stamp passes. This keeps the guard from
/// refusing the parked list it is given, and pins the exemption to the patched
/// bytes rather than to a pre-patch snapshot.
#[test]
fn a_declared_expiry_of_the_free_route_is_not_a_regression() {
    let fixture = Fixture::new();
    fixture.import();
    fixture.site_patch(
        "schema_version = 2\nparked_expires_at = \"1970-01-01T00:00:00Z\"\n\n[expiries]\n\"deepai-claude-haiku-5-5\" = \"2000-01-01T00:00:00Z\"\n",
    );
    fixture
        .verify()
        .expect("a route the site retired on purpose is not a lost route");
}

/// An absent path is a refusal, never a silent pass: the guard reads an input
/// that must be there.
#[test]
fn a_missing_candidate_is_reported() {
    let fixture = Fixture::new();
    let missing = Path::new("/nonexistent/llmux-next.toml");
    let error = llmux_import::verify_trusted_config(
        missing,
        &fixture.trusted,
        &fixture.secrets,
        None,
        None,
    )
    .expect_err("a missing candidate must not read as a pass");
    assert!(error.contains("could not read --verify-trusted"), "{error}");
}
