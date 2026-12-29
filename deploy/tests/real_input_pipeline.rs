//! The pair the box wrote on 2026-12-28, replayed through every stage this
//! repository owns, in the order `prune.sh` runs them: the importer regenerates
//! the candidate from an export and restores the served free routes, the
//! declared catalogue in `deploy/site-patch.toml` applies the site rules, and
//! `--verify-trusted` decides the config that would ship.
//!
//! A hand-written fixture states the shapes a test author thought of. These
//! bytes state the shapes the box actually serves, so a rule that reads a lane,
//! an expiry or a priority the wrong way shows up here.
//!
//! The box keeps its secrets in files under `/home/opc`, which a runner does
//! not have. The test points every `file:` reference at a synthetic file of
//! public marker bytes, the same substitution the import stage makes for a
//! reference that lives on the deploy host, and both documents share one
//! mapping so a reference the served slot and the candidate both use still
//! compares equal. Routing, class, credential and priority bytes stay exactly
//! as the box wrote them.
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

/// The export the importer reads. The box's own database dump is secret
/// material and is not committed, so the catalogue rows come from the
/// repository's synthetic export; the served slot, the candidate and the rules
/// are the real ones.
const EXPORT: &str = include_str!("fixtures/db-dump.json");

/// The clock the box's own replay stated, so every expiry rule reads the same
/// window the run did: 2026-12-26 03:43:43 UTC.
const NOW: u64 = 1_798_256_623;

/// The public marker state an `autoclaw_portal` credential needs before the
/// config parser accepts it. The box's state file holds a signed-in account's
/// tokens; the test never touches it.
const STATE_JSON: &str = r#"{"api_base_url":"https://autoclaw.example","access_token":"public-validation-only","refresh_token":"public-validation-only","device_id":"public-validation-only"}"#;

struct Replay {
    root: PathBuf,
    /// The serving slot, the importer's trusted copy.
    served: PathBuf,
    /// The candidate the box stated, the importer's site overlay.
    box_candidate: PathBuf,
    /// What the importer writes and the patch stage rewrites.
    candidate: PathBuf,
    /// Marker files the `file:` references point at.
    markers: PathBuf,
    /// The directory the importer writes its own secret files into.
    secrets: PathBuf,
}

impl Replay {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-real-import-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let served = root.join("served.toml");
        let box_candidate = root.join("box-next.toml");
        let candidate = root.join("llmux-next.toml");
        let markers = root.join("markers");
        let secrets = root.join("secrets");
        for dir in [&root, &markers, &secrets] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(&served, SERVED).unwrap();
        fs::write(&box_candidate, CANDIDATE).unwrap();
        Self {
            root,
            served,
            box_candidate,
            candidate,
            markers,
            secrets,
        }
    }

    /// The released list `prune.sh` passes to both the importer and the guard.
    fn parked(&self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("parked-legs.toml")
    }

    /// Point every `file:` reference at a readable file of marker bytes, and
    /// the `autoclaw_portal` state file at marker state.
    ///
    /// `llmux-config` compares `server.key_policies[].key` with the configured
    /// client keys by *resolved value*, and the box's policy names
    /// `secrets/client-1`, whose key material is one of the configured client
    /// keys under another path. The two paths stay distinct here and only
    /// share bytes, so the validity check passes without merging any reference
    /// string the guard compares.
    fn resolve_references(&self) {
        let served = fs::read_to_string(&self.served).unwrap();
        let candidate = fs::read_to_string(&self.box_candidate).unwrap();
        let mut paths = reference_paths(&served);
        paths.extend(reference_paths(&candidate));
        paths.sort();
        paths.dedup();
        let mut mapping = BTreeMap::new();
        let mut markers = BTreeMap::new();
        for (index, path) in paths.iter().enumerate() {
            let file = self.markers.join(format!("reference-{index}.key"));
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
        let candidate = rewrite_references(&candidate, &mapping);
        let mut states = state_file_paths(&served);
        states.extend(state_file_paths(&candidate));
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
            &self.box_candidate,
            rewrite_state_files(&candidate, &state_mapping),
        )
        .unwrap();
    }

    /// The importer as `prune.sh` runs it: the candidate is written from an
    /// export, the site overlay merges the box's own settings and rows, the
    /// served slot is the trusted copy whose free routes the stage restores,
    /// and the released parked list says which legs are absent on purpose.
    fn import(&self) -> Result<llmux_import::ImportReport, String> {
        llmux_import::import_with_options(
            EXPORT,
            &self.candidate,
            Some(&self.secrets),
            &llmux_import::ImportOptions {
                overlay: None,
                trusted_config: Some(&self.served),
                parked_legs: Some(&self.parked()),
                listen: Some("127.0.0.1:8090"),
                ..Default::default()
            },
        )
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

    /// The guard as `prune.sh` runs it, parked list included.
    fn verify(&self) -> Result<Vec<String>, String> {
        llmux_import::verify_trusted_config(
            &self.candidate,
            &self.served,
            &self.secrets,
            Some(&self.parked()),
            None,
        )
    }
}

/// Every model name the candidate carries, so a test can say what the export
/// produced before it judges a route.
fn model_names(text: &str) -> Vec<String> {
    let document = toml::from_str::<toml::Value>(text).unwrap();
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["name"].as_str().map(str::to_owned))
        .collect()
}

/// Every deployment whose credential the candidate does not define, as
/// `model`, deployment id and credential id: a config with one is not loadable.
fn unknown_credentials(text: &str) -> (Vec<(String, String, String)>, usize) {
    let document = toml::from_str::<toml::Value>(text).unwrap();
    let known: Vec<&str> = document
        .get("credentials")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|credential| credential.get("id").and_then(toml::Value::as_str))
        .collect();
    let mut out = Vec::new();
    let models = document.get("models").and_then(toml::Value::as_array);
    for model in models.into_iter().flatten() {
        let name = model
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        let deployments = model.get("deployments").and_then(toml::Value::as_array);
        for deployment in deployments.into_iter().flatten() {
            // A public keyless leg names no credential, so it names no unknown
            // one either.
            let Some(credential) = deployment.get("credential").and_then(toml::Value::as_str)
            else {
                continue;
            };
            if !known.contains(&credential) {
                out.push((
                    name.to_owned(),
                    deployment
                        .get("id")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    credential.to_owned(),
                ));
            }
        }
    }
    out.sort();
    out.dedup();
    (out, known.len())
}

/// The free rows the candidate carries for a model, as `id`, `base_url` and
/// `billing`, so a test can say which serve the model without a price.
fn free_rows(text: &str, name: &str) -> Vec<(String, String, String)> {
    let document = toml::from_str::<toml::Value>(text).unwrap();
    document["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["name"].as_str() == Some(name))
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .filter(|deployment| deployment["billing"].as_str() == Some("free"))
        .map(|deployment| {
            (
                deployment["id"].as_str().unwrap_or_default().to_owned(),
                deployment["base_url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                deployment["credential"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

fn reference_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find("file:") {
        let tail = &rest[index + "file:".len()..];
        let end = reference_end(tail);
        out.push(tail[..end].to_owned());
        rest = &tail[end..];
    }
    out
}

/// A reference ends at the quote that closed it, the whitespace that separates
/// it from the next field, or the end of the document.
fn reference_end(tail: &str) -> usize {
    tail.find(|c: char| c == '"' || c == '\n' || c.is_whitespace())
        .unwrap_or(tail.len())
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

#[test]
fn the_box_pair_survives_the_import_the_catalogue_and_the_guard() {
    let replay = Replay::new();
    replay.resolve_references();
    let report = replay
        .import()
        .unwrap_or_else(|error| panic!("the importer must accept the box pair: {error}"));
    assert!(
        report.deployments > 0,
        "the importer must emit a catalogue: {} models, {} deployments",
        report.models,
        report.deployments
    );
    let imported = fs::read_to_string(&replay.candidate).unwrap();
    let names = model_names(&imported);
    assert!(
        names.iter().any(|name| name == "gemma-4-31b-it"),
        "the emitted catalogue must carry the served model the box's own export states; \
         the import wrote {} models, starting with {:?}",
        names.len(),
        names.iter().take(8).collect::<Vec<_>>()
    );
    let restored = free_rows(&imported, "gemma-4-31b-it");
    assert!(
        !restored.is_empty(),
        "the importer must restore the served google free rows for gemma-4-31b-it; \
         the emitted candidate states {restored:?}"
    );
    assert!(
        restored
            .iter()
            .any(|(_, base_url, _)| base_url.contains("googleapis.com")),
        "the restored rows must be the served google lanes, not another supply: {restored:?}"
    );
    replay.site_patch();
    let patched = fs::read_to_string(&replay.candidate).unwrap();
    toml::from_str::<toml::Value>(&patched).expect("the patch stage writes a parseable candidate");
    let (unknown, defined) = unknown_credentials(&patched);
    assert!(
        unknown.is_empty(),
        "every deployment must name a credential the candidate defines; \
         the patched candidate defines {defined} credential(s), and {} deployment(s) \
         name another, starting with {:?}",
        unknown.len(),
        unknown.iter().take(8).collect::<Vec<_>>()
    );
    let warnings = replay.verify().unwrap_or_else(|error| {
        panic!("the box's own pair must pass the trusted free-route guard: {error}")
    });
    for warning in &warnings {
        assert!(!warning.is_empty(), "a warning must say what it saw");
    }
}
