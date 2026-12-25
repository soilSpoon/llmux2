//! `llmux2-deploy hold-drift`: stage A of the billing drift design keeps the
//! active class on a changed leg whose supply did not change, so the deploy
//! gate needs no acknowledgement for it; a leg whose id now carries another
//! supply keeps the candidate class and is left for an acknowledgement. The
//! step records the plan, provenance and build inputs the later stages read.
//! A hold that silently wrote nothing would also pass `prune`, so every
//! assertion here reads the files the next stage reads.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "llmux2-ops-drift-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = home.join("llmux2");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(
            root.join("active.json"),
            b"{\"slot\":\"a\",\"listen\":\"127.0.0.1:8090\"}",
        )
        .unwrap();
        fs::write(root.join("import.env"), b"IMPORT_FLAGS=()\n").unwrap();
        fs::write(root.join("site.toml"), b"[server]\n").unwrap();
        fs::write(root.join("export.snapshot.json"), b"{\"credentials\":[]}").unwrap();
        fs::write(root.join("dead-models.json"), b"[]").unwrap();
        fs::write(root.join("bin/llmux-import"), b"stub").unwrap();
        Self { root }
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.root.join(name), contents).unwrap();
    }

    fn observed_at(&self) -> &'static str {
        "1766700000"
    }

    fn run(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .arg("hold-drift")
            .arg("--config")
            .arg(self.root.join("llmux-next.toml"))
            .arg("--observed-at")
            .arg(self.observed_at())
            .arg("--import-env")
            .arg(self.root.join("import.env"))
            .arg("--snapshot")
            .arg(self.root.join("export.snapshot.json"))
            .arg("--site")
            .arg(self.root.join("site.toml"))
            .arg("--dead-models")
            .arg(self.root.join("dead-models.json"))
            .arg("--importer")
            .arg(self.root.join("bin/llmux-import"))
            .env("LLMUX2_OPS_ROOT", &self.root)
            .env("HOME", self.root.parent().unwrap())
            .output()
            .unwrap()
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root.parent().unwrap());
    }
}

// Every fixture below is a config the gateway itself can load: a missing
// `[server]` table or a deployment that names neither a credential nor
// `auth = "none"` with a provider is refused by the same loader the hold now
// reads its limits from, so a fixture the importer would never write cannot
// stand in for one it would.
fn model(name: &str, legs: &[(&str, &str)]) -> String {
    let mut out = format!("[server]\n\n[[models]]\nname = \"{name}\"\naliases = []\n");
    for (id, class) in legs {
        out.push_str(&format!(
            "\n[[models.deployments]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9000\"\nupstream_model = \"upstream-{id}\"\nauth = \"none\"\nprovider = \"openai\"\nbilling = \"{class}\"\n"
        ));
    }
    out
}

/// The same legs, each stating what lets a free class stand: the token cap
/// the gateway meters and the expiry the importer stamps on a free leg only.
/// An expiry alone is not an allowance, so the cap is what the hold reads.
fn limited_model(name: &str, legs: &[(&str, &str)]) -> String {
    let mut out = format!("[server]\n\n[[models]]\nname = \"{name}\"\naliases = []\n");
    for (id, class) in legs {
        out.push_str(&format!(
            "\n[[models.deployments]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9000\"\nupstream_model = \"upstream-{id}\"\nauth = \"none\"\nprovider = \"openai\"\nbilling = \"{class}\"\nexpires_at = 2027-01-01T00:00:00Z\nquota = {{ tpm = 1000 }}\n"
        ));
    }
    out
}

/// A one-leg model on a named credential, written out so a test can give the
/// two sides a different supply under the same id. The credential row states
/// no quota: a test that needs one adds it itself.
fn leg(
    id: &str,
    base_url: &str,
    upstream: &str,
    credential: &str,
    class: &str,
    extra: &str,
) -> String {
    format!(
        "[server]\n\n[[credentials]]\nkind = \"api_key\"\nid = \"{credential}\"\nprovider = \"openai\"\nkey = \"test\"\n\n[[models]]\nname = \"m\"\naliases = []\n\n[[models.deployments]]\nid = \"{id}\"\nbase_url = \"{base_url}\"\nupstream_model = \"{upstream}\"\ncredential = \"{credential}\"\nbilling = \"{class}\"\n{extra}"
    )
}

fn classes(path: &Path) -> BTreeMap<String, String> {
    let text = fs::read_to_string(path).unwrap();
    let value: toml::Value = toml::from_str(&text).unwrap();
    let mut out = BTreeMap::new();
    for model in value.get("models").unwrap().as_array().unwrap() {
        for leg in model.get("deployments").unwrap().as_array().unwrap() {
            let id = leg.get("id").unwrap().as_str().unwrap().to_owned();
            let class = leg
                .get("billing")
                .and_then(|class| class.as_str())
                .unwrap_or("billed")
                .to_owned();
            out.insert(id, class);
        }
    }
    out
}

/// The supply each leg is, apart from the class: what a re-used id must not
/// silently change. Read from the file the next stage will deploy.
fn supplies(path: &Path) -> BTreeMap<String, (String, String, String)> {
    let text = fs::read_to_string(path).unwrap();
    let value: toml::Value = toml::from_str(&text).unwrap();
    let mut out = BTreeMap::new();
    for model in value.get("models").unwrap().as_array().unwrap() {
        for leg in model.get("deployments").unwrap().as_array().unwrap() {
            let field = |name: &str| {
                leg.get(name)
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned()
            };
            out.insert(
                leg.get("id").unwrap().as_str().unwrap().to_owned(),
                (
                    field("base_url"),
                    field("upstream_model"),
                    field("credential"),
                ),
            );
        }
    }
    out
}

fn sha256(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(fs::read(path).unwrap());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn summary(output: &Output) -> Value {
    serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default(),
    )
    .unwrap_or_else(|error| {
        panic!(
            "hold-drift printed no summary ({error}): stdout {} stderr {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn ledger(fixture: &Fixture) -> Vec<Value> {
    fs::read_to_string(fixture.root().join("billing-drift/ledger.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The one plan file a run wrote, read the way the review after it will.
fn plan(fixture: &Fixture) -> Value {
    let state = fixture.root().join("billing-drift");
    let mut plans: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            (name.starts_with("plan-") && name.ends_with(".json")).then_some(name)
        })
        .collect();
    assert_eq!(plans.len(), 1, "one plan file: {plans:?}");
    serde_json::from_str(&fs::read_to_string(state.join(plans.remove(0))).unwrap()).unwrap()
}

#[test]
fn hold_drift_holds_what_is_safe_and_leaves_the_money_direction_for_an_ack() {
    let fixture = Fixture::new();
    // a: free -> billed, b: billed -> free, c: included -> billed, d: untouched.
    fixture.write(
        "llmux-a.toml",
        &limited_model(
            "m",
            &[
                ("a", "free"),
                ("b", "billed"),
                ("c", "included"),
                ("d", "billed"),
            ],
        ),
    );
    fixture.write(
        "llmux-next.toml",
        &limited_model(
            "m",
            &[
                ("a", "billed"),
                ("b", "free"),
                ("c", "billed"),
                ("d", "billed"),
            ],
        ),
    );
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // b is the only change the hold may take back: its active class spends
    // money, so keeping it cannot send free-only traffic anywhere new. For a
    // and c the class the hold would put back admits free-only traffic and
    // the importer says one more request on the leg costs money, so they stay
    // as the importer wrote them and the gate asks for an acknowledgement.
    let written = classes(&fixture.root().join("llmux-next.toml"));
    for (id, class) in [
        ("a", "billed"),
        ("b", "billed"),
        ("c", "billed"),
        ("d", "billed"),
    ] {
        assert_eq!(
            written.get(id).map(String::as_str),
            Some(class),
            "leg {id} reads the wrong class: {written:?}"
        );
    }

    let summary = summary(&output);
    assert_eq!(summary["held"], 1, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 2, "summary: {summary}");
    assert_eq!(summary["deferred_new_leg"], 0, "summary: {summary}");

    let rows = ledger(&fixture);
    assert_eq!(
        rows.len(),
        4,
        "one plan row, one hold row and two unheld rows: {rows:?}"
    );
    assert_eq!(rows[0]["action"], "plan");
    let held: Vec<_> = rows
        .iter()
        .filter(|row| row["action"] == "hold")
        .map(|row| row["leg"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(held, vec!["b"], "held legs: {rows:?}");
    let unheld: Vec<_> = rows
        .iter()
        .filter(|row| row["action"] == "unheld_needs_ack")
        .map(|row| row["leg"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(unheld, vec!["a", "c"], "legs left for an ack: {rows:?}");

    let plan = plan(&fixture);
    assert_eq!(plan["counts"]["changed"], 3, "plan: {plan}");
    assert_eq!(plan["counts"]["held"], 1, "plan: {plan}");
    assert_eq!(plan["counts"]["unheld"], 2, "plan: {plan}");
    assert_eq!(plan["counts"]["untouched"], 1, "plan: {plan}");
}

#[test]
fn hold_drift_records_provenance_and_build_inputs() {
    let fixture = Fixture::new();
    fixture.write("llmux-a.toml", &model("m", &[("a", "billed")]));
    fixture.write("llmux-next.toml", &model("m", &[("a", "free")]));
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for (name, config) in [
        ("billing-provenance.json", "llmux-next.toml"),
        ("llmux-a.billing-provenance.json", "llmux-a.toml"),
    ] {
        let provenance: Value =
            serde_json::from_str(&fs::read_to_string(fixture.root().join(name)).unwrap()).unwrap();
        assert_eq!(
            provenance["observed_at"], 1766700000,
            "{name}: {provenance}"
        );
        assert_eq!(
            provenance["config_sha256"],
            sha256(&fixture.root().join(config)),
            "{name} is not bound to {config}"
        );
        let legs = provenance["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 1, "{name}: {provenance}");
        assert_eq!(legs[0]["id"], "a", "{name}: {provenance}");
        assert_eq!(legs[0]["reason_code"], "unknown", "{name}: {provenance}");
        // Both sides now read the active class, so the record has to say so:
        // a provenance file that still claimed the importer's class would not
        // bind to the config a reader opens next to it.
        assert_eq!(
            legs[0]["class"], "billed",
            "{name} does not record the class the file carries: {provenance}"
        );
    }
    // The class the importer claimed before the hold is not lost: the plan and
    // the ledger keep it next to the class stage A kept.
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "hold"
            && row["leg"] == "a"
            && row["from"] == "billed"
            && row["to"] == "free"),
        "the importer's claim was not recorded: {rows:?}"
    );

    let inputs: Value = serde_json::from_str(
        &fs::read_to_string(fixture.root().join("import-inputs.json")).unwrap(),
    )
    .unwrap();
    for (field, file) in [
        ("snapshot", "export.snapshot.json"),
        ("import_env", "import.env"),
        ("site", "site.toml"),
        ("dead_models", "dead-models.json"),
        ("importer", "bin/llmux-import"),
    ] {
        assert_eq!(
            inputs["inputs"][field]["sha256"],
            sha256(&fixture.root().join(file)),
            "import-inputs {field}: {inputs}"
        );
    }
    assert_eq!(inputs["observed_at"], 1766700000, "inputs: {inputs}");
}

#[test]
fn hold_drift_changes_nothing_when_the_classes_already_match() {
    let fixture = Fixture::new();
    let config = model("m", &[("a", "free"), ("b", "billed")]);
    fixture.write("llmux-a.toml", &config);
    fixture.write("llmux-next.toml", &config);
    let held = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(summary(&output)["held"], 0, "nothing to hold");
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        held,
        "a no-drift run rewrote the candidate"
    );
    assert!(
        !fixture.root().join("billing-drift/ledger.jsonl").exists(),
        "a no-drift run wrote ledger rows"
    );
}

#[test]
fn hold_drift_records_a_new_free_leg_and_leaves_it_in_the_candidate() {
    let fixture = Fixture::new();
    fixture.write("llmux-a.toml", &model("m", &[("a", "billed")]));
    fixture.write(
        "llmux-next.toml",
        &model("m", &[("a", "billed"), ("b", "free")]),
    );
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Stage A neither admits nor removes a new free claim: it names the claim
    // so the review that still has to happen is visible, and the model keeps
    // all its legs.
    let held = classes(&fixture.root().join("llmux-next.toml"));
    assert_eq!(
        held.get("b").map(String::as_str),
        Some("free"),
        "the new free claim was dropped from the candidate: {held:?}"
    );
    assert_eq!(summary(&output)["deferred_new_leg"], 1);
    let rows = ledger(&fixture);
    assert!(
        rows.iter()
            .any(|row| row["action"] == "deferred_new_leg" && row["leg"] == "b"),
        "the new free claim was not recorded: {rows:?}"
    );
}

#[test]
fn hold_drift_keeps_a_model_whose_only_leg_is_a_new_free_claim() {
    let fixture = Fixture::new();
    fixture.write("llmux-a.toml", &model("m", &[("a", "billed")]));
    fixture.write("llmux-next.toml", &model("m", &[("n", "free")]));
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift invalidated a model over a recorded free claim: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // No class changed, so the file must stay byte for byte; only the record
    // of the claim is new.
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "a run with nothing to hold rewrote the candidate"
    );
    assert_eq!(summary(&output)["deferred_new_leg"], 1);
    let rows = ledger(&fixture);
    assert!(
        rows.iter()
            .any(|row| row["action"] == "deferred_new_leg" && row["leg"] == "n"),
        "the only leg of the model was not recorded: {rows:?}"
    );
}

#[test]
fn hold_records_a_reused_leg_id_as_unheld_without_rewriting_it() {
    let fixture = Fixture::new();
    // A nested free leg died, so the importer renumbered the paid leg that
    // survived into its id: the id matches, the supply does not. Handing that
    // leg the free class would install a paid route as free supply before
    // anyone reviewed it. The lane keeps the class the importer wrote and its
    // own supply, is recorded for the gate's acknowledgement, and the file is
    // not rewritten at all.
    fixture.write(
        "llmux-a.toml",
        &leg(
            "m-0",
            "https://free.example/v1",
            "free-upstream",
            "free-credential",
            "free",
            "expires_at = 2027-01-01T00:00:00Z\n",
        ),
    );
    fixture.write(
        "llmux-next.toml",
        &leg(
            "m-0",
            "https://paid.example/v1",
            "paid-upstream",
            "paid-credential",
            "billed",
            "",
        ),
    );
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "one re-used id stopped the hold: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "the hold rewrote a lane it must leave for an acknowledgement"
    );
    assert_eq!(
        classes(&fixture.root().join("llmux-next.toml"))
            .get("m-0")
            .map(String::as_str),
        Some("billed"),
        "the re-used id was handed the served free class"
    );
    let summary = summary(&output);
    assert_eq!(summary["held"], 0, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 1, "summary: {summary}");
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "unheld_needs_ack"
            && row["leg"] == "m-0"
            && row["from"] == "free"
            && row["to"] == "billed"
            && row["reason_code"] == "supply_changed"),
        "the re-used id was not recorded as a supply change: {rows:?}"
    );
    let plan = plan(&fixture);
    assert_eq!(plan["counts"]["unheld"], 1, "plan: {plan}");
    assert_eq!(plan["counts"]["held"], 0, "plan: {plan}");
    assert!(
        plan["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["leg"] == "m-0"
                && row["action"] == "unheld_needs_ack"
                && row["reason_code"] == "supply_changed"),
        "the plan did not record the re-used id as a supply change: {plan}"
    );
}

#[test]
fn hold_refuses_to_restore_a_free_class_that_states_no_limit() {
    let fixture = Fixture::new();
    // The same supply, regenerated as `included`: one more request on it costs
    // nothing, so the hold may consider keeping the free class, and it
    // refuses because the regeneration dropped the expiry the importer only
    // stamps on a free leg. Holding the free class back would leave a free
    // leg with no end and no allowance: unbounded free supply.
    fixture.write(
        "llmux-a.toml",
        &leg(
            "m-0",
            "https://free.example/v1",
            "u",
            "c",
            "free",
            "expires_at = 2027-01-01T00:00:00Z\n",
        ),
    );
    fixture.write(
        "llmux-next.toml",
        &leg("m-0", "https://free.example/v1", "u", "c", "included", ""),
    );
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "hold admitted an unbounded free class: {stderr}"
    );
    assert!(
        stderr.contains("m-0") && stderr.contains("free class"),
        "the refusal does not name the leg and the class it refused: {stderr}"
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "a refused hold rewrote the candidate"
    );
    assert!(
        !fixture.root().join("billing-drift/ledger.jsonl").exists(),
        "a refused hold wrote ledger rows"
    );
}

#[test]
fn hold_restores_a_free_class_that_still_states_its_limit() {
    let fixture = Fixture::new();
    // The regenerated leg costs nothing per request and still states the
    // allowance the free class stands on, so the hold may keep the served
    // class; it is a refusal of a missing limit, not of every change.
    let config = |class: &str| {
        leg(
            "m-0",
            "https://free.example/v1",
            "u",
            "c",
            class,
            "quota = { tpm = 1000 }\n",
        )
    };
    fixture.write("llmux-a.toml", &config("free"));
    fixture.write("llmux-next.toml", &config("included"));
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold refused a free class that still states its allowance: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        classes(&fixture.root().join("llmux-next.toml")),
        classes(&fixture.root().join("llmux-a.toml")),
        "the held candidate still differs from the active slot"
    );
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "hold"
            && row["leg"] == "m-0"
            && row["from"] == "free"
            && row["to"] == "included"),
        "the importer's claim was not recorded: {rows:?}"
    );
}

#[test]
fn hold_records_a_new_included_leg_as_included() {
    let fixture = Fixture::new();
    // The free pool is both `free` and `included`; a new included leg used to
    // fail the verification and stop prune on every run.
    fixture.write("llmux-a.toml", &model("m", &[("a", "billed")]));
    fixture.write(
        "llmux-next.toml",
        &model("m", &[("a", "billed"), ("n", "included")]),
    );
    let output = fixture.run();
    assert!(
        output.status.success(),
        "a new included leg stopped the hold: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let held = classes(&fixture.root().join("llmux-next.toml"));
    assert_eq!(
        held.get("n").map(String::as_str),
        Some("included"),
        "the new included leg was not left as the importer wrote it: {held:?}"
    );
    assert_eq!(summary(&output)["deferred_new_leg"], 1);
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "deferred_new_leg"
            && row["leg"] == "n"
            && row["to"] == "included"),
        "the ledger did not record the class the importer claimed: {rows:?}"
    );
    let plan = plan(&fixture);
    assert!(
        plan["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["leg"] == "n"
                && row["action"] == "deferred_new_leg"
                && row["to"] == "included"),
        "the plan did not record the class the importer claimed: {plan}"
    );
}

#[test]
fn hold_keeps_a_free_class_whose_only_cap_is_on_its_credential() {
    let fixture = Fixture::new();
    // The regeneration drops the leg's own expiry and quota, but the
    // credential the leg runs on still states a token cap, and the gateway
    // enforces that cap for free-only traffic. A hold that reads only the leg
    // row refuses here, so a leg that is in fact limited would stop prune on
    // every cycle.
    let credential = "[[credentials]]\nkind = \"api_key\"\nid = \"c\"\nprovider = \"openai\"\nkey = \"test\"\nquota = { tpm = 1000 }\n";
    let config = |class: &str| {
        format!(
            "[server]\n\n{credential}\n[[models]]\nname = \"m\"\naliases = []\n\n[[models.deployments]]\nid = \"m-0\"\nbase_url = \"https://free.example/v1\"\nupstream_model = \"u\"\ncredential = \"c\"\nbilling = \"{class}\"\n"
        )
    };
    fixture.write("llmux-a.toml", &config("free"));
    fixture.write("llmux-next.toml", &config("included"));
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold stopped on a leg whose credential states the cap: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        classes(&fixture.root().join("llmux-next.toml")),
        classes(&fixture.root().join("llmux-a.toml")),
        "held candidate still differs from the active slot"
    );
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "hold"
            && row["leg"] == "m-0"
            && row["from"] == "free"
            && row["to"] == "included"),
        "the importer's claim was not recorded: {rows:?}"
    );
}

#[test]
fn hold_refuses_a_free_class_whose_only_limit_is_an_expiry() {
    let fixture = Fixture::new();
    // An expiry alone is not an allowance: the gateway offers a free leg to
    // free-only traffic only when a token or priced cap is stated on the leg,
    // on its credential, on its shared group or on the budget of the credit
    // pool it draws on, and the expiry has not passed. The regenerated leg
    // costs nothing per request, so the hold may consider keeping the free
    // class, and it refuses because no cap is stated anywhere.
    let expiry = "expires_at = 2027-01-01T00:00:00Z\n";
    fixture.write(
        "llmux-a.toml",
        &leg("m-0", "https://free.example/v1", "u", "c", "free", expiry),
    );
    fixture.write(
        "llmux-next.toml",
        &leg(
            "m-0",
            "https://free.example/v1",
            "u",
            "c",
            "included",
            expiry,
        ),
    );
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "hold admitted a free class with no allowance anywhere: {stderr}"
    );
    assert!(
        stderr.contains("m-0") && stderr.contains("free class"),
        "the refusal does not name the leg and the class it refused: {stderr}"
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "a refused hold rewrote the candidate"
    );
    assert!(
        !fixture.root().join("billing-drift/ledger.jsonl").exists(),
        "a refused hold wrote ledger rows"
    );
}

#[test]
fn hold_refuses_a_free_class_whose_expiry_has_passed() {
    let fixture = Fixture::new();
    // A cap is stated, but the leg's end has already passed at the moment the
    // hold ran, so the gateway no longer offers it to free-only traffic. The
    // hold compares the expiry with the instant the run recorded, not with
    // the wall clock, so a rerun of the same observation decides the same way.
    let expired = "expires_at = 2025-01-01T00:00:00Z\nquota = { tpm = 1000 }\n";
    fixture.write(
        "llmux-a.toml",
        &leg("m-0", "https://free.example/v1", "u", "c", "free", expired),
    );
    fixture.write(
        "llmux-next.toml",
        &leg(
            "m-0",
            "https://free.example/v1",
            "u",
            "c",
            "included",
            expired,
        ),
    );
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "hold admitted a free class whose expiry has passed: {stderr}"
    );
    assert!(
        stderr.contains("m-0") && stderr.contains("free class"),
        "the refusal does not name the leg and the class it refused: {stderr}"
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "a refused hold rewrote the candidate"
    );
    assert!(
        !fixture.root().join("billing-drift/ledger.jsonl").exists(),
        "a refused hold wrote ledger rows"
    );
}

#[test]
fn hold_leaves_a_free_leg_the_importer_now_bills_for_acknowledgement() {
    let fixture = Fixture::new();
    // The account stopped being free, so the importer reclassified the leg as
    // billed. The credential's daily token cap stayed on the row, because the
    // importer writes that cap on paid accounts too, and an allowance is not
    // proof that a leg is free. Putting the free class back would keep
    // free-only traffic on an account that now bills, so the hold leaves the
    // leg as the importer wrote it and the deploy gate asks for an
    // acknowledgement for it.
    let credential = "[[credentials]]\nkind = \"api_key\"\nid = \"c\"\nprovider = \"openai\"\nkey = \"test\"\nquota = { tpm = 1000 }\n";
    let config = |class: &str| {
        format!(
            "[server]\n\n{credential}\n[[models]]\nname = \"m\"\naliases = []\n\n[[models.deployments]]\nid = \"m-0\"\nbase_url = \"https://free.example/v1\"\nupstream_model = \"u\"\ncredential = \"c\"\nbilling = \"{class}\"\n"
        )
    };
    fixture.write("llmux-a.toml", &config("free"));
    fixture.write("llmux-next.toml", &config("billed"));
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "the hold rewrote a leg it must leave for acknowledgement"
    );
    assert_eq!(
        classes(&fixture.root().join("llmux-next.toml"))
            .get("m-0")
            .map(String::as_str),
        Some("billed"),
        "the leg the importer bills was put back to free"
    );
    let summary = summary(&output);
    assert_eq!(summary["held"], 0, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 1, "summary: {summary}");
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "unheld_needs_ack"
            && row["leg"] == "m-0"
            && row["from"] == "free"
            && row["to"] == "billed"),
        "the leg left for acknowledgement was not recorded: {rows:?}"
    );
    let plan = plan(&fixture);
    assert_eq!(plan["counts"]["unheld"], 1, "plan: {plan}");
    assert!(
        plan["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["leg"] == "m-0"
                && row["action"] == "unheld_needs_ack"
                && row["to"] == "billed"),
        "the plan did not record the leg left for acknowledgement: {plan}"
    );
}

#[test]
fn hold_leaves_an_owned_subscription_leg_the_importer_now_bills_for_acknowledgement() {
    let fixture = Fixture::new();
    // An owned subscription is not free, but a free-only key that opted in
    // routes to it, so putting the class back on a leg the importer now bills
    // would send that traffic to an account that charges per request. The
    // credential's cap proves nothing here either: the importer writes it on
    // paid accounts too. The hold leaves the leg as the importer wrote it and
    // the deploy gate asks for an acknowledgement for it.
    let credential = "[[credentials]]\nkind = \"api_key\"\nid = \"c\"\nprovider = \"openai\"\nkey = \"test\"\nquota = { tpm = 1000 }\n";
    let config = |class: &str| {
        format!(
            "[server]\n\n{credential}\n[[models]]\nname = \"m\"\naliases = []\n\n[[models.deployments]]\nid = \"m-0\"\nbase_url = \"https://free.example/v1\"\nupstream_model = \"u\"\ncredential = \"c\"\nbilling = \"{class}\"\n"
        )
    };
    fixture.write("llmux-a.toml", &config("owned_subscription"));
    fixture.write("llmux-next.toml", &config("billed"));
    let candidate = fs::read(fixture.root().join("llmux-next.toml")).unwrap();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(fixture.root().join("llmux-next.toml")).unwrap(),
        candidate,
        "the hold rewrote a leg it must leave for acknowledgement"
    );
    assert_eq!(
        classes(&fixture.root().join("llmux-next.toml"))
            .get("m-0")
            .map(String::as_str),
        Some("billed"),
        "the leg the importer bills was put back to owned_subscription"
    );
    let summary = summary(&output);
    assert_eq!(summary["held"], 0, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 1, "summary: {summary}");
    let rows = ledger(&fixture);
    assert!(
        rows.iter().any(|row| row["action"] == "unheld_needs_ack"
            && row["leg"] == "m-0"
            && row["from"] == "owned_subscription"
            && row["to"] == "billed"),
        "the leg left for acknowledgement was not recorded: {rows:?}"
    );
    let plan = plan(&fixture);
    assert_eq!(plan["counts"]["unheld"], 1, "plan: {plan}");
}

#[test]
fn hold_records_a_reused_leg_id_for_ack_and_still_holds_the_rest() {
    let fixture = Fixture::new();
    // The production shape of 2026-12-26: a nested free leg was pruned, the
    // Cloudflare lane moved up onto `runcrate-gpt-oss-120b-0` and the paid
    // runcrate lane moved down to `-1`. Both ids match the active slot and
    // neither carries its supply any more, so neither class is theirs to
    // inherit. The step must not hand `-0` the served `billed` class (that
    // would install a free Cloudflare lane as paid supply) and must not stop
    // the whole run because of one such lane: both are left as the importer
    // wrote them, recorded for the gate's acknowledgement, and the unrelated
    // hold and untouched lane go through.
    let credentials = "\
[[credentials]]
kind = \"api_key\"
id = \"runcrate\"
provider = \"openai\"
key = \"test\"

[[credentials]]
kind = \"api_key\"
id = \"cloudflare\"
provider = \"openai\"
key = \"test\"

";
    let lanes =
        |zero: (&str, &str, &str, &str), one: (&str, &str, &str, &str), other_zero: &str| {
            format!(
                "[server]\n\n{credentials}\
[[models]]
name = \"gpt-oss-120b\"
aliases = []

[[models.deployments]]
id = \"runcrate-gpt-oss-120b-0\"
base_url = \"{0}\"
upstream_model = \"{1}\"
credential = \"{2}\"
billing = \"{3}\"

[[models.deployments]]
id = \"runcrate-gpt-oss-120b-1\"
base_url = \"{4}\"
upstream_model = \"{5}\"
credential = \"{6}\"
billing = \"{7}\"

[[models]]
name = \"other\"
aliases = []

[[models.deployments]]
id = \"other-0\"
base_url = \"http://127.0.0.1:9000\"
upstream_model = \"upstream-other-0\"
credential = \"runcrate\"
billing = \"{other_zero}\"

[[models.deployments]]
id = \"other-1\"
base_url = \"http://127.0.0.1:9001\"
upstream_model = \"upstream-other-1\"
credential = \"runcrate\"
billing = \"billed\"
",
                zero.0, zero.1, zero.2, zero.3, one.0, one.1, one.2, one.3
            )
        };
    const RUNCARTE: &str = "https://api.runcrate.ai/v1";
    const RUNCARTE_MODEL: &str = "openai/gpt-oss-120b";
    const CLOUDFLARE: &str = "https://api.cloudflare.com/client/v4/accounts/account/ai/v1";
    const CLOUDFLARE_MODEL: &str = "@cf/openai/gpt-oss-120b";
    // The active slot: the paid runcrate lane up at `-0`, the Cloudflare free
    // lane down at `-1`; `other-0` was billed and `other-1` billed.
    fixture.write(
        "llmux-a.toml",
        &lanes(
            (RUNCARTE, RUNCARTE_MODEL, "runcrate", "billed"),
            (CLOUDFLARE, CLOUDFLARE_MODEL, "cloudflare", "free"),
            "billed",
        ),
    );
    // The regeneration: Cloudflare free at `-0`, runcrate billed at `-1` — the
    // ids moved, the supplies did not — while `other-0` came back free on the
    // same supply (a hold the step may take) and `other-1` did not move.
    let candidate = lanes(
        (CLOUDFLARE, CLOUDFLARE_MODEL, "cloudflare", "free"),
        (RUNCARTE, RUNCARTE_MODEL, "runcrate", "billed"),
        "free",
    );
    fixture.write("llmux-next.toml", &candidate);
    let output = fixture.run();
    assert!(
        output.status.success(),
        "one re-used id stopped the whole hold: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The two re-used ids read the class the importer wrote, never the served
    // class, and the supply the importer wrote — the Cloudflare lane keeps
    // Cloudflare, the runcrate lane keeps runcrate.
    let written = classes(&fixture.root().join("llmux-next.toml"));
    assert_eq!(
        written.get("runcrate-gpt-oss-120b-0").map(String::as_str),
        Some("free"),
        "the re-used id was handed the served class: {written:?}"
    );
    assert_eq!(
        written.get("runcrate-gpt-oss-120b-1").map(String::as_str),
        Some("billed"),
        "the re-used id was handed the served class: {written:?}"
    );
    let supply = supplies(&fixture.root().join("llmux-next.toml"));
    assert_eq!(
        supply.get("runcrate-gpt-oss-120b-0"),
        Some(&(
            "https://api.cloudflare.com/client/v4/accounts/account/ai/v1".to_owned(),
            "@cf/openai/gpt-oss-120b".to_owned(),
            "cloudflare".to_owned()
        )),
        "the re-used id kept a supply that is not its own: {supply:?}"
    );
    // The rest still went through: the safe hold on `other-0` took back the
    // served billed class, and the untouched lane was not touched.
    assert_eq!(
        written.get("other-0").map(String::as_str),
        Some("billed"),
        "the safe hold did not happen: {written:?}"
    );
    assert_eq!(
        written.get("other-1").map(String::as_str),
        Some("billed"),
        "the untouched lane was rewritten: {written:?}"
    );

    let summary = summary(&output);
    assert_eq!(summary["held"], 1, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 2, "summary: {summary}");
    assert_eq!(summary["deferred_new_leg"], 0, "summary: {summary}");

    let plan = plan(&fixture);
    let rows = plan["rows"].as_array().unwrap();
    for id in ["runcrate-gpt-oss-120b-0", "runcrate-gpt-oss-120b-1"] {
        assert!(
            rows.iter().any(|row| row["leg"] == id
                && row["action"] == "unheld_needs_ack"
                && row["reason_code"] == "supply_changed"),
            "the re-used id was not recorded for an ack as a supply change: {plan}"
        );
    }
    assert!(
        rows.iter().any(|row| row["leg"] == "other-0"
            && row["action"] == "hold"
            && row["from"] == "billed"
            && row["to"] == "free"),
        "the safe hold was not recorded: {plan}"
    );
    let rows = ledger(&fixture);
    for id in ["runcrate-gpt-oss-120b-0", "runcrate-gpt-oss-120b-1"] {
        assert!(
            rows.iter().any(|row| row["leg"] == id
                && row["action"] == "unheld_needs_ack"
                && row["reason_code"] == "supply_changed"),
            "the ledger has no supply change row for the re-used id: {rows:?}"
        );
    }
}

#[test]
fn hold_records_lost_credentials_as_supply_changes_and_leaves_equal_classes_alone() {
    let fixture = Fixture::new();
    // The OCI census of 2026-12-26, shape 2: the serving slot's `vibe` lanes
    // use the site credential `upstream-mistral-vibe`, and the regeneration
    // carries no such credential, so 13 of them come back under the same id
    // on the paid `upstream-eb94287c` and claim `billed`. The id matches, the
    // supply does not. One more lane went billed -> free on the same paid
    // credential, and one stayed billed on a credential that changed under a
    // class that did not. The step must leave the 14 changed supplies at the
    // class the importer wrote, record exactly those 14 for an
    // acknowledgement, and not record the lane whose class did not change,
    // because the gate asks for no acknowledgement there. The 13 duplicate
    // `-1` siblings the regeneration dropped are gone, not changed.
    const SITE: &str = "upstream-mistral-vibe";
    const PAID: &str = "upstream-eb94287c";
    let head = format!(
        "[server]\n\n[[credentials]]\nkind = \"api_key\"\nid = \"{SITE}\"\nprovider = \"openai\"\nkey = \"test\"\n\n[[credentials]]\nkind = \"api_key\"\nid = \"{PAID}\"\nprovider = \"openai\"\nkey = \"test\"\n\n[[models]]\nname = \"vibe\"\naliases = []\n"
    );
    let lane = |id: &str, credential: &str, class: &str, extra: &str| {
        format!(
            "\n[[models.deployments]]\nid = \"{id}\"\nbase_url = \"https://api.mistral.ai/v1\"\nupstream_model = \"mistral-vibe\"\ncredential = \"{credential}\"\nbilling = \"{class}\"\n{extra}"
        )
    };
    let free = "expires_at = 2027-01-01T00:00:00Z\nquota = { tpm = 1000 }\n";
    let mut active = head.clone();
    for i in 0..13 {
        active.push_str(&lane(&format!("vibe-{i}"), SITE, "free", free));
        active.push_str(&lane(&format!("vibe-{i}-1"), SITE, "free", free));
    }
    active.push_str(&lane("vibe-paid-0", SITE, "billed", ""));
    active.push_str(&lane("vibe-steady-0", SITE, "billed", ""));
    let mut candidate = head;
    for i in 0..13 {
        candidate.push_str(&lane(&format!("vibe-{i}"), PAID, "billed", ""));
    }
    candidate.push_str(&lane("vibe-paid-0", PAID, "free", free));
    candidate.push_str(&lane("vibe-steady-0", PAID, "billed", ""));
    fixture.write("llmux-a.toml", &active);
    let imported = candidate.clone();
    fixture.write("llmux-next.toml", &imported);
    let output = fixture.run();
    assert!(
        output.status.success(),
        "a lost credential stopped the whole hold: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(fixture.root().join("llmux-next.toml")).unwrap(),
        imported,
        "the hold rewrote a lane it must leave for an acknowledgement"
    );
    let written = classes(&fixture.root().join("llmux-next.toml"));
    for i in 0..13 {
        assert_eq!(
            written.get(&format!("vibe-{i}")).map(String::as_str),
            Some("billed"),
            "the lost-credential lane was handed the served free class: {written:?}"
        );
    }
    assert_eq!(
        written.get("vibe-paid-0").map(String::as_str),
        Some("free"),
        "the billed -> free lane was handed the served billed class: {written:?}"
    );
    assert_eq!(
        written.get("vibe-steady-0").map(String::as_str),
        Some("billed"),
        "the equal-class lane changed class: {written:?}"
    );
    let supply = supplies(&fixture.root().join("llmux-next.toml"));
    for id in (0..13)
        .map(|i| format!("vibe-{i}"))
        .chain(["vibe-paid-0".to_owned(), "vibe-steady-0".to_owned()])
    {
        assert_eq!(
            supply
                .get(&id)
                .map(|(_, _, credential)| credential.as_str()),
            Some(PAID),
            "the re-used id kept a credential that is not the candidate's: {supply:?}"
        );
    }

    let summary = summary(&output);
    assert_eq!(summary["held"], 0, "summary: {summary}");
    assert_eq!(summary["unheld_needs_ack"], 14, "summary: {summary}");
    assert_eq!(summary["deferred_new_leg"], 0, "summary: {summary}");
    assert_eq!(summary["changed"], 14, "summary: {summary}");

    let plan = plan(&fixture);
    assert_eq!(plan["counts"]["unheld"], 14, "plan: {plan}");
    assert_eq!(plan["counts"]["held"], 0, "plan: {plan}");
    assert_eq!(plan["counts"]["changed"], 14, "plan: {plan}");
    let dropped: Vec<String> = (0..13).map(|i| format!("vibe-{i}-1")).collect();
    let rows = plan["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 14, "plan rows: {plan}");
    for row in rows {
        assert_eq!(row["action"], "unheld_needs_ack", "plan row: {row}");
        assert_eq!(row["reason_code"], "supply_changed", "plan row: {row}");
        let leg = row["leg"].as_str().unwrap();
        assert!(
            leg != "vibe-steady-0" && !dropped.iter().any(|id| id == leg),
            "the plan counted a leg that is not a changed supply: {row}"
        );
    }
    for i in 0..13 {
        assert!(
            rows.iter().any(|row| row["leg"] == format!("vibe-{i}")),
            "the lost-credential lane is missing from the plan: {plan}"
        );
    }
    assert!(
        rows.iter()
            .any(|row| row["leg"] == "vibe-paid-0" && row["to"] == "free"),
        "the billed -> free lane is missing from the plan: {plan}"
    );

    let rows: Vec<Value> = ledger(&fixture)
        .into_iter()
        .filter(|row| row["action"] != "plan")
        .collect();
    assert_eq!(rows.len(), 14, "ledger rows: {rows:?}");
    for row in &rows {
        assert_eq!(row["action"], "unheld_needs_ack", "ledger row: {row}");
        assert_eq!(row["reason_code"], "supply_changed", "ledger row: {row}");
        let leg = row["leg"].as_str().unwrap();
        assert!(
            leg != "vibe-steady-0" && !dropped.iter().any(|id| id == leg),
            "the ledger counted a leg that is not a changed supply: {row}"
        );
    }
}
