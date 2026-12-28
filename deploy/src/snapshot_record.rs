//! `llmux2-deploy snapshot-record`: the tracked snapshot producer's second
//! half.
//!
//! The regeneration input is a retained snapshot plus `<snapshot>.manifest.json`
//! (I3). The wrapper refuses to regenerate from a snapshot whose producer did
//! not state when the input was observed, which source produced it, and which
//! models, deployments and credentials it covers. The box's dump and filter
//! wrote neither, so a retained snapshot could only be imported by trusting
//! the file's mtime.
//!
//! This stage writes that statement. It reads the snapshot bytes only to prove
//! they exist and are a secret file, loads the serving slot the way the gateway
//! loads it, and records the serving inventory as the set the snapshot is taken
//! over. `snapshot::check` then compares that set with the slot it is about to
//! regenerate: a serving inventory that has moved past the observation stops the
//! prune before the candidate is removed or the importer reads the bytes. The
//! stage writes no key material: the manifest carries ids and counts, never a
//! value from the snapshot.

use crate::{atomic_write, Result};
use llmux_config::ConfigInventory;
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub(crate) fn manifest_path(snapshot: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", snapshot.display()))
}

fn installed_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Mode the snapshot must carry: it holds the provider keys the dump
/// decrypted. The wrapper refuses anything looser, so the producer refuses it
/// first and names the file.
fn private_mode(path: &Path) -> Result<()> {
    let mode = fs::metadata(path)
        .map_err(|error| {
            format!(
                "cannot read the mode of snapshot {}: {error}",
                path.display()
            )
        })?
        .permissions()
        .mode()
        & 0o777;
    match mode {
        0o600 | 0o400 => Ok(()),
        _ => Err(format!(
            "snapshot {} is mode {mode:o}; it holds decrypted provider keys, so the producer must write it 0600 before recording the manifest",
            path.display()
        )
        .into()),
    }
}

/// Write the manifest beside `export` and return a one-line summary.
///
/// `observed_at` defaults to the wall clock. It is the moment the input was
/// observed, not the moment this statement was written, so a `--observed-at`
/// older than the freshness window is recorded as-is and refused by the
/// wrapper's check rather than silently re-stamped.
pub(crate) fn record(
    export: &Path,
    active: &Path,
    source: &str,
    observed_at: Option<u64>,
) -> Result<String> {
    let bytes = fs::read(export)
        .map_err(|error| format!("cannot read snapshot {}: {error}", export.display()))?;
    if bytes.is_empty() {
        return Err(format!("snapshot {} is empty", export.display()).into());
    }
    private_mode(export)?;
    if source.trim().is_empty() {
        return Err(
            "snapshot-record: --source must name the producer; an empty source states nothing"
                .into(),
        );
    }
    let now = installed_now();
    let observed_at = observed_at.unwrap_or(now);
    if observed_at > now {
        return Err(format!(
            "snapshot-record: --observed-at {observed_at} is in the future of now {now}; an observation cannot be recorded ahead of itself"
        )
        .into());
    }

    let serving = ConfigInventory::load(active).map_err(|error| {
        format!(
            "active slot configuration {} is not one the gateway loads: {error}",
            active.display()
        )
    })?;
    let models: BTreeSet<String> = serving
        .models
        .iter()
        .map(|model| model.name.to_string())
        .collect();
    let deployments: BTreeSet<String> = serving
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .map(|deployment| deployment.id.to_string())
        .collect();
    let credentials: BTreeSet<String> = serving
        .credentials
        .keys()
        .map(|credential| credential.to_string())
        .collect();

    let manifest = json!({
        "schema_version": crate::snapshot::MANIFEST_SCHEMA_VERSION,
        "observed_at_unix": observed_at,
        "source": source.trim(),
        "models": models.iter().collect::<Vec<_>>(),
        "deployments": deployments.iter().collect::<Vec<_>>(),
        "credentials": credentials.iter().collect::<Vec<_>>(),
    });
    let text = serde_json::to_vec(&manifest)
        .map_err(|error| format!("cannot encode the snapshot manifest: {error}"))?;
    let path = manifest_path(export);
    // Written only after the bytes it describes exist: the freshness check
    // refuses a statement older than the snapshot, and a statement written
    // first would be about bytes nobody observed.
    atomic_write(&path, |file| std::io::Write::write_all(file, &text), 0o600)
        .map_err(|error| format!("cannot write snapshot manifest {}: {error}", path.display()))?;
    Ok(format!(
        "snapshot recorded: observed {observed_at} from {}; covers {} models, {} deployments, {} credentials",
        source.trim(),
        models.len(),
        deployments.len(),
        credentials.len()
    ))
}
