//! Repo-owned site postprocessor: build the site's extra deployments into the
//! regenerated candidate from a declared patch file instead of an untracked
//! script, and fail loudly when the anchor it names is not there.
//!
//! The site overlay carries settings the export does not. The box also ran a
//! local `site-patch.py` that inserted blocks under named models. That script
//! skipped a missing anchor (`continue`, `anchor_m=None`) and exited 0, so a
//! mis-attached or silently skipped block looked like a successful patch. This
//! module takes the same intent as data:
//!
//! ```toml
//! schema_version = 1
//!
//! [[patch]]
//! model = "deepseek-v4.1-flash-1017-1"
//! position = "last"          # or "first"; default "last"
//!
//! [patch.deployment]
//! id = "site-wo312-free-0"
//! billing = "free"
//! # ...any deployment fields the site adds
//! ```
//!
//! A file with `schema_version = 1` and no `[[patch]]` entries is a valid
//! no-op, so a site with no extra legs still declares the step.
//!
//! `schema_version = 2` is the regeneration rule set, the box's full
//! `site-patch.py` as data (`deploy/site-patch.toml`, executed by
//! `crate::regen`). This module reads only the version and dispatches; the
//! rules and their order live beside that engine, not here.
//!
//! Rules:
//! - The anchor model must exist; a missing anchor is an error, never a
//!   silent append at the end of the file or a skipped block.
//! - The deployment id must be new, or already present in that same model
//!   with exactly these fields (then the run is a no-op: reproducible).
//! - An id used under another model is an identity conflict and an error.
//! - After the edit the document is re-read from the bytes that are about to
//!   replace the candidate, and every declared block is checked to sit where
//!   the declaration put it: `first` blocks in declaration order at the head
//!   of their model, `last` blocks in declaration order at its tail. Anything
//!   else is a failed patch, not a warning.

use crate::Result;
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Deserialize)]
struct PatchFile {
    schema_version: u64,
    #[serde(default)]
    patch: Vec<PatchEntry>,
}

#[derive(Deserialize)]
struct PatchEntry {
    model: String,
    #[serde(default)]
    position: Position,
    /// `Option` so a declaration without `[patch.deployment]` reaches this
    /// module's own refusal instead of a serde "missing field" parse error
    /// that says nothing about what to add.
    #[serde(default)]
    deployment: Option<toml::Value>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Position {
    #[default]
    Last,
    First,
}

/// One declaration resolved to the id it inserts, kept for the write-back
/// check.
struct Declared {
    model: String,
    position: Position,
    deployment: toml::Value,
    id: String,
}

fn models_of(document: &toml::Value) -> Option<&Vec<toml::Value>> {
    document.get("models").and_then(toml::Value::as_array)
}

fn deployments(model: &toml::Value) -> Option<&Vec<toml::Value>> {
    model.get("deployments").and_then(toml::Value::as_array)
}

fn model_name(model: &toml::Value) -> Option<&str> {
    model.get("name").and_then(toml::Value::as_str)
}

fn deployment_id(deployment: &toml::Value) -> Option<&str> {
    deployment.get("id").and_then(toml::Value::as_str)
}

/// Deployment fields that would carry secret material. A deployment names a
/// credential by id; the key itself lives in the secrets directory, so a site
/// patch never needs a value here. The refusal names the field and never
/// echoes the value.
const SECRET_FIELDS: &[&str] = &[
    "api_key",
    "key",
    "token",
    "secret",
    "password",
    "auth_token",
    "access_token",
];

/// Headers that would smuggle a credential into the candidate. This is a
/// denylist of the shapes seen and the common auth headers, not an allowlist
/// of every HTTP header: a header under an unlisted name can still carry a
/// credential, which is why a deployment should name a credential id instead
/// of sending headers at all. Other headers (a version, a title) stay allowed.
const SECRET_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "cookie",
    "set-cookie",
    "x-auth-token",
    "x-access-token",
];

/// Refuse key material anywhere in a declared deployment: a secret-shaped
/// field or a secret-carrying header at any depth (a `[patch.deployment.extra]`
/// subtable or a header table), a `headers` value that is not a table (a
/// string cannot be checked and is a smuggling route), and userinfo in
/// `base_url` (`https://user:pass@host`). The refusal names the field path and
/// never echoes the value.
fn refuse_secret_fields(model: &str, id: &str, deployment: &toml::Value) -> Result<()> {
    if let Some(url) = deployment.get("base_url").and_then(toml::Value::as_str) {
        if let Ok(parsed) = url::Url::parse(url) {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(format!(
                    "site patch deployment {id} under model {model} puts credentials in base_url; a deployment names a credential id and base_url carries no userinfo"
                )
                .into());
            }
        }
    }
    refuse_secrets_at(model, id, deployment, "deployment")
}

fn refuse_secrets_at(model: &str, id: &str, value: &toml::Value, path: &str) -> Result<()> {
    match value {
        toml::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                refuse_secrets_at(model, id, item, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        toml::Value::Table(table) => {
            for (field, value) in table {
                let lower = field.to_ascii_lowercase();
                if SECRET_FIELDS.contains(&lower.as_str()) {
                    return Err(format!(
                        "site patch deployment {id} under model {model} declares the secret-shaped field {path}.{lower}; a deployment names a credential id and never carries key material"
                    )
                    .into());
                }
                if lower == "headers" && !value.is_table() {
                    return Err(format!(
                        "site patch deployment {id} under model {model} declares headers at {path} as a value that is not a table; headers must be a table so each name can be checked, and may not carry a credential"
                    )
                    .into());
                }
                if SECRET_HEADERS.contains(&lower.as_str()) {
                    return Err(format!(
                        "site patch deployment {id} under model {model} declares the secret-carrying header {lower} at {path}; headers may not carry a credential"
                    )
                    .into());
                }
                refuse_secrets_at(model, id, value, &format!("{path}.{field}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn find_model(models: &[toml::Value], name: &str) -> Option<usize> {
    models
        .iter()
        .position(|model| model_name(model) == Some(name))
}

/// Every place the id appears, as `(model index, deployment index)`.
fn find_all(models: &[toml::Value], id: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (model_index, model) in models.iter().enumerate() {
        for (deployment_index, deployment) in deployments(model).into_iter().flatten().enumerate() {
            if deployment_id(deployment) == Some(id) {
                found.push((model_index, deployment_index));
            }
        }
    }
    found
}

/// Apply every declared patch to the candidate in place. The written bytes
/// are proven to hold each block where the declaration says before they
/// replace the candidate.
///
/// `schema_version` selects the applier: 1 applies this module's declared
/// deployments, 2 hands the document to [`crate::regen`], which applies the
/// full tracked regeneration catalogue in `deploy/site-patch.toml`.
pub(crate) fn apply(config: &Path, patch: &Path, now: u64) -> Result<String> {
    let patch_text = fs::read_to_string(patch)
        .map_err(|error| format!("cannot read site patch {}: {error}", patch.display()))?;
    let declared: toml::Value = toml::from_str(&patch_text)
        .map_err(|error| format!("site patch {} is not valid TOML: {error}", patch.display()))?;
    match declared
        .get("schema_version")
        .and_then(toml::Value::as_integer)
    {
        Some(2) => crate::regen::apply(config, patch, now),
        Some(1) | None => apply_v1(config, patch, &patch_text),
        Some(other) => Err(format!(
            "site patch {} has schema_version {other}, not 1 or 2",
            patch.display()
        )
        .into()),
    }
}

fn apply_v1(config: &Path, patch: &Path, patch_text: &str) -> Result<String> {
    let declared: PatchFile = toml::from_str(patch_text)
        .map_err(|error| format!("site patch {} is not valid TOML: {error}", patch.display()))?;
    if declared.schema_version != 1 {
        return Err(format!(
            "site patch {} has schema_version {}, not 1",
            patch.display(),
            declared.schema_version
        )
        .into());
    }
    if declared.patch.is_empty() {
        return Ok(format!(
            "site patch: {} declares no patches",
            patch.display()
        ));
    }

    let config_text = fs::read_to_string(config)
        .map_err(|error| format!("cannot read candidate {}: {error}", config.display()))?;
    let mut document: toml::Value = toml::from_str(&config_text)
        .map_err(|error| format!("candidate {} is not valid TOML: {error}", config.display()))?;

    let mut resolved: Vec<Declared> = Vec::new();
    let mut inserted = 0_usize;
    for entry in declared.patch {
        let PatchEntry {
            model,
            position,
            deployment: declared_deployment,
        } = entry;
        let deployment = declared_deployment.filter(toml::Value::is_table);
        let Some(deployment) = deployment else {
            return Err(format!(
                "site patch entry for model {model} has no [patch.deployment] table"
            )
            .into());
        };
        let id = deployment
            .get("id")
            .and_then(toml::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                format!("site patch entry for model {model} has no nonempty deployment id")
            })?
            .to_owned();
        refuse_secret_fields(&model, &id, &deployment)?;

        let models = document
            .get_mut("models")
            .and_then(toml::Value::as_array_mut)
            .ok_or("candidate configuration has no models array")?;
        let anchor = find_model(&models[..], &model).ok_or_else(|| {
            format!(
                "site patch anchor model {model} is not in the candidate; refusing to attach its deployment {id} anywhere else"
            )
        })?;
        if resolved.iter().any(|other| other.id == id) {
            return Err(format!("site patch declares deployment {id} more than once").into());
        }
        let found = find_all(&models[..], &id);
        if found.is_empty() {
            let anchor_model = models[anchor]
                .as_table_mut()
                .ok_or("site patch anchor is not a table")?;
            if !anchor_model.contains_key("deployments") {
                anchor_model.insert("deployments".to_owned(), toml::Value::Array(Vec::new()));
            }
            let list = anchor_model
                .get_mut("deployments")
                .and_then(toml::Value::as_array_mut)
                .ok_or("site patch anchor deployments is not an array")?;
            let at = match position {
                // Each `first` block goes after the ones declared before it,
                // so the head reads in declaration order on a rerun as well.
                Position::First => resolved
                    .iter()
                    .filter(|other| other.model == model && other.position == Position::First)
                    .count(),
                Position::Last => list.len(),
            };
            list.insert(at, deployment.clone());
            inserted += 1;
        } else if found.len() == 1 && found[0].0 == anchor {
            let existing = deployments(&models[anchor])
                .and_then(|list| list.get(found[0].1))
                .ok_or("site patch found a deployment it cannot read back")?;
            if existing != &deployment {
                return Err(format!(
                    "deployment {id} is already under model {model} with different fields; a patch may not rewrite an existing leg"
                )
                .into());
            }
            // Already applied with the same fields: a rerun changes
            // nothing, so the same input produces the same bytes.
        } else {
            let other = found
                .iter()
                .find(|(model_index, _)| *model_index != anchor)
                .map(|(model_index, _)| *model_index)
                .unwrap_or(anchor);
            return Err(format!(
                "deployment id {id} is already under model {}; a site patch may not move or duplicate a leg",
                models[other]
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("<unnamed>")
            )
            .into());
        }
        resolved.push(Declared {
            model,
            position,
            deployment,
            id,
        });
    }

    let bytes = toml::to_string_pretty(&document)
        .map_err(|error| format!("cannot encode the patched candidate: {error}"))?
        .into_bytes();
    verify(&bytes, &resolved)?;
    if bytes == config_text.as_bytes() {
        return Ok(format!(
            "site patch: {} declared deployment(s) already present unchanged",
            resolved.len()
        ));
    }
    crate::atomic_write(
        config,
        |output| std::io::Write::write_all(output, &bytes),
        0o600,
    )
    .map_err(|error| {
        format!(
            "cannot write patched candidate {}: {error}",
            config.display()
        )
    })?;

    Ok(format!(
        "site patch: inserted {inserted} deployment(s); {} declared deployment(s) sit where their anchors declare",
        resolved.len()
    ))
}

fn verify(bytes: &[u8], declared: &[Declared]) -> Result<()> {
    let text = std::str::from_utf8(bytes).map_err(|_| "patched candidate is not UTF-8")?;
    let document: toml::Value = toml::from_str(text)
        .map_err(|error| format!("patched candidate does not parse: {error}"))?;
    let models = models_of(&document).ok_or("patched candidate has no models array")?;

    for entry in declared {
        let anchor = find_model(models, &entry.model)
            .ok_or_else(|| format!("patched candidate lost anchor model {}", entry.model))?;
        let found = find_all(models, &entry.id);
        if found.is_empty() {
            return Err(format!(
                "patched candidate has no deployment {} under {}",
                entry.id, entry.model
            )
            .into());
        }
        if found.len() != 1 || found[0].0 != anchor {
            return Err(format!(
                "deployment {} appears more than once or outside {}",
                entry.id, entry.model
            )
            .into());
        }
        let list = deployments(&models[anchor])
            .ok_or_else(|| format!("patched candidate lost deployments for {}", entry.model))?;
        let index = found[0].1;
        if list[index] != entry.deployment {
            return Err(format!(
                "deployment {} did not read back with the declared fields",
                entry.id
            )
            .into());
        }
    }

    // Position proof: the declared `first` blocks of one model must be its
    // head in declaration order, and its declared `last` blocks its tail in
    // declaration order. The importer's own legs stay between them.
    for entry in declared {
        let anchor = find_model(models, &entry.model).expect("anchor verified above");
        let name = entry.model.as_str();
        let list = deployments(&models[anchor]).expect("deployments verified above");
        let heads: Vec<&str> = declared
            .iter()
            .filter(|other| other.model == name && other.position == Position::First)
            .map(|other| other.id.as_str())
            .collect();
        let tails: Vec<&str> = declared
            .iter()
            .filter(|other| other.model == name && other.position == Position::Last)
            .map(|other| other.id.as_str())
            .collect();
        let index = list
            .iter()
            .position(|deployment| deployment_id(deployment) == Some(entry.id.as_str()))
            .expect("id verified above");
        let expected = match entry.position {
            Position::First => heads
                .iter()
                .position(|id| *id == entry.id.as_str())
                .expect("declared block is its own head entry"),
            Position::Last => {
                list.len() - tails.len()
                    + tails
                        .iter()
                        .position(|id| *id == entry.id.as_str())
                        .expect("declared block is its own tail entry")
            }
        };
        if index != expected {
            return Err(format!(
                "deployment {} sits at index {index} of {name}, not {expected} where the patch declared it",
                entry.id
            )
            .into());
        }
    }
    Ok(())
}
