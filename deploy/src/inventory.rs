//! Inventory guard: a regenerated configuration may add a model, a leg or a
//! credential, but it may not silently drop one the active slot serves.
//!
//! The deploy gate already compares billing classes of ids present in both
//! files, and the free-model-count check is only reached when a file-backed
//! probe key exists. Neither notices a model, a deployment or a credential
//! that the candidate no longer carries: a candidate missing all three is a
//! smaller catalog, not a changed id, and the gateway starts fine with it.
//! This guard reads both files with the same `ConfigInventory` parser the
//! gateway loads them with and fails the deploy before the idle slot starts
//! when anything the serving slot carries is gone.
//!
//! A removal is allowed only when the sweep named its model in
//! `dead-models.json`: that file is the evidence a lane was probed dead, and
//! the importer reads the same list as `--exclude-models`. Every other
//! removal, including any credential, fails. Additions are always allowed.
//!
//! This guard compares identity only. It never compares a billing class: a
//! candidate that keeps every id and flips `free` to `billed` passes here and
//! is refused by the billing gate, which owns that class of change.

use crate::Result;
use llmux_config::ConfigInventory;
use serde_json::Value;
use std::{collections::BTreeSet, fs, path::Path, time::SystemTime};

/// Load a configuration the way the gateway loads it. Both files sit in the
/// same root, so the discovered free lanes folded in from the catalog cache
/// are counted on both sides instead of only on the serving side.
fn load(path: &Path, label: &str) -> Result<ConfigInventory> {
    ConfigInventory::load(path).map_err(|error| {
        format!(
            "{label} {} is not a configuration the gateway loads: {error}",
            path.display()
        )
        .into()
    })
}

fn model_names(inventory: &ConfigInventory) -> BTreeSet<String> {
    inventory
        .models
        .iter()
        .map(|model| model.name.to_string())
        .collect()
}

fn deployment_ids(inventory: &ConfigInventory) -> BTreeSet<String> {
    inventory
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .map(|deployment| deployment.id.to_string())
        .collect()
}

fn credential_ids(inventory: &ConfigInventory) -> BTreeSet<String> {
    inventory
        .credentials
        .keys()
        .map(|credential| credential.to_string())
        .collect()
}

/// The model names the sweep recorded as dead, the only removals the
/// importer's own drop rule explains. A missing file is an empty list: a
/// first run has no sweep evidence and therefore may not remove anything.
///
/// The sweep writes `{"schema_version": 1, "run_id": …, "observed_at_unix": …,
/// "models": […]}`. A nonempty list without those fields is refused rather
/// than trusted: a hand-edited list is not evidence that a lane was probed
/// dead, and a bare JSON array cannot carry the run it came from. An empty
/// list explains no removal, so it needs no evidence and the legacy empty
/// `[]` keeps working.
fn dead_models(root: &Path) -> Result<BTreeSet<String>> {
    let path = root.join("dead-models.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => {
            return Err(format!("cannot read {}: {error}", path.display()).into());
        }
    };
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "{} is not the sweep's dead-model evidence (a JSON object with `models`, `run_id` and `observed_at_unix`): {error}",
            path.display()
        )
    })?;
    let listed = match &value {
        Value::Array(entries) if entries.is_empty() => return Ok(BTreeSet::new()),
        Value::Object(map) => map.get("models").cloned().ok_or_else(|| {
            format!(
                "{} carries no `models` list, so it cannot explain a removal",
                path.display()
            )
        })?,
        Value::Array(_) => {
            return Err(format!(
                "{} is a bare model list, not the sweep's evidence: it carries no run_id or observed_at_unix, so it cannot explain a removal",
                path.display()
            )
            .into());
        }
        _ => {
            return Err(format!(
                "{} is neither the sweep's evidence object nor an empty list",
                path.display()
            )
            .into());
        }
    };
    let names: Vec<String> = serde_json::from_value(listed).map_err(|error| {
        format!(
            "{} must carry `models` as a JSON array of model names from the sweep: {error}",
            path.display()
        )
    })?;
    if names
        .iter()
        .any(|name| name.is_empty() || name.contains('*'))
    {
        return Err(format!("{} lists an empty or wildcard model name", path.display()).into());
    }
    if names.is_empty() {
        return Ok(BTreeSet::new());
    }
    let schema = value.get("schema_version").and_then(Value::as_u64);
    if schema != Some(1) {
        return Err(format!(
            "{} lists a removal but declares no supported schema_version (expected 1)",
            path.display()
        )
        .into());
    }
    let run_id = value
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if run_id.trim().is_empty() {
        return Err(format!(
            "{} lists a removal but names no sweep run_id, so the list is not evidence a lane was probed dead",
            path.display()
        )
        .into());
    }
    let observed = value.get("observed_at_unix").and_then(Value::as_u64);
    let Some(observed_at_unix) = observed else {
        return Err(format!(
            "{} lists a removal but records no observed_at_unix",
            path.display()
        )
        .into());
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |span| span.as_secs());
    if observed_at_unix > now {
        return Err(format!(
            "{} was observed in the future ({observed_at_unix} > {now}); it cannot be sweep evidence yet",
            path.display()
        )
        .into());
    }
    Ok(names.into_iter().collect())
}

fn sample(names: &BTreeSet<String>) -> String {
    let mut listed: Vec<_> = names.iter().take(8).cloned().collect();
    if names.len() > listed.len() {
        listed.push(format!("and {} more", names.len() - listed.len()));
    }
    listed.join(", ")
}

fn describe(label: &str, lost: &BTreeSet<String>) -> Option<String> {
    (!lost.is_empty()).then(|| format!("{label}: {} ({})", lost.len(), sample(lost)))
}

/// Fail when the candidate drops a model, deployment or credential the active
/// slot serves, except a model the sweep named dead (its legs go with it).
pub(crate) fn check(root: &Path, slot: &str, candidate: &Path) -> Result<()> {
    let live_path = root.join(format!("llmux-{slot}.toml"));
    let live = load(&live_path, &format!("active slot {slot} configuration"))?;
    let candidate = load(candidate, "candidate configuration")?;
    let allowed = dead_models(root)?;

    let candidate_models = model_names(&candidate);
    let candidate_deployments = deployment_ids(&candidate);
    let candidate_credentials = credential_ids(&candidate);

    let mut lost_models = BTreeSet::new();
    let mut lost_deployments = deployment_ids(&live);
    lost_deployments.retain(|id| !candidate_deployments.contains(id));
    let mut lost_credentials = credential_ids(&live);
    lost_credentials.retain(|id| !candidate_credentials.contains(id));

    for model in &live.models {
        if candidate_models.contains(model.name.as_ref()) {
            continue;
        }
        if allowed.contains(model.name.as_ref()) {
            // The sweep named this model dead, so the importer drops it and
            // its legs on purpose.
            for deployment in &model.deployments {
                lost_deployments.remove(deployment.id.as_ref());
            }
        } else {
            lost_models.insert(model.name.to_string());
        }
    }

    let mut parts = Vec::new();
    if let Some(part) = describe("models dropped without sweep evidence", &lost_models) {
        parts.push(part);
    }
    if let Some(part) = describe(
        "deployments dropped without sweep evidence",
        &lost_deployments,
    ) {
        parts.push(part);
    }
    if let Some(part) = describe("credentials dropped", &lost_credentials) {
        parts.push(part);
    }
    if parts.is_empty() {
        return Ok(());
    }
    Err(format!(
        "candidate drops inventory the active slot serves; a deploy may only remove a model the sweep named in dead-models.json and may not remove a credential:\n  {}",
        parts.join("\n  ")
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "llmux2-inventory-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SERVED: &str =
        "[server]\nlisten = \"127.0.0.1:8090\"\n\n[[models]]\nname = \"test-model\"\n\
        [[models.deployments]]\nid = \"test-leg\"\nprovider = \"openai_responses\"\n\
        upstream_model = \"gpt-5-mini\"\nbilling = \"free\"\n";

    /// A candidate that is still a configuration the gateway loads, with the
    /// served model gone: the removal the evidence has to explain.
    const WITHOUT_SERVED: &str =
        "[server]\nlisten = \"127.0.0.1:8090\"\n\n[[models]]\nname = \"other-model\"\n\
        [[models.deployments]]\nid = \"other-leg\"\nprovider = \"openai_responses\"\n\
        upstream_model = \"gpt-5-mini\"\nbilling = \"free\"\n";

    /// The M11 shape: same model, leg and credential ids, one billing class
    /// flipped. Item 3 compares identity only, so the guard must pass and
    /// leave the class change to the billing gate.
    #[test]
    fn the_guard_compares_identity_and_not_a_billing_class() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), SERVED).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            SERVED.replace("billing = \"free\"", "billing = \"billed\""),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a billing flip keeps every id and is not an inventory drop");
    }

    #[test]
    fn a_nonempty_dead_list_without_sweep_evidence_cannot_explain_a_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), SERVED).unwrap();
        fs::write(
            dir.0.join("dead-models.json"),
            r#"{"schema_version": 1, "models": ["test-model"]}"#,
        )
        .unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, WITHOUT_SERVED).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("run_id"), "{error}");
    }

    #[test]
    fn a_bare_model_list_cannot_explain_a_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), SERVED).unwrap();
        fs::write(dir.0.join("dead-models.json"), "[\"test-model\"]").unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, WITHOUT_SERVED).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("bare model list"), "{error}");
    }

    #[test]
    fn a_swept_model_with_run_evidence_may_be_removed() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), SERVED).unwrap();
        let observed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |span| span.as_secs());
        fs::write(
            dir.0.join("dead-models.json"),
            format!(
                r#"{{"schema_version": 1, "run_id": "probe-1", "observed_at_unix": {observed}, "models": ["test-model"]}}"#
            ),
        )
        .unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, WITHOUT_SERVED).unwrap();
        check(&dir.0, "a", &candidate).expect("the sweep's own evidence explains the removal");
    }

    #[test]
    fn an_empty_list_needs_no_evidence() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), SERVED).unwrap();
        fs::write(dir.0.join("dead-models.json"), "[]").unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, SERVED).unwrap();
        check(&dir.0, "a", &candidate).expect("nothing removed, nothing to explain");
    }
}
