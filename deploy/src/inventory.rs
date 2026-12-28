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

use crate::Result;
use llmux_config::ConfigInventory;
use std::{collections::BTreeSet, fs, path::Path};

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
fn dead_models(root: &Path) -> Result<BTreeSet<String>> {
    let path = root.join("dead-models.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => {
            return Err(format!("cannot read {}: {error}", path.display()).into());
        }
    };
    let listed: Vec<String> = serde_json::from_str(&text).map_err(|error| {
        format!(
            "{} must be a JSON array of model names from the sweep: {error}",
            path.display()
        )
    })?;
    if listed.iter().any(|name| name.is_empty()) {
        return Err(format!("{} lists an empty model name", path.display()).into());
    }
    Ok(listed.into_iter().collect())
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
