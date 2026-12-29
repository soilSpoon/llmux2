//! The site patch on the 2026-12-29 box candidate, in real bytes.
//!
//! The candidate the box stated carried one duplicate spelling: the rule
//! `[alias_any] "cfp/zai-org/glm-4.7-flash" = ["cfpd/zai-org/glm-4.7-flash"]`
//! ran on an input where both models had no aliases, and `glm-4.7-flash` was
//! already the model name `cfpd/zai-org/glm-4.7-flash` answers to. The runtime
//! refused the result with `model names and aliases must be nonempty and
//! globally unique`. The fixture is the box's own candidate with only that
//! alias cleared, so running the tracked stage here puts the spelling back:
//! the pre-fix stage writes the duplicate and the runtime refuses the file;
//! the fixed stage skips it, warns, and the file loads.
//!
//! The fixture's `file:` references are box paths, not secrets. The test
//! copies both documents into a temporary directory and points every
//! reference at a file of public marker bytes before the stage runs, so the
//! runtime's own checks (client-key equality, credential references,
//! autoclaw state) are exercised without reading any account.

use llmux_config::RuntimeConfig;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
use toml::Value;

const CANDIDATE: &str = include_str!("fixtures/real-20261229/llmux-dup-alias-cleared.toml");
const RULES: &str = include_str!("../site-patch.toml");
/// 2026-12-28T00:00:00Z, the clock the tracked fixture pins.
const NOW: u64 = 1_798_416_000;
/// The box stores one configured client key under two paths. `llmux-config`
/// compares a key policy with `server.client_keys` by resolved bytes, so the
/// two paths must read the same marker.
const POLICY_KEY: &str = "file:/home/opc/llmux2/secrets/client-1";
const PERSONAL_KEY: &str = "file:/home/opc/llmux2/secrets/client-personal.key";

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    patch: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-regen-real-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let refs = root.join("refs");
        fs::create_dir(&refs).unwrap();

        let document: Value = toml::from_str(CANDIDATE).unwrap();
        let state_file = document
            .get("credentials")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|credential| credential.get("state_file").and_then(Value::as_str))
            .expect("the fixture carries the autoclaw state file")
            .to_owned();
        let state = refs.join("autoclaw-state.json");
        fs::write(
            &state,
            r#"{"api_base_url":"https://autoglm-api.autoglm.ai","access_token":"site-patch-marker-access","refresh_token":"site-patch-marker-refresh","device_id":"site-patch-marker-device"}"#,
        )
        .unwrap();

        let mut paths: BTreeMap<String, PathBuf> = BTreeMap::new();
        for reference in references(CANDIDATE).into_iter().chain(references(RULES)) {
            if paths.contains_key(&reference) {
                continue;
            }
            let path = refs.join(format!("key-{}", paths.len()));
            paths.insert(reference, path);
        }
        for (index, path) in paths.values().enumerate() {
            fs::write(path, marker(index)).unwrap();
        }
        // A key policy resolves to one configured client key; the box keeps
        // that key's material under a second path.
        let personal = paths
            .get(PERSONAL_KEY)
            .unwrap_or_else(|| panic!("the fixture carries {PERSONAL_KEY}"));
        let policy = paths
            .get(POLICY_KEY)
            .unwrap_or_else(|| panic!("the fixture carries {POLICY_KEY}"));
        fs::copy(personal, policy).unwrap();

        let config_text =
            mark(CANDIDATE, &paths).replace(&state_file, &state.display().to_string());
        let patch_text = mark(RULES, &paths);

        let config = root.join("llmux-next.toml");
        let patch = root.join("site-patch.toml");
        fs::write(&config, config_text).unwrap();
        fs::write(&patch, patch_text).unwrap();
        Self {
            root,
            config,
            patch,
        }
    }

    fn run(&self) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args([
                "site-patch",
                "--config",
                self.config.to_str().unwrap(),
                "--patch",
                self.patch.to_str().unwrap(),
                "--now",
                &NOW.to_string(),
            ])
            .env("HOME", &self.root)
            .output()
            .unwrap()
    }

    fn patched(&self) -> Value {
        toml::from_str(&fs::read_to_string(&self.config).unwrap()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Every `file:` reference in `text`, in first-seen order.
fn references(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut cursor = 0;
    while let Some(at) = text[cursor..].find("file:") {
        let start = cursor + at;
        let tail = &text[start..];
        let end = tail.find('"').unwrap_or(tail.len());
        found.push(tail[..end].to_owned());
        cursor = start + end;
    }
    found
}

fn marker(index: usize) -> String {
    format!("site-patch-marker-{index}")
}

/// Replace every `file:` reference with its marker file.
fn mark(text: &str, paths: &BTreeMap<String, PathBuf>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(at) = text[cursor..].find("file:") {
        let start = cursor + at;
        let tail = &text[start..];
        let end = tail.find('"').unwrap_or(tail.len());
        let reference = &tail[..end];
        out.push_str(&text[cursor..start]);
        match paths.get(reference) {
            Some(path) => out.push_str(&format!("file:{}", path.display())),
            None => out.push_str(reference),
        }
        cursor = start + end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn model<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("{name} is missing from the patched candidate"))
}

fn aliases(model: &Value) -> Vec<&str> {
    model
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

#[test]
fn the_real_candidate_loads_once_the_declared_alias_collision_is_skipped() {
    let fixture = Fixture::new();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "site-patch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The run must leave a configuration the runtime accepts. Before the fix
    // this is the incident itself: the rule wrote `cfpd/zai-org/glm-4.7-flash`
    // on a second model, which `llmux-server --check` refused with `model
    // names and aliases must be nonempty and globally unique`.
    RuntimeConfig::load(&fixture.config).unwrap_or_else(|error| {
        panic!(
            "the patched candidate does not load: {error}\n{}",
            fixture.config.display()
        )
    });

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "WARN site-patch: alias \"cfpd/zai-org/glm-4.7-flash\" is not added to cfp/zai-org/glm-4.7-flash: glm-4.7-flash already owns that spelling"
        ),
        "the skip is not reported with the spelling, the target and the owner: {stderr}"
    );

    let patched = fixture.patched();
    let target = model(&patched, "cfp/zai-org/glm-4.7-flash");
    assert!(
        aliases(target).is_empty(),
        "the duplicated spelling was still written on the target"
    );
    let owner = model(&patched, "glm-4.7-flash");
    assert!(
        aliases(owner).contains(&"cfpd/zai-org/glm-4.7-flash"),
        "the model that already owned the spelling lost it"
    );
}
