//! `llmux2-deploy site-patch` schema 2: the box's untracked `site-patch.py`
//! rules as tracked data, executed by the tracked stage.
//!
//! Two fixtures pin the contract. `fixtures/regen-candidate.toml` is a
//! synthetic candidate that carries one place for every rule the tracked
//! `deploy/site-patch.toml` declares, and `fixtures/regen-expected.toml` is
//! what the box's original helper produced from it (patch, lane expiries, the
//! vibe restore, the second vibe lane; the clock pinned to
//! 2026-12-28T00:00:00Z). `fixtures/regen-expected-rerun.toml` is the helper's
//! second pass over its own output, because the stage runs every prune and a
//! rerun must converge where the helper converged.
//!
//! Byte equality is not the contract: the helper edited text, this stage
//! re-emits the parsed document, so the comparison is deep equality of the
//! parsed TOML. The stage's own `verify` runs before anything is written and
//! fails the run when a declared rule left no mark.
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const CANDIDATE: &str = include_str!("fixtures/regen-candidate.toml");
const EXPECTED: &str = include_str!("fixtures/regen-expected.toml");
const EXPECTED_RERUN: &str = include_str!("fixtures/regen-expected-rerun.toml");
const RULES: &str = include_str!("../site-patch.toml");
/// 2026-12-28T00:00:00Z, the clock the expected documents were produced at.
const NOW: u64 = 1_798_416_000;

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    patch: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-regen-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let config = root.join("llmux-next.toml");
        let patch = root.join("site-patch.toml");
        fs::write(&config, CANDIDATE).unwrap();
        fs::write(&patch, RULES).unwrap();
        Self {
            root,
            config,
            patch,
        }
    }

    fn run(&self, now: u64) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "site-patch",
                "--config",
                self.config.to_str().unwrap(),
                "--patch",
                self.patch.to_str().unwrap(),
                "--now",
                &now.to_string(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn config_text(&self) -> String {
        fs::read_to_string(&self.config).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn document(text: &str) -> toml::Value {
    toml::from_str(text).unwrap()
}

fn succeeded(output: &Output) -> String {
    assert!(
        output.status.success(),
        "site-patch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The first place two documents disagree, as a path, so a mismatch names the
/// rule instead of printing two 45 KB documents.
fn difference(left: &toml::Value, right: &toml::Value, path: &str) -> Option<String> {
    match (left, right) {
        (toml::Value::Table(a), toml::Value::Table(b)) => {
            for key in a.keys().chain(b.keys()) {
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => {
                        if let Some(found) = difference(x, y, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                    (x, y) => {
                        return Some(format!(
                            "{path}.{key}: one side only ({} vs {})",
                            x.is_some(),
                            y.is_some()
                        ))
                    }
                }
            }
            None
        }
        (toml::Value::Array(a), toml::Value::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!("{path}: {} entries vs {}", a.len(), b.len()));
            }
            for (index, (x, y)) in a.iter().zip(b).enumerate() {
                if let Some(found) = difference(x, y, &format!("{path}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        _ if left == right => None,
        _ => Some(format!("{path}: {left:?} != {right:?}")),
    }
}

fn assert_same(actual: &str, expected: &str, what: &str) {
    if let Some(found) = difference(&document(actual), &document(expected), "$") {
        panic!("{what} differs from the helper's output at {found}");
    }
}

fn rules() -> toml::Value {
    document(RULES)
}

fn all_legs(document: &toml::Value) -> Vec<&toml::Value> {
    document["models"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|model| {
            model
                .get("deployments")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
        })
        .collect()
}

#[test]
fn the_stage_reproduces_the_helper_output() {
    let fixture = Fixture::new();
    let stdout = succeeded(&fixture.run(NOW));
    assert!(stdout.contains("regen:"), "no summary line: {stdout}");
    let written = fixture.config_text();
    assert_same(&written, EXPECTED, "the regenerated candidate");

    // The 13 site ids are free and served by the site credential: this is the
    // rule the site cannot lose, so it is asserted on the written file
    // directly and not only through the document comparison.
    let document = document(&written);
    let vibe = &rules()["vibe"];
    let site_ids = vibe["site_ids"].as_array().unwrap();
    assert_eq!(site_ids.len(), 13, "the tracked rule carries 13 site ids");
    let legs = all_legs(&document);
    for site in site_ids {
        let id = site.as_str().unwrap();
        let host = legs
            .iter()
            .find(|leg| leg["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("site id {id} is missing from the regenerated candidate"));
        assert_eq!(
            host["credential"].as_str(),
            vibe["site_credential"].as_str(),
            "site id {id} is not served by the site credential"
        );
        assert_eq!(
            host["billing"].as_str(),
            vibe["billing_to"].as_str(),
            "site id {id} is not free"
        );
        let clone_id = format!("{}-1", &id[..id.len() - 2]);
        let clone = legs
            .iter()
            .find(|leg| leg["id"].as_str() == Some(clone_id.as_str()))
            .unwrap_or_else(|| panic!("site id {id} lost its second lane"));
        assert_eq!(
            clone["credential"].as_str(),
            vibe["imported_credential"].as_str(),
            "the second lane for {id} does not use the imported credential"
        );
    }

    // The fixture is synthetic: it carries one place for every declared rule,
    // not the provider credentials a real import supplies, so it is not a
    // loadable full snapshot. The parity comparison above is the contract;
    // a load check would only prove the fixture's own scaffolding.
}

#[test]
fn a_rerun_converges_where_the_helper_converged() {
    let fixture = Fixture::new();
    succeeded(&fixture.run(NOW));
    let first = fixture.config_text();
    succeeded(&fixture.run(NOW));
    let second = fixture.config_text();
    assert_same(&second, EXPECTED_RERUN, "the second pass");
    assert!(
        difference(&document(&first), &document(&second), "$").is_some(),
        "the fixture is meant to show a first pass a rerun stabilises; if both passes were already equal the rerun case would prove nothing"
    );
}

#[test]
fn a_declared_rule_for_a_model_the_supply_dropped_changes_nothing() {
    // The helper skipped a missing anchor silently and exited 0. This stage
    // reports the skip as a warning and changes nothing, so a regenerated
    // supply that legitimately dropped a model does not stop the run.
    let fixture = Fixture::new();
    let before = r#"
[[models]]
name = "present"
[[models.deployments]]
id = "present-0"
provider = "openai_compat"
upstream_model = "gpt-5-mini"
billing = "free"
"#;
    fs::write(&fixture.config, before).unwrap();
    fs::write(
        &fixture.patch,
        r#"
schema_version = 2

[[deployment_add]]
model = "absent"
block = """
[[models.deployments]]
id = "absent-0"
provider = "openai_compat"
upstream_model = "gpt-5-mini"
billing = "free"
"""
"#,
    )
    .unwrap();
    let output = fixture.run(NOW);
    succeeded(&output);
    let warning = String::from_utf8_lossy(&output.stderr);
    assert!(
        warning.contains("WARN site-patch: absent is declared but not in the candidate"),
        "{warning}"
    );
    assert_eq!(
        document(&fixture.config_text()),
        document(before),
        "a skipped rule must change nothing"
    );
}

#[test]
fn the_second_vibe_lane_pins_the_clone_priority_in_data() {
    // The helper rewrote the inserted clone's first priority line to 1. Copy
    // its priority instead and this fails, as the real box candidate did.
    let fixture = Fixture::new();
    fs::write(
        &fixture.config,
        r#"
[[models]]
name = "vibe/zai-glm-5.3"
[[models.deployments]]
id = "vibe-zai-glm-5.3-0"
credential = "upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2"
billing = "free"
priority = 0
upstream_model = "zai/glm-5.3"
"#,
    )
    .unwrap();
    fs::write(
        &fixture.patch,
        r#"
schema_version = 2

[vibe]
model_prefix = "vibe/"
id_prefix = "vibe-"
site_credential = "upstream-mistral-vibe"
imported_credential = "upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2"
site_ids = []
billing_from = "billed"
billing_to = "free"

[vibe.lane2]
primary_suffix = "-0"
added_suffix = "-1"
clone_priority = 1
"#,
    )
    .unwrap();
    succeeded(&fixture.run(NOW));
    let doc = document(&fixture.config_text());
    let model = &doc["models"][0];
    let clone = model["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|leg| leg["id"].as_str() == Some("vibe-zai-glm-5.3-1"))
        .expect("the second lane exists");
    assert_eq!(clone["priority"].as_integer(), Some(1));
    assert_eq!(clone["credential"].as_str(), Some("upstream-mistral-vibe"));
}

#[test]
fn a_rule_file_with_a_schema_other_than_one_or_two_is_refused() {
    let fixture = Fixture::new();
    fs::write(&fixture.patch, "schema_version = 3\n").unwrap();
    let before = fixture.config_text();
    let output = fixture.run(NOW);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("has schema_version 3, not 1 or 2"),
        "{error}"
    );
    assert_eq!(fixture.config_text(), before);
}

#[test]
fn a_mistyped_rule_key_is_refused_instead_of_ignored() {
    // A key no struct names used to be ignored, so a mistyped
    // `clone_priority` left the clone at the primary's priority and the
    // lanes alternated. The declaration must be refused and named instead.
    let fixture = Fixture::new();
    fs::write(
        &fixture.patch,
        r#"
schema_version = 2

[vibe]
model_prefix = "mb/"
id_prefix = "mb-"
site_credential = "site-key"
imported_credential = "imported-key"
site_ids = []
billing_from = "billed"
billing_to = "free"

[vibe.lane2]
primary_suffix = "-0"
added_suffix = "-1"
clone_prioriti = 1
"#,
    )
    .unwrap();
    let before = fixture.config_text();
    let output = fixture.run(NOW);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("unknown field `clone_prioriti`"),
        "a mistyped rule key must be named, not ignored: {error}"
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused rule file must not touch the candidate"
    );

    // The top-level rule table has the same guard: an unknown rule name
    // cannot be mistaken for a rule that ran.
    fs::write(
        &fixture.patch,
        "schema_version = 2\nremov_models = [\"x\"]\n",
    )
    .unwrap();
    let output = fixture.run(NOW);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("unknown field `remov_models`"),
        "a mistyped rule name must be named, not ignored: {error}"
    );
    assert_eq!(fixture.config_text(), before);
}

#[test]
fn the_pinned_clock_decides_a_declared_lane_expiry() {
    // The declared clock, not the wall clock, decides a lane. For one lane
    // that declares an expiry and is not parked, a run before it leaves the
    // declared stamp and a run after it parks the lane at the sentinel.
    let fixture = Fixture::new();
    let rules = rules();
    let expiries = rules["expiries"].as_table().unwrap();
    let parked = rules["parked"].as_table().unwrap();
    let (lane, stamp) = expiries
        .iter()
        .find(|(key, _)| {
            !parked.contains_key(key.as_str())
                && all_legs(&document(CANDIDATE))
                    .iter()
                    .any(|leg| leg["id"].as_str() == Some(key.as_str()))
        })
        .expect("the rules declare an expiry for a lane the fixture carries and do not park");
    let stamp = stamp.as_str().unwrap();
    let at = unix(stamp);
    let sentinel = rules["parked_expires_at"].as_str().unwrap();

    for (clock, expected) in [(at - 1, stamp), (at + 1, sentinel)] {
        fs::write(&fixture.config, CANDIDATE).unwrap();
        succeeded(&fixture.run(clock));
        let written = document(&fixture.config_text());
        let leg = all_legs(&written)
            .into_iter()
            .find(|leg| leg["id"].as_str() == Some(lane.as_str()))
            .unwrap_or_else(|| panic!("lane {lane} is missing after the run"));
        assert_eq!(
            datetime_text(&leg["expires_at"]).as_deref(),
            Some(expected),
            "clock {clock} against the declared {stamp} did not decide lane {lane} as expected"
        );
    }
}

#[test]
fn a_declared_alias_another_model_owns_is_skipped_with_a_warning() {
    // A declared spelling that a surviving model already answers to as its
    // name or as an alias is not written. The target keeps every spelling no
    // other model owns, and the run succeeds with a warning naming the
    // spelling, the target and the owner: a duplicate alias is a skipped
    // declaration, never a rejection and never a deleted rule.
    let fixture = Fixture::new();
    fs::write(
        &fixture.config,
        r#"
[[models]]
name = "owner-by-name"

[[models]]
aliases = ["owner-alias"]
name = "owner-by-alias"

[[models]]
aliases = ["mine"]
name = "target-add"

[[models]]
name = "target-any"
"#,
    )
    .unwrap();
    fs::write(
        &fixture.patch,
        r#"
schema_version = 2

[alias_add]
target-add = ["owner-by-name", "owner-alias", "free"]

[alias_any]
target-any = ["owner-by-name", "any-free"]
"#,
    )
    .unwrap();

    let output = fixture.run(NOW);
    let stdout = succeeded(&output);
    assert!(stdout.contains("regen:"), "no summary line: {stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "alias \"owner-by-name\" is not added to target-add: owner-by-name already owns that spelling",
        "alias \"owner-alias\" is not added to target-add: owner-by-alias already owns that spelling",
        "alias \"owner-by-name\" is not added to target-any: owner-by-name already owns that spelling",
    ] {
        assert!(
            stderr.contains(expected),
            "missing warning {expected:?} in {stderr}"
        );
    }

    let written = document(&fixture.config_text());
    assert_eq!(
        aliases_of(&written, "target-add"),
        vec!["mine".to_owned(), "free".to_owned()],
        "the target aliases are not the ones no other model owns"
    );
    assert_eq!(
        aliases_of(&written, "target-any"),
        vec!["any-free".to_owned()],
        "[alias_any] did not keep the free spelling"
    );
    assert_eq!(
        aliases_of(&written, "owner-by-alias"),
        vec!["owner-alias".to_owned()],
        "the owner lost a spelling"
    );
}

/// The declared alias edits run last, against the models the whole run keeps.
/// A spelling `remove_models` frees is available; one another surviving model
/// answers to is not; and one `remove_aliases` drops is not written either,
/// because the alias filter still runs after an addition. The same candidate
/// in reverse model order must produce the same aliases and the same warnings,
/// so document order never decides which target keeps a shared spelling.
#[test]
fn the_alias_spelling_verdict_does_not_depend_on_model_order() {
    let blocks = [
        r#"
[[models]]
aliases = ["freed-by-drop"]
name = "owner-dropped"
"#,
        r#"
[[models]]
aliases = ["dropped-everywhere"]
name = "owner-filtered"
"#,
        r#"
[[models]]
name = "taken-by-name"
"#,
        r#"
[[models]]
aliases = ["taken-by-alias"]
name = "owner-alias"
"#,
        r#"
[[models]]
aliases = ["mine"]
name = "recipient"
"#,
        r#"
[[models]]
name = "recipient-any"
"#,
    ];
    let patch = r#"
schema_version = 2

remove_models = ["owner-dropped"]
remove_aliases = ["dropped-everywhere"]

[alias_filter]
factory_prefix = "factory/"
suffixes = []

[alias_add]
recipient = ["freed-by-drop", "dropped-everywhere", "taken-by-name", "taken-by-alias", "shared-free"]

[alias_any]
recipient-any = ["shared-free", "taken-by-name", "any-only"]
"#;

    let mut runs = Vec::new();
    for order in [blocks, {
        let mut reversed = blocks;
        reversed.reverse();
        reversed
    }] {
        let fixture = Fixture::new();
        fs::write(&fixture.config, order.concat()).unwrap();
        fs::write(&fixture.patch, patch).unwrap();
        let output = fixture.run(NOW);
        let stdout = succeeded(&output);
        assert!(stdout.contains("regen:"), "no summary line: {stdout}");
        runs.push((fixture, output));
    }

    let mut verdicts = Vec::new();
    for (fixture, output) in &runs {
        let written = document(&fixture.config_text());
        let mut aliases: Vec<(String, Vec<String>)> = written["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| {
                let name = model["name"].as_str().unwrap().to_owned();
                let mut list = aliases_of(&written, &name);
                list.sort();
                (name, list)
            })
            .collect();
        aliases.sort();
        let warnings: Vec<String> = String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter(|line| line.contains(" is not added to "))
            .map(str::to_owned)
            .collect();
        verdicts.push((aliases, warnings));
    }
    assert_eq!(
        verdicts[0], verdicts[1],
        "the alias result depends on model order"
    );

    let (aliases, warnings) = &verdicts[0];
    let of = |name: &str| {
        aliases
            .iter()
            .find(|(model, _)| model == name)
            .map(|(_, list)| list.clone())
            .unwrap_or_else(|| panic!("{name} is missing"))
    };
    assert_eq!(
        of("recipient"),
        vec![
            "freed-by-drop".to_owned(),
            "mine".to_owned(),
            "shared-free".to_owned(),
        ],
        "a spelling the run frees is not available to the declared target, or a spelling another model owns was written"
    );
    assert_eq!(
        of("recipient-any"),
        vec!["any-only".to_owned()],
        "the second target took a spelling another target got first"
    );
    assert!(
        of("owner-filtered").is_empty(),
        "the collapse did not free the spelling before the ownership table"
    );
    assert!(
        !warnings
            .iter()
            .any(|line| line.contains("dropped-everywhere")),
        "a spelling `remove_aliases` drops was still judged as owned: {warnings:?}"
    );
    for expected in [
        "recipient: taken-by-name already owns that spelling",
        "recipient: owner-alias already owns that spelling",
        "recipient-any: taken-by-name already owns that spelling",
        "recipient-any: recipient already owns that spelling",
    ] {
        assert!(
            warnings.iter().any(|line| line.contains(expected)),
            "missing warning {expected:?} in {warnings:?}"
        );
    }
}

fn aliases_of(document: &toml::Value, model_name: &str) -> Vec<String> {
    document["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"].as_str() == Some(model_name))
        .unwrap_or_else(|| panic!("{model_name} is missing"))
        .get("aliases")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|alias| alias.as_str().map(str::to_owned))
        .collect()
}

/// The text of a TOML datetime: a rewritten file carries a stamp as a bare
/// datetime value, not as a string.
fn datetime_text(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::Datetime(stamp) => Some(stamp.to_string()),
        toml::Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

/// Seconds since the epoch for a `YYYY-MM-DDTHH:MM:SSZ` stamp, so the test
/// does not depend on the host's `date`.
fn unix(stamp: &str) -> u64 {
    let digits = |range: std::ops::Range<usize>| stamp[range].parse::<i64>().unwrap();
    let (year, month, day) = (digits(0..4), digits(5..7), digits(8..10));
    let (hour, minute, second) = (digits(11..13), digits(14..16), digits(17..19));
    // Days from civil, Howard Hinnant's algorithm.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    (days * 86_400 + hour * 3_600 + minute * 60 + second) as u64
}
