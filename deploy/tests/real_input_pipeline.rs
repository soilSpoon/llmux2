//! The pair the box wrote on 2026-12-28, replayed through the stages this
//! repository owns: the declared catalogue in `deploy/site-patch.toml` applied
//! to the real candidate, then the post-patch trusted guard on the result.
//!
//! A hand-written fixture states the shapes a test author thought of. These
//! bytes state the shapes the box actually serves, so a rule that reads a lane,
//! an expiry or a priority the wrong way shows up here.
//!
//! The box keeps its secrets in files under `/home/opc`, which this host does
//! not have. The test therefore points every `file:` reference at a synthetic
//! file holding public marker bytes, the same substitution the import stage
//! makes for a reference that lives on the deploy host. Routing, class,
//! credential and priority bytes stay exactly as the box wrote them, so the
//! rules and the guard see the box's own lanes.
use std::{
    collections::BTreeMap,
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
    fn site_patch(&self) {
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
    }

    /// Point every `file:` reference at a readable file of marker bytes. Both
    /// documents share one mapping, so a reference the served slot and the
    /// patched copy both use still compares equal, exactly as the guard expects
    /// on the box.
    ///
    /// `llmux-config` compares `server.key_policies[].key` with the configured
    /// client keys by *resolved value*, and the box's policy names
    /// `secrets/client-1`, whose key material is one of the configured client
    /// keys under another path. The two paths stay distinct here and only
    /// share bytes, so the validity check passes without merging any reference
    /// string the guard compares.
    ///
    /// The same parser loads the `autoclaw_portal` account state and refuses
    /// the config without it, so a credential's `state_file` also points at a
    /// marker file on this host. Both documents share that mapping too, which
    /// keeps the `state_file` field the guard compares equal.
    fn resolve_references(&self) {
        let served = fs::read_to_string(&self.served).unwrap();
        let patched = fs::read_to_string(&self.candidate).unwrap();
        let mut paths = reference_paths(&served);
        paths.extend(reference_paths(&patched));
        paths.sort();
        paths.dedup();
        let mut mapping = BTreeMap::new();
        let mut markers = BTreeMap::new();
        for (index, path) in paths.iter().enumerate() {
            let file = self.secrets.join(format!("reference-{index}.key"));
            mapping.insert(path.clone(), file.to_string_lossy().into_owned());
            markers.insert(path.clone(), format!("public-validation-only-{index}"));
        }
        if let Some(marker) = markers
            .get("/home/opc/llmux2/secrets/client-personal.key")
            .cloned()
        {
            markers.insert("/home/opc/llmux2/secrets/client-1".to_owned(), marker);
        }
        for (path, file) in &mapping {
            fs::write(file, markers.get(path).unwrap()).unwrap();
        }
        let served = rewrite_references(&served, &mapping);
        let patched = rewrite_references(&patched, &mapping);
        let mut states = state_file_paths(&served);
        states.extend(state_file_paths(&patched));
        states.sort();
        states.dedup();
        let mut state_mapping = BTreeMap::new();
        for (index, path) in states.iter().enumerate() {
            let file = self.root.join(format!("state-{index}.json"));
            fs::write(&file, STATE_JSON).unwrap();
            state_mapping.insert(path.clone(), file.to_string_lossy().into_owned());
        }
        fs::write(&self.served, rewrite_state_files(&served, &state_mapping)).unwrap();
        fs::write(
            &self.candidate,
            rewrite_state_files(&patched, &state_mapping),
        )
        .unwrap();
    }

    /// The guard as `prune.sh` runs it, parked list included: a served supply
    /// the released list parks is the site's decision, not a regression, and
    /// this pair parks `deepseek-v4.1-flash-1017-1` because regeneration flips
    /// its class from free to billed.
    fn verify(&self) -> Result<Vec<String>, String> {
        let parked = Path::new(env!("CARGO_MANIFEST_DIR")).join("parked-legs.toml");
        llmux_import::verify_trusted_config(
            &self.candidate,
            &self.served,
            &self.secrets,
            Some(&parked),
            None,
        )
    }
}

impl Drop for RealPair {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn reference_end(tail: &str) -> usize {
    tail.find(|character: char| {
        matches!(character, '"' | '\'' | ']' | '}' | ',') || character.is_whitespace()
    })
    .unwrap_or(tail.len())
}

fn reference_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find("file:") {
        let tail = &rest[index + "file:".len()..];
        let end = reference_end(tail);
        let path = &tail[..end];
        if path.starts_with('/') && !path.is_empty() {
            paths.push(path.to_owned());
        }
        rest = &tail[end..];
    }
    paths
}

fn rewrite_references(text: &str, mapping: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("file:") {
        out.push_str(&rest[..index + "file:".len()]);
        let tail = &rest[index + "file:".len()..];
        let end = reference_end(tail);
        let path = &tail[..end];
        out.push_str(mapping.get(path).map(String::as_str).unwrap_or(path));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The public marker state an `autoclaw_portal` credential needs before the
/// config parser will accept it: the box's state file holds the signed-in
/// account's tokens, so the test states the four fields with marker bytes and
/// never touches the account.
const STATE_JSON: &str = r#"{
  "api_base_url": "https://autoclaw.example",
  "access_token": "public-validation-only",
  "refresh_token": "public-validation-only",
  "device_id": "public-validation-only"
}"#;

fn state_file_value(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim_start();
    let after_key = trimmed.strip_prefix("state_file")?;
    let after_eq = after_key.trim_start().strip_prefix('=')?.trim_start();
    let quoted = after_eq.strip_prefix('"')?;
    let (path, tail) = quoted.split_once('"')?;
    if path.is_empty() || !path.starts_with('/') {
        return None;
    }
    let start = line.len() - tail.len() - path.len() - 1;
    Some((&line[..start], path, &line[start + path.len()..]))
}

fn state_file_paths(text: &str) -> Vec<String> {
    text.split_inclusive('\n')
        .filter_map(|line| state_file_value(line.strip_suffix('\n').unwrap_or(line)))
        .map(|(_, path, _)| path.to_owned())
        .collect()
}

fn rewrite_state_files(text: &str, mapping: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        match state_file_value(body) {
            Some((prefix, path, suffix)) => {
                out.push_str(prefix);
                out.push_str(mapping.get(path).map(String::as_str).unwrap_or(path));
                out.push_str(suffix);
            }
            None => out.push_str(body),
        }
        out.push_str(newline);
    }
    out
}

/// The real candidate survives the real catalogue and the guard: every lane the
/// patch reclassifies still carries the supply the slot serves, so a refusal
/// here would mean a rule and the guard disagree about the box's own config.
#[test]
fn the_box_pair_passes_the_declared_catalogue_and_the_guard() {
    let pair = RealPair::new();
    pair.site_patch();
    let patched = fs::read_to_string(&pair.candidate).unwrap();
    toml::from_str::<toml::Value>(&patched).expect("the patch stage writes a parseable candidate");
    assert!(
        patched.contains("[[models]]"),
        "the patched candidate must still carry its models"
    );
    pair.resolve_references();
    let warnings = pair
        .verify()
        .expect("the box's own pair must pass the trusted free-route guard");
    for warning in &warnings {
        assert!(!warning.is_empty(), "a warning must say what it saw");
    }
}
