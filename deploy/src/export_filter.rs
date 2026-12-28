//! `llmux2-deploy export-filter`: the repo-owned replacement for the box's
//! untracked `filter-export.py`.
//!
//! The box ran that helper on the OmniRoute dump before `llmux-import` read it:
//! it dropped the self-bridge node and connection, copied the approved Dahl
//! key from the site's secret file over the key the dump still carried, and
//! dropped one combo plus its prefix mappings. The rules were Python constants
//! with no file of their own, so a rename or a new id needed a code edit on the
//! box. Here the same rules are declared data (`deploy/export-filter.toml`),
//! and this module only knows the shape of the operations: which table, which
//! column, which values, which secret path.
//!
//! The stage fails loudly where the helper failed quietly or not at all:
//! a missing or empty secret file for a connection the rule matches is an
//! error (the helper exited, but this stage names the path), a table that is
//! not an array of objects is an error, and the output is written `0600`
//! because it holds the decrypted provider keys the snapshot contract treats
//! as a secret. The file it writes is the input `snapshot-record` will
//! describe.

use crate::{atomic_write, Result};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) const RULES_SCHEMA_VERSION: u64 = 1;

#[derive(Deserialize, Debug)]
pub(crate) struct Rules {
    schema_version: u64,
    #[serde(default)]
    drop: Vec<DropRule>,
    #[serde(default)]
    secret_override: Vec<SecretOverride>,
}

#[derive(Deserialize, Debug)]
struct DropRule {
    table: String,
    key: String,
    ids: Vec<String>,
}

#[derive(Deserialize, Debug)]
struct SecretOverride {
    table: String,
    key: String,
    id: String,
    secret_file: PathBuf,
    fields: Vec<String>,
}

pub(crate) fn load(patch: &Path) -> Result<Rules> {
    let text = fs::read_to_string(patch)
        .map_err(|error| format!("cannot read filter rules {}: {error}", patch.display()))?;
    let rules: Rules = toml::from_str(&text).map_err(|error| {
        format!(
            "filter rules {} are not valid TOML: {error}",
            patch.display()
        )
    })?;
    if rules.schema_version != RULES_SCHEMA_VERSION {
        return Err(format!(
            "filter rules {} have schema_version {}, not {RULES_SCHEMA_VERSION}",
            patch.display(),
            rules.schema_version
        )
        .into());
    }
    if rules.drop.is_empty() && rules.secret_override.is_empty() {
        return Err(format!(
            "filter rules {} declare no rows to drop and no secret to copy; an empty filter is a no-op, not a snapshot producer",
            patch.display()
        )
        .into());
    }
    for rule in &rules.drop {
        if rule.ids.is_empty() {
            return Err(format!(
                "filter rule for table {} declares no ids; a rule that matches nothing cannot be relied on",
                rule.table
            )
            .into());
        }
    }
    for rule in &rules.secret_override {
        if rule.fields.is_empty() {
            return Err(format!(
                "secret override for connection {} declares no fields to replace",
                rule.id
            )
            .into());
        }
    }
    Ok(rules)
}

/// Apply every declared rule to `input`, write the filtered document to
/// `output` as `0600`, and return a one-line summary. The summary names
/// tables and counts only; it never prints a key.
pub(crate) fn apply(input: &Path, output: &Path, rules_path: &Path) -> Result<String> {
    let rules = load(rules_path)?;
    let text = fs::read_to_string(input)
        .map_err(|error| format!("cannot read export {}: {error}", input.display()))?;
    let mut document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("export {} is not valid JSON: {error}", input.display()))?;
    let root = match &mut document {
        Value::Object(map) => map,
        Value::Array(_) | Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {
            return Err(format!(
                "export {} is not a JSON object; the importer input is a table of provider nodes, connections, combos and mappings",
                input.display()
            )
            .into())
        }
    };

    let mut summary = Vec::new();
    for rule in &rules.drop {
        let (before, after) = drop_rows(root, rule)?;
        summary.push(format!("{} {before}->{after}", rule.table));
    }

    let mut overrides = 0usize;
    for rule in &rules.secret_override {
        overrides += replace_secret(root, rule)?;
    }
    if !rules.secret_override.is_empty() {
        summary.push(format!("secret_override_rows={overrides}"));
    }

    let mut bytes = serde_json::to_vec(&document)
        .map_err(|error| format!("cannot encode the filtered export: {error}"))?;
    bytes.push(b'\n');
    atomic_write(
        output,
        |file| std::io::Write::write_all(file, &bytes),
        0o600,
    )
    .map_err(|error| format!("cannot write filtered export {}: {error}", output.display()))?;
    Ok(format!("export-filter: {}", summary.join(", ")))
}

fn rows<'a>(root: &'a mut Map<String, Value>, table: &str) -> Result<&'a mut Vec<Value>> {
    // A table the dump never wrote is an empty list of rows: the filter keeps
    // its count at zero instead of failing on an absence it did not cause.
    if !root.contains_key(table) {
        root.insert(table.to_owned(), Value::Array(Vec::new()));
    }
    match root.get_mut(table) {
        Some(Value::Array(list)) => Ok(list),
        Some(_) => Err(format!("export field {table} is not an array").into()),
        None => unreachable!("just ensured the table exists"),
    }
}

/// Keep every row whose key column does not name one of the declared ids,
/// and return the row count before and after.
fn drop_rows(root: &mut Map<String, Value>, rule: &DropRule) -> Result<(usize, usize)> {
    let list = rows(root, &rule.table)?;
    let before = list.len();
    let mut kept = Vec::with_capacity(before);
    let mut seen_nonobject = false;
    for row in list.drain(..) {
        let Value::Object(ref table) = row else {
            seen_nonobject = true;
            kept.push(row);
            continue;
        };
        let matched = table
            .get(&rule.key)
            .and_then(Value::as_str)
            .is_some_and(|value| rule.ids.iter().any(|id| id == value));
        if !matched {
            kept.push(row);
        }
    }
    *list = kept;
    if seen_nonobject {
        return Err(format!(
            "export field {} carries a row that is not an object; the filter cannot prove which column is {}",
            rule.table, rule.key
        )
        .into());
    }
    Ok((before, list.len()))
}

/// Copy the secret file over the declared fields of every row the rule
/// matches. A matching row without any of the fields is a failure: the rule
/// exists to replace a key, and a renamed key column must be a code-free data
/// edit, not a silent skip.
fn replace_secret(root: &mut Map<String, Value>, rule: &SecretOverride) -> Result<usize> {
    let list = rows(root, &rule.table)?;
    let mut matching = 0usize;
    let mut secret: Option<String> = None;
    for row in list.iter_mut() {
        let Value::Object(table) = row else {
            return Err(format!(
                "export field {} carries a row that is not an object; the secret override cannot name column {}",
                rule.table, rule.key
            )
            .into());
        };
        if table.get(&rule.key).and_then(Value::as_str) != Some(rule.id.as_str()) {
            continue;
        }
        matching += 1;
        let text = match &secret {
            Some(text) => text.clone(),
            None => {
                let read = fs::read_to_string(&rule.secret_file).map_err(|error| {
                    format!(
                        "cannot read the secret file {} for connection {}: {error}",
                        rule.secret_file.display(),
                        rule.id
                    )
                })?;
                if read.is_empty() {
                    return Err(format!(
                        "secret file {} for connection {} is empty; refusing to write an export without its key",
                        rule.secret_file.display(),
                        rule.id
                    )
                    .into());
                }
                secret = Some(read.clone());
                read
            }
        };
        let mut replaced = 0usize;
        for field in &rule.fields {
            if let Some(slot) = table.get_mut(field) {
                *slot = Value::String(text.clone());
                replaced += 1;
            }
        }
        if replaced == 0 {
            return Err(format!(
                "connection {} carries none of the declared key fields ({}); the dump's key column moved, so declare the new field in the filter rules",
                rule.id,
                rule.fields.join(", ")
            )
            .into());
        }
    }
    Ok(matching)
}
