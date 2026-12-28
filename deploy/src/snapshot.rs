//! Snapshot freshness contract: the importer input must state when it was
//! observed, where it came from, and which models, deployments and
//! credentials it covers, and that coverage must still include everything
//! the serving slot carries.
//!
//! A retained snapshot outlives the supply it once described. Regenerating
//! from it is only safe while the set it was taken over still covers the
//! served inventory; once serving has moved past it, a prune would drop the
//! difference and remove supply nobody probed dead. The manifest is written
//! next to the snapshot by whichever producer owns the input, so this check
//! picks no input source: it refuses to run unless the producer stated its
//! observation and coverage, and it reads the snapshot bytes only to prove
//! they existed before the statement was made.
//!
//! Manifest schema (`<snapshot>.manifest.json`):
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "observed_at_unix": 1798151460,
//!   "source": "omniroute-sqlite-dump",
//!   "models": ["model name", "..."],
//!   "deployments": ["leg id", "..."],
//!   "credentials": ["credential id", "..."]
//! }
//! ```
//!
//! `now` and `max_age` are passed by the caller so a rerun of the same
//! observation decides the same way. A manifest that is missing, older than
//! the limit, older than the snapshot file it describes, or short of the
//! served inventory stops the run before the importer reads the snapshot.
//!
//! A producer that over-states its coverage is not left to this check alone:
//! the candidate it generates still goes through the deploy inventory guard,
//! which fails the deploy when a served model, leg or credential is actually
//! gone. This check closes the other direction: an under-stated or stale
//! snapshot stops before any regeneration happens.

use crate::Result;
use llmux_config::ConfigInventory;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub(crate) const MANIFEST_SCHEMA_VERSION: u64 = 1;

#[derive(Deserialize)]
struct Manifest {
    schema_version: u64,
    observed_at_unix: u64,
    source: String,
    models: Vec<String>,
    deployments: Vec<String>,
    credentials: Vec<String>,
}

fn manifest_path(snapshot: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", snapshot.display()))
}

fn set(names: Vec<String>, label: &str) -> Result<BTreeSet<String>> {
    if names.iter().any(|name| name.trim().is_empty()) {
        return Err(format!("snapshot manifest lists an empty {label} name").into());
    }
    Ok(names.into_iter().collect())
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

fn describe(label: &str, missing: &BTreeSet<String>) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let mut listed: Vec<_> = missing.iter().take(8).cloned().collect();
    if missing.len() > listed.len() {
        listed.push(format!("and {} more", missing.len() - listed.len()));
    }
    Some(format!(
        "{}: {} ({})",
        label,
        missing.len(),
        listed.join(", ")
    ))
}

fn modified(path: &Path) -> Result<u64> {
    let modified = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_err(|error| {
            format!(
                "cannot read modification time of {}: {error}",
                path.display()
            )
        })?
        .duration_since(UNIX_EPOCH)
        .map_err(|_| format!("{} has a modification time before 1970", path.display()))?;
    Ok(modified.as_secs())
}

/// Fail unless the snapshot's manifest is present, fresh, recorded after the
/// bytes it describes, and covers the serving inventory. Returns a one-line
/// summary on success.
pub(crate) fn check(snapshot: &Path, active: &Path, now: u64, max_age: u64) -> Result<String> {
    let snapshot_bytes = fs::read(snapshot)
        .map_err(|error| format!("cannot read snapshot {}: {error}", snapshot.display()))?;
    if snapshot_bytes.is_empty() {
        return Err(format!("snapshot {} is empty", snapshot.display()).into());
    }
    let path = manifest_path(snapshot);
    let text = fs::read_to_string(&path).map_err(|error| {
        format!(
            "no readable snapshot manifest at {}: the producer must record observed_at_unix, source and the model/deployment/credential set it covers ({error})",
            path.display()
        )
    })?;
    let manifest: Manifest = serde_json::from_str(&text).map_err(|error| {
        format!(
            "snapshot manifest {} is not valid JSON: {error}",
            path.display()
        )
    })?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "snapshot manifest {} has schema_version {}, not {}",
            path.display(),
            manifest.schema_version,
            MANIFEST_SCHEMA_VERSION
        )
        .into());
    }
    if manifest.source.trim().is_empty() {
        return Err(format!("snapshot manifest {} names no source", path.display()).into());
    }
    if manifest.observed_at_unix > now {
        return Err(format!(
            "snapshot manifest {} was observed at {} which is in the future of now {now}",
            path.display(),
            manifest.observed_at_unix
        )
        .into());
    }
    // The statement must be about these bytes: a snapshot copied in after the
    // manifest was written describes bytes nobody observed.
    let snapshot_modified = modified(snapshot)?;
    let manifest_modified = modified(&path)?;
    if manifest_modified < snapshot_modified {
        return Err(format!(
            "snapshot manifest {} was written before the snapshot bytes it describes; re-record the manifest after producing the snapshot",
            path.display()
        )
        .into());
    }
    let age = now - manifest.observed_at_unix;
    if age > max_age {
        return Err(format!(
            "snapshot {} is {age}s old, past the {max_age}s freshness limit; produce a fresh snapshot",
            snapshot.display()
        )
        .into());
    }

    let covered_models = set(manifest.models, "model")?;
    let covered_deployments = set(manifest.deployments, "deployment")?;
    let covered_credentials = set(manifest.credentials, "credential")?;

    // Load the serving slot the way the gateway loads it, so the discovered
    // free lanes the server folds in from its catalog cache count as served.
    let serving = ConfigInventory::load(active).map_err(|error| {
        format!(
            "active slot configuration {} is not one the gateway loads: {error}",
            active.display()
        )
    })?;

    let lost_models = &model_names(&serving) - &covered_models;
    let lost_deployments = &deployment_ids(&serving) - &covered_deployments;
    let lost_credentials = &credential_ids(&serving) - &covered_credentials;
    let mut parts = Vec::new();
    if let Some(part) = describe(
        "served models the snapshot manifest does not cover",
        &lost_models,
    ) {
        parts.push(part);
    }
    if let Some(part) = describe(
        "served deployments the snapshot manifest does not cover",
        &lost_deployments,
    ) {
        parts.push(part);
    }
    if let Some(part) = describe(
        "served credentials the snapshot manifest does not cover",
        &lost_credentials,
    ) {
        parts.push(part);
    }
    if !parts.is_empty() {
        return Err(format!(
            "snapshot {} disagrees with the serving slot; regenerating from it would drop served inventory:\n  {}",
            snapshot.display(),
            parts.join("\n  ")
        )
        .into());
    }

    Ok(format!(
        "snapshot fresh: observed {age}s ago from {}; covers {} models, {} deployments, {} credentials (serving fully covered)",
        manifest.source,
        covered_models.len(),
        covered_deployments.len(),
        covered_credentials.len()
    ))
}
