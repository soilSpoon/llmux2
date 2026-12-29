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

/// R1: the served slot carries a free lane whose free window closed long
/// before this run, plus a paid sibling that keeps the model servable. The
/// runtime and the deploy inventory stop that lane at `free_until`, so it is
/// not a route regeneration owes.
const SERVED_LANE_PAST_ITS_FREE_WINDOW: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 0
free_until = 2020-01-01T00:00:00Z
free_until_source = "expiration_date"

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 1
"#;

/// What regeneration wrote before any rule runs: both lanes billed, the shape
/// the export states once the free window has closed.
const CANDIDATE_LANE_PAST_ITS_FREE_WINDOW: &str = r#"[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 1
"#;

/// The site retires the lane whose free window closed and keeps its paid
/// sibling: a rule the guard must read as a decision, not as a lost route.
const RULE_THAT_REMOVES_THE_CLOSED_FREE_LANE: &str = r#"schema_version = 2

[[remove_row]]
model = "dahl-flash"
id = "dahl-flash-0"
upstream = "dahl-flash"
"#;

/// R2: a served free lane demoted into a billed row by the export, as the
/// Dahl rollout states it before its rule restores the class and priority.
const SERVED_DEMOTED_LANE: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 2
"#;

/// The regenerated copy states the same leg billed at priority 0, next to a
/// paid sibling that shares that priority.
const CANDIDATE_DEMOTED_LANE: &str = r#"[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 0
"#;

/// The Dahl rule: it owns the class of the leg plus its priority, and it
/// matches the leg at priority 0 exactly as the candidate states it.
const RULE_THAT_RESTORES_THE_DAHL_CLASS: &str = r#"schema_version = 2

[[class_leg]]
base_url = "https://dahl.example/v1"
credential = "dahl-free"
billing_from = "billed"
billing_to = "free"
priority_ids = ["dahl-flash-0"]
priority_from = "0"
priority_to = "2"
"#;

/// R3·R4: the served slot states a reference header on its first free lane and
/// a second free lane that keeps the model servable while the first is rebuilt.
const SERVED_ROUTE_WITH_TENANT_HEADER: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 0
[models.deployments.headers]
x-tenant = "env:SECONDARY_TENANT"

[[models.deployments]]
id = "dahl-flash-1"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 1
"#;

/// The same two legs regenerated as billed rows that state no header; the
/// importer puts the served reference back on the leg it recognises.
const CANDIDATE_ROUTE_WITHOUT_HEADER: &str = r#"[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "dahl-flash-1"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 1
"#;

/// A rule set that rebuilds the first leg from a declared block: the row keeps
/// the served identity, class, credential and address, and states no header.
/// The guard has to judge the rebuilt row, not the bytes the importer wrote.
const RULE_THAT_REBUILDS_THE_ROW_WITHOUT_ITS_HEADER: &str = r#"schema_version = 2

[[class_leg]]
base_url = "https://dahl.example/v1"
credential = "dahl-free"
billing_from = "billed"
billing_to = "free"

[[remove_row]]
model = "dahl-flash"
id = "dahl-flash-0"
upstream = "dahl-flash"

[[insert_block]]
table = "models"
block = '''
[[models]]
name = "dahl-shadow"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 0
'''
"#;

struct Fixture {
    root: PathBuf,
    trusted: PathBuf,
    secrets: PathBuf,
    candidate: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with(SERVED, CANDIDATE_BEFORE_RULES)
    }

    /// The same pipeline over a served slot and a candidate the test states,
    /// so a case can name its own lanes without touching the shared shapes.
    fn with(served: &str, candidate: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-guard-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let trusted = root.join("llmux-a.toml");
        let secrets = root.join("secrets");
        let candidate_path = root.join("llmux-next.toml");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&secrets).unwrap();
        fs::write(&trusted, served).unwrap();
        fs::write(root.join("site.toml"), candidate).unwrap();
        Self {
            root,
            trusted,
            secrets,
            candidate: candidate_path,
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

fn leg_priority(document: &toml::Value, id: &str) -> Option<i64> {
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
        .and_then(|deployment| deployment.get("priority"))
        .and_then(toml::Value::as_integer)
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
        None,
    )
    .expect_err("a missing candidate must not read as a pass");
    assert!(error.contains("could not read --verify-trusted"), "{error}");
}

/// R1: a lane stops serving at the earlier of `expires_at` and `free_until`, so
/// a lane whose free window closed before this run is not a route regeneration
/// owes. A rule that retires it is the site's decision, and the guard must read
/// the patched copy that way instead of reporting a lost route.
#[test]
fn a_lane_past_its_free_window_is_not_a_route_the_patch_owes() {
    let fixture = Fixture::with(
        SERVED_LANE_PAST_ITS_FREE_WINDOW,
        CANDIDATE_LANE_PAST_ITS_FREE_WINDOW,
    );
    fixture.import();
    fixture.site_patch(RULE_THAT_REMOVES_THE_CLOSED_FREE_LANE);
    let patched = fixture.candidate();
    assert!(
        !patched.contains("dahl-flash-0"),
        "the rule must have retired the lane whose free window closed: {patched}"
    );
    assert!(
        patched.contains("dahl-paid-0"),
        "the paid sibling the rule keeps must still be there: {patched}"
    );
    fixture
        .verify()
        .expect("a lane whose free window closed is not a route regeneration lost");
}

/// R2: a demoted served lane reaches the declared rule at the priority the
/// candidate states. Restoring it as a live free route before the patch would
/// move it ahead of its billed sibling, and the rule that matches priority 0
/// would then never apply.
#[test]
fn the_patch_still_moves_a_demoted_trusted_lane_to_its_declared_priority() {
    let fixture = Fixture::with(SERVED_DEMOTED_LANE, CANDIDATE_DEMOTED_LANE);
    fixture.import();
    fixture.site_patch(RULE_THAT_RESTORES_THE_DAHL_CLASS);
    let patched: toml::Value = toml::from_str(&fixture.candidate()).unwrap();
    assert_eq!(
        leg_billing(&patched, "dahl-flash-0"),
        Some("free".to_owned()),
        "the declared rule owns this leg's class"
    );
    assert_eq!(
        leg_priority(&patched, "dahl-flash-0"),
        Some(2),
        "the declared rule matched the priority the candidate stated"
    );
    fixture
        .verify()
        .expect("the patched leg is the served free route again");
}

/// R3·R4: a served free route states a reference header. When the patch rebuilds
/// that row with the served identity, class, credential and address but without
/// its header, the guard must refuse instead of passing on an absent header.
/// One test covers both findings: they name the same miss (`current` is `None`).
#[test]
fn a_rebuilt_row_that_lost_a_served_header_is_refused() {
    let fixture = Fixture::with(
        SERVED_ROUTE_WITH_TENANT_HEADER,
        CANDIDATE_ROUTE_WITHOUT_HEADER,
    );
    fixture.import();
    let imported = fixture.candidate();
    assert!(
        imported.contains("env:SECONDARY_TENANT"),
        "the importer must put the served reference header back: {imported}"
    );
    fixture.site_patch(RULE_THAT_REBUILDS_THE_ROW_WITHOUT_ITS_HEADER);
    let patched = fixture.candidate();
    assert!(
        !patched.contains("SECONDARY_TENANT"),
        "the rebuilt row carries no header any more: {patched}"
    );
    let refusal = fixture
        .verify()
        .expect_err("a rebuilt row that lost a served header must be refused");
    assert!(refusal.contains("header x-tenant"), "{refusal}");
}

/// R5: the served slot carries a live free lane with no free window of its own.
const SERVED_LIVE_FREE_LANE: &str = r#"[server]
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

/// The candidate states an expired free row on another credential and address
/// under the served lane's id. Regeneration numbers ids by position, so a route
/// that left the export can leave its id to another supply; the elapsed window
/// belongs to that stranger, not to the live lane the id named yesterday.
const CANDIDATE_LIVE_LANE_ID_TAKEN_BY_AN_EXPIRED_STRANGER: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[credentials]]
id = "mallory-free"
kind = "api_key"
provider = "openai_compat"
key = "env:MALLORY_FREE_KEY"

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "mallory-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://mallory.example/v1"
billing = "free"
priority = 0
free_until = 2020-01-01T00:00:00Z
free_until_source = "expiration_date"
"#;

/// R6: the served slot orders two free lanes ahead of a billed sibling. The
/// first free lane sits at priority 2 and the second at 3; the Dahl rule owns
/// the class of the first and moves it from the candidate's 0 back to 2.
const SERVED_ORDERED_FREE_LANES: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 2

[[models.deployments]]
id = "dahl-flash-1"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 3

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 5
"#;

/// Regeneration demoted the first free lane into a billed row at priority 0, so
/// the importer leaves it to the declared rule; its sibling stayed free at the
/// served priority. The deferred row is billed only until the patch runs, so it
/// must not be the threshold the restored sibling is placed against.
const CANDIDATE_WITH_A_DEFERRED_BILLED_LANE: &str = r#"[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "dahl-flash-1"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 3

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 5
"#;

/// The Dahl rule in its declared shape: class from billed to free, and the
/// tracked priority move from the candidate's 0 to the served 2.
const RULE_THAT_RESTORES_THE_DEFERRED_DAHL_LANE: &str = r#"schema_version = 2

[[class_leg]]
base_url = "https://dahl.example/v1"
credential = "dahl-free"
billing_from = "billed"
billing_to = "free"
priority_ids = ["dahl-flash-0"]
priority_from = "0"
priority_to = "2"
"#;

/// R5: an expired row on another supply can reuse a live free lane's id because
/// regeneration numbers ids by position. The guard must match the supply before
/// it applies the expiry exemption: the stranger's elapsed window says nothing
/// about the served lane, so the reuse is an identity conflict, not an absence
/// the site declared.
#[test]
fn an_expired_stranger_under_a_served_lane_id_is_refused() {
    let fixture = Fixture::with(
        SERVED_LIVE_FREE_LANE,
        CANDIDATE_LIVE_LANE_ID_TAKEN_BY_AN_EXPIRED_STRANGER,
    );
    fixture.import();
    let imported = fixture.candidate();
    assert!(
        imported.contains("mallory-free"),
        "regeneration must keep the stranger row for this case: {imported}"
    );
    let refusal = fixture
        .verify()
        .expect_err("an expired row on another supply must not stand in for the served free lane");
    assert!(
        refusal.contains(
            "trusted free route deepai-claude-haiku-5-5 conflicts with regenerated route identity; refusing to write regressed config"
        ),
        "{refusal}"
    );
}

/// R6: the deferred row is billed only because the patch owns it. When the
/// importer measured its temporary class as a billed competitor, it moved the
/// free sibling ahead of it, and the rule that restores the deferred lane could
/// not undo that move. The patched free-route order must be the served order.
#[test]
fn a_deferred_billed_row_does_not_reorder_the_free_lanes_the_patch_restores() {
    let fixture = Fixture::with(
        SERVED_ORDERED_FREE_LANES,
        CANDIDATE_WITH_A_DEFERRED_BILLED_LANE,
    );
    fixture.import();
    fixture.site_patch(RULE_THAT_RESTORES_THE_DEFERRED_DAHL_LANE);
    let patched: toml::Value = toml::from_str(&fixture.candidate()).unwrap();
    assert_eq!(
        leg_billing(&patched, "dahl-flash-0"),
        Some("free".to_owned()),
        "the declared rule owns this leg's class"
    );
    assert_eq!(
        leg_priority(&patched, "dahl-flash-0"),
        Some(2),
        "the declared rule moved the lane to its served priority"
    );
    assert_eq!(
        leg_priority(&patched, "dahl-flash-1"),
        Some(3),
        "the free sibling must stay behind the restored lane: {}",
        fixture.candidate()
    );
    let order: Vec<(String, Option<i64>)> = ["dahl-flash-0", "dahl-flash-1"]
        .iter()
        .map(|id| (id.to_string(), leg_priority(&patched, id)))
        .collect();
    assert_eq!(
        order,
        vec![
            ("dahl-flash-0".to_owned(), Some(2)),
            ("dahl-flash-1".to_owned(), Some(3)),
        ],
        "the patched free-route order must match the served order: {}",
        fixture.candidate()
    );
    fixture
        .verify()
        .expect("the patch restored both served free lanes in their served order");
}

/// R7: the served slot states `fallback = false` on its free lane; the exported
/// copy omits the field and states the free window the lane closed. `fallback` is
/// `#[serde(default)]` in `RawDeployment`, so an omitted field runs as `false`:
/// both rows state the same supply, and the elapsed window is the served lane's
/// declared expiry. Comparing the raw JSON instead reads one supply as two, so
/// the exemption never applies and the guard refuses a lane the site retired.
const SERVED_LANE_WITH_A_STATED_FALLBACK: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 0
fallback = false

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 1
"#;

/// What regeneration wrote for R7: the same free leg with its window closed and
/// `fallback` left to its default, plus the paid sibling that keeps the model
/// servable once the retired free lane is exempt.
const CANDIDATE_LANE_WITH_AN_OMITTED_FALLBACK: &str = r#"[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 0
free_until = 2020-01-01T00:00:00Z
free_until_source = "expiration_date"

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 1
"#;

/// R8: the served slot orders two free lanes ahead of a billed sibling: Apinex
/// at 1 and Dahl at 2, with the paid lane at 5.
const SERVED_FREE_LANES_WITH_A_PAID_FLOOR: &str = r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "apinex-free"
kind = "api_key"
provider = "openai_compat"
key = "env:APINEX_FREE_KEY"

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "apinex-flash-0"
credential = "apinex-free"
upstream_model = "dahl-flash"
base_url = "https://apinex.example/v1"
billing = "free"
priority = 1

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "free"
priority = 2

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 5
"#;

/// R8: regeneration moved the Apinex free lane back from 1 to 3 and demoted the
/// Dahl free lane into a billed row at 0. The declared class rule owns that row
/// and puts it back at the served priority 2 after the import, so only the
/// Apinex lane is one this stage restores.
const CANDIDATE_WITH_A_MOVED_BACK_FREE_LANE: &str = r#"[[credentials]]
id = "apinex-free"
kind = "api_key"
provider = "openai_compat"
key = "env:APINEX_FREE_KEY"

[[credentials]]
id = "dahl-free"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_FREE_KEY"

[[credentials]]
id = "dahl-paid"
kind = "api_key"
provider = "openai_compat"
key = "env:DAHL_PAID_KEY"

[[models]]
name = "dahl-flash"

[[models.deployments]]
id = "apinex-flash-0"
credential = "apinex-free"
upstream_model = "dahl-flash"
base_url = "https://apinex.example/v1"
billing = "free"
priority = 3

[[models.deployments]]
id = "dahl-flash-0"
credential = "dahl-free"
upstream_model = "dahl-flash"
base_url = "https://dahl.example/v1"
billing = "billed"
priority = 0

[[models.deployments]]
id = "dahl-paid-0"
credential = "dahl-paid"
upstream_model = "dahl-flash"
base_url = "https://dahl-paid.example/v1"
billing = "billed"
priority = 5
"#;

/// R7: an omitted field and an explicit `false` state the same `fallback`, so a
/// served lane whose final row carries its declared expiry is exempt from the
/// restore and refuse paths. Reading the raw JSON refused it as another supply
/// and stopped the prune on a lane the site already retired.
#[test]
fn a_lane_whose_omitted_fallback_states_the_same_supply_keeps_its_declared_expiry() {
    let fixture = Fixture::with(
        SERVED_LANE_WITH_A_STATED_FALLBACK,
        CANDIDATE_LANE_WITH_AN_OMITTED_FALLBACK,
    );
    fixture.import();
    let imported = fixture.candidate();
    assert_eq!(
        imported.matches("dahl-flash-0").count(),
        1,
        "the importer must not restore a lane whose declared window closed: {imported}"
    );
    fixture
        .verify()
        .expect("a served lane whose declared free window closed is not a route to refuse");
}

/// R8: the early return measured the copy against the billed threshold alone,
/// so a moved back free lane that already sat ahead of it passed. The rule that
/// restores the demoted sibling then put that sibling ahead of the moved lane,
/// and the patched free order came out reversed. The patched free lanes must
/// keep the order the served slot states.
#[test]
fn a_restored_free_lane_keeps_the_served_order_of_its_sibling() {
    let fixture = Fixture::with(
        SERVED_FREE_LANES_WITH_A_PAID_FLOOR,
        CANDIDATE_WITH_A_MOVED_BACK_FREE_LANE,
    );
    fixture.import();
    fixture.site_patch(RULE_THAT_RESTORES_THE_DEFERRED_DAHL_LANE);
    let patched: toml::Value = toml::from_str(&fixture.candidate()).unwrap();
    assert_eq!(
        leg_billing(&patched, "dahl-flash-0"),
        Some("free".to_owned()),
        "the declared rule owns this leg's class"
    );
    let order: Vec<(String, Option<i64>)> = ["apinex-flash-0", "dahl-flash-0"]
        .iter()
        .map(|id| ((*id).to_owned(), leg_priority(&patched, id)))
        .collect();
    assert_eq!(
        order,
        vec![
            ("apinex-flash-0".to_owned(), Some(1)),
            ("dahl-flash-0".to_owned(), Some(2)),
        ],
        "the patched free-route order must match the served order: {}",
        fixture.candidate()
    );
    fixture
        .verify()
        .expect("the patch restored both served free lanes in their served order");
}
