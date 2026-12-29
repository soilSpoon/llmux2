//! Tracked regeneration rules (schema_version 2): the rules the box's
//! untracked `site-patch.py` applied to the imported candidate, expressed as
//! data in `deploy/site-patch.toml`.
//!
//! No model, provider, deployment id or URL appears in this file. Every one
//! of them is read from the declaration, so a rename in the site's supply is
//! a data edit. What stays here is the shape of each rule: drop a leg by id,
//! set a field, add an alias, insert a block, stamp an expiry.
//!
//! The rules run in the order the helper applied them:
//!
//! 1. restore approved model shells the importer omitted;
//! 2. per model: drop listed models, keep `factory/*` out of the catch-all,
//!    namespace bare numes upstreams, strip freellmapi claude legs, strip
//!    expired upstreams, strip dead legs, enforce the Claude identity, insert
//!    declared legs, apply field corrections, demote morph legs, collapse
//!    suffixed aliases;
//! 3. whole document: insert declared credential/credit-pool/shared-quota
//!    rows, converge fail-closed allowlists, disable approved credentials,
//!    bind shared-quota families, class and park legs, run the row cleanup;
//! 4. key policy, exact-name deny and catch-all exclusion;
//! 5. lane expiries, then the vibe credential/class restore and second lane;
//! 6. declared alias additions, last, against the spellings every model the
//!    run keeps still answers to, in model-name order.
//!
//! Alias additions run last because the spelling space they join is what
//! survivals leave: a model dropped by the drop-list or expired out of its
//! legs, an alias collapsed by the suffix rule and an alias listed in
//! `remove_aliases` all free their spelling first. A declared alias another
//! surviving model still answers to is not written; the stage warns with the
//! spelling, the target model and the owner, and keeps the model's other
//! aliases. Model-name order, not document order, decides which of two
//! declarations keeps a spelling, so an importer that reorders the candidate
//! produces the same document.
//!
//! A rule input that cannot be read is a failure, never a silent skip: a
//! missing declaration, an unparseable expiry, or a declared block that
//! cannot be inserted stops the run. A rule that names a model the candidate
//! does not carry is reported as a warning and changes nothing, exactly as the
//! helper did: the regenerated supply may have dropped that model, and a
//! deployment id a declared expiry names may be gone for the same reason.
//!
//! Two deliberate differences from the byte-level helper, both documented in
//! the report:
//!
//! - comments do not survive a parse, so the helper's `wo343` marker comment
//!   cannot be read back. The equivalent test is structural: `factory/*` is
//!   added to the catch-all only when the exclusion list already carries an
//!   entry other than the exact ids the deny rule itself adds, which is the
//!   state the marker protects (a list this rule created alone).
//! - the document is re-emitted as TOML, the same contract the
//!   schema_version 1 applier already uses. Semantics are preserved, including
//!   bare `expires_at` datetimes and integer priorities; layout is not.

use crate::Result;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use toml::Value;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Rules {
    schema_version: u64,
    #[serde(default)]
    model_shell: Vec<Shell>,
    #[serde(default)]
    remove_models: Vec<String>,
    #[serde(default)]
    remove_aliases: Vec<String>,
    #[serde(default)]
    expired_upstream_ids: Vec<String>,
    #[serde(default)]
    numes: Option<Numes>,
    #[serde(default)]
    identity: Option<Identity>,
    #[serde(default)]
    remove_deploys: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    freellm: Option<Freellm>,
    #[serde(default)]
    alias_filter: Option<AliasFilter>,
    #[serde(default)]
    alias_any: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    alias_add: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    deployment_add: Vec<DeploymentAdd>,
    #[serde(default)]
    insert_block: Vec<InsertBlock>,
    #[serde(default)]
    allowlist: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    disable_credentials: Vec<String>,
    #[serde(default)]
    bind_shared_quota: Option<BindQuota>,
    #[serde(default)]
    class_leg: Vec<ClassLeg>,
    #[serde(default)]
    park: Vec<Park>,
    #[serde(default)]
    remove_row: Vec<RemoveRow>,
    #[serde(default)]
    move_row: Vec<MoveRow>,
    #[serde(default)]
    deployment_field: Vec<FieldRule>,
    #[serde(default)]
    ensure_field: Vec<EnsureField>,
    #[serde(default)]
    morph_demotion: Option<MorphDemotion>,
    #[serde(default)]
    key_policy: Option<KeyPolicy>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    catch_all_model: Option<String>,
    #[serde(default)]
    catch_all_factory_prefix: Option<String>,
    #[serde(default)]
    catch_all_exclude: Vec<String>,
    #[serde(default)]
    parked_expires_at: Option<String>,
    #[serde(default)]
    expiries: BTreeMap<String, String>,
    #[serde(default)]
    parked: BTreeMap<String, bool>,
    #[serde(default)]
    vibe: Option<Vibe>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shell {
    name: String,
    aliases: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Numes {
    host: String,
    connection_marker: String,
    #[serde(default)]
    fix: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    prefix: String,
    families: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Freellm {
    model_prefix: String,
    credential: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasFilter {
    factory_prefix: String,
    suffixes: Vec<String>,
    #[serde(default)]
    keep_aliases: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentAdd {
    model: String,
    block: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InsertBlock {
    table: String,
    block: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BindQuota {
    id_prefix: String,
    family: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassLeg {
    base_url: String,
    credential: String,
    billing_from: String,
    billing_to: String,
    #[serde(default)]
    priority_ids: Vec<String>,
    #[serde(default)]
    priority_from: Option<String>,
    #[serde(default)]
    priority_to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Park {
    #[serde(default)]
    credentials: Vec<String>,
    #[serde(default)]
    upstream_prefix: Option<String>,
    expires_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveRow {
    model: String,
    id: String,
    upstream: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveRow {
    source_models: Vec<String>,
    ids: Vec<String>,
    upstream: String,
    billing: String,
    active_preference: Vec<String>,
    dest_model: String,
    anchor_id: String,
    priority: String,
    park_expires_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldRule {
    #[serde(default)]
    model: Option<String>,
    id: String,
    field: String,
    value: String,
    #[serde(default)]
    only_from: Option<String>,
    #[serde(default)]
    require_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureField {
    model: String,
    id: String,
    field: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MorphDemotion {
    host_marker: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyPolicy {
    free_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vibe {
    model_prefix: String,
    id_prefix: String,
    site_credential: String,
    imported_credential: String,
    site_ids: Vec<String>,
    billing_from: String,
    billing_to: String,
    #[serde(default)]
    lane2: Option<VibeLane2>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VibeLane2 {
    primary_suffix: String,
    added_suffix: String,
    clone_priority: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Counts {
    models_dropped: usize,
    legs_dropped: usize,
    legs_added: usize,
    shells: usize,
    fields: usize,
    aliases: usize,
    blocks: usize,
    rows: usize,
    expiries: usize,
    vibe: usize,
}

impl Counts {
    fn line(&self) -> String {
        format!(
            "{} model(s) dropped, {} leg(s) dropped, {} leg(s) added, {} shell(s) restored, {} field(s), {} alias edit(s), {} block(s), {} row move(s), {} expiry stamp(s), {} vibe edit(s)",
            self.models_dropped,
            self.legs_dropped,
            self.legs_added,
            self.shells,
            self.fields,
            self.aliases,
            self.blocks,
            self.rows,
            self.expiries,
            self.vibe
        )
    }
}

/// Parse the declaration. This module owns schema_version 2 only.
fn load(patch: &Path) -> Result<Rules> {
    let text = std::fs::read_to_string(patch)
        .map_err(|error| format!("cannot read site patch {}: {error}", patch.display()))?;
    from_text(&text, patch)
}

fn from_text(text: &str, patch: &Path) -> Result<Rules> {
    let rules: Rules = toml::from_str(text)
        .map_err(|error| format!("site patch {} is not valid TOML: {error}", patch.display()))?;
    if rules.schema_version != 2 {
        return Err(format!(
            "regen: site patch {} has schema_version {}, not 2",
            patch.display(),
            rules.schema_version
        )
        .into());
    }
    Ok(rules)
}

/// Apply every rule to the candidate file in place and return a one-line
/// summary. The written bytes carry the same document this function proved.
pub(crate) fn apply(config: &Path, patch: &Path, now: u64) -> Result<String> {
    let rules = load(patch)?;
    let text = std::fs::read_to_string(config)
        .map_err(|error| format!("cannot read candidate {}: {error}", config.display()))?;
    let counts = apply_text(&text, &rules, now, config)?;
    Ok(format!("regen: {}", counts.line()))
}

/// Regenerate `text` and, only after the invariants hold, replace `config`
/// with the regenerated document. Returns what the run changed.
fn apply_text(text: &str, rules: &Rules, now: u64, config: &Path) -> Result<Counts> {
    let (document, counts, warnings) = regenerate(text, rules, now)?;
    let bytes = toml::to_string_pretty(&document)
        .map_err(|error| format!("cannot encode the regenerated candidate: {error}"))?
        .into_bytes();
    crate::atomic_write(
        config,
        |output| std::io::Write::write_all(output, &bytes),
        0o600,
    )
    .map_err(|error| {
        format!(
            "cannot write regenerated candidate {}: {error}",
            config.display()
        )
    })?;
    for warning in warnings {
        eprintln!("{warning}");
    }
    Ok(counts)
}

/// Regenerate a candidate in memory: parse, apply, prove. The returned
/// document is what the caller writes; `warnings` lists declarations the
/// candidate no longer carries and lanes it no longer serves.
fn regenerate(text: &str, rules: &Rules, now: u64) -> Result<(Value, Counts, Vec<String>)> {
    let mut document: Value =
        toml::from_str(text).map_err(|error| format!("candidate is not valid TOML: {error}"))?;
    let mut counts = Counts::default();
    let mut warnings: Vec<String> = Vec::new();
    let missing = run(&mut document, rules, now, &mut counts, &mut warnings)?;
    warnings.extend(missing.into_iter().map(|id| {
        format!(
            "WARN lane-expiries: {id} is declared but not in the candidate (regenerated supply may have dropped it)"
        )
    }));
    // The helper removed whole `[[models.deployments]]` blocks, so a model
    // that lost its last leg ended with no `deployments` key at all. A re-emit
    // would keep an empty array; drop it so the parsed document matches.
    prune_empty_deployment_lists(&mut document);
    warnings.extend(verify(&document, rules)?);
    Ok((document, counts, warnings))
}

fn prune_empty_deployment_lists(document: &mut Value) {
    let Ok(list) = models_mut(document) else {
        return;
    };
    for model in list.iter_mut() {
        let empty = model
            .get("deployments")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if empty {
            if let Some(table) = model.as_table_mut() {
                table.remove("deployments");
            }
        }
    }
}

fn run(
    document: &mut Value,
    rules: &Rules,
    now: u64,
    counts: &mut Counts,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>> {
    // 1. Model shells the importer omitted.
    for shell in &rules.model_shell {
        if models(document)
            .map(|list| list.iter().any(|m| name(m) == Some(shell.name.as_str())))
            .unwrap_or(false)
        {
            continue;
        }
        let mut table = toml::Table::new();
        table.insert("aliases".into(), Value::Array(string_array(&shell.aliases)));
        table.insert("name".into(), Value::String(shell.name.clone()));
        models_mut(document)?.push(Value::Table(table));
        counts.shells += 1;
    }

    let hosts = match &rules.numes {
        Some(numes) => numes_namespaces(document, &numes.connection_marker),
        None => BTreeMap::new(),
    };

    // 2. Per-model edits.
    let mut index = 0;
    while index < models(document).map(Vec::len).unwrap_or(0) {
        let Some(model_name) = models(document)
            .and_then(|list| list.get(index))
            .and_then(name)
            .map(str::to_owned)
        else {
            index += 1;
            continue;
        };
        let mut drop_model = false;
        {
            let model = &mut models_mut(document)?[index];

            if rules.remove_models.iter().any(|drop| drop == &model_name) {
                counts.models_dropped += 1;
                drop_model = true;
            }

            // (k2) factory/* stays out of the catch-all.
            if !drop_model && Some(model_name.as_str()) == rules.catch_all_model.as_deref() {
                keep_factory_out_of_catch_all(model, rules, counts);
            }

            if !drop_model {
                // (c) numes bare upstream_model.
                if let (Some(numes), Some(list)) = (&rules.numes, deployments_mut(model)) {
                    for deployment in list.iter_mut() {
                        fix_numes(deployment, numes, &hosts, counts);
                    }
                }

                // (g) freellmapi legs out of claude-*.
                if let Some(freellm) = &rules.freellm {
                    if model_name.starts_with(&freellm.model_prefix) {
                        if let Some(list) = deployments_mut(model) {
                            retain_legs(list, counts, |leg| {
                                string_field(leg, "credential").as_deref()
                                    == Some(freellm.credential.as_str())
                            });
                        }
                    }
                }

                // (p) expired upstreams; the model goes if nothing is left.
                let mut expired_hit = false;
                if let Some(list) = deployments_mut(model) {
                    list.retain(|leg| {
                        let expired = string_field(leg, "upstream_model")
                            .map(|upstream| {
                                expired_upstream(&upstream, &rules.expired_upstream_ids)
                            })
                            .unwrap_or(false);
                        if expired {
                            expired_hit = true;
                            counts.legs_dropped += 1;
                        }
                        !expired
                    });
                    if expired_hit && list.is_empty() {
                        counts.models_dropped += 1;
                        drop_model = true;
                    }
                }

                // (l) dead legs by id.
                if !drop_model {
                    if let Some(dead) = rules.remove_deploys.get(&model_name) {
                        if let Some(list) = deployments_mut(model) {
                            retain_legs(list, counts, |leg| {
                                string_field(leg, "id")
                                    .map(|id| dead.iter().any(|dead_id| dead_id == &id))
                                    .unwrap_or(false)
                            });
                        }
                    }
                }

                // (v) exact Claude identity.
                if !drop_model {
                    if let Some(identity) = &rules.identity {
                        if let Some(canonical) = claude_identity(&model_name, identity) {
                            if let Some(list) = deployments_mut(model) {
                                retain_legs(list, counts, |leg| {
                                    string_field(leg, "upstream_model")
                                        .and_then(|upstream| claude_identity(&upstream, identity))
                                        .map(|found| found != canonical)
                                        .unwrap_or(false)
                                });
                            }
                        }
                    }
                }

                // (f) declared extra legs, each at the head of the list, so
                // the declaration order ends up reversed as it did before.
                if !drop_model {
                    for add in rules
                        .deployment_add
                        .iter()
                        .filter(|add| add.model == model_name)
                    {
                        add_leg(model, &add.block, counts)?;
                    }
                }

                if !drop_model {
                    // In-place field corrections.
                    for rule in rules.deployment_field.iter() {
                        match &rule.model {
                            Some(model_filter) if model_filter != &model_name => continue,
                            _ => {}
                        }
                        if let Some(require) = &rule.require_id {
                            if !has_leg(model, require) {
                                continue;
                            }
                        }
                        apply_field_rule(model, rule, counts);
                    }
                    for ensure in rules
                        .ensure_field
                        .iter()
                        .filter(|ensure| ensure.model == model_name)
                    {
                        ensure_field(model, ensure, counts);
                    }

                    // WO-265 morph demotion.
                    if let Some(demotion) = &rules.morph_demotion {
                        demote_morph(model, &demotion.host_marker, counts);
                    }

                    // (h)/(h2) alias additions are applied after the whole
                    // run, against the spellings the surviving models keep.

                    // (d) suffixed and factory alias collapse.
                    if let Some(filter) = &rules.alias_filter {
                        collapse_aliases(model, &model_name, filter, &rules.remove_aliases, counts);
                    }
                }
            }
        }
        if drop_model {
            models_mut(document)?.remove(index);
        } else {
            index += 1;
        }
    }

    // 3. Whole-document additions and passes, in the helper's order.
    for block in &rules.insert_block {
        insert_block(document, block, counts)?;
    }
    converge_allowlists(document, &rules.allowlist, counts);
    disable_credentials(document, &rules.disable_credentials, counts);
    if let Some(bind) = &rules.bind_shared_quota {
        bind_shared_quota(document, bind, counts);
    }
    for class in &rules.class_leg {
        class_legs(document, class, counts);
    }
    for park in &rules.park {
        park_legs(document, park, counts)?;
    }
    rows(document, rules, counts)?;

    // 4. Key policy, deny, catch-all exclusion.
    if let Some(policy) = &rules.key_policy {
        key_policy(document, policy, counts);
    }
    add_deny(document, &rules.deny, counts);
    for id in &rules.catch_all_exclude {
        add_catch_all_exclude(document, rules, id, counts);
    }

    // 5. Lane expiries, then the vibe restore and second lane.
    let mut missing = Vec::new();
    if !rules.expiries.is_empty() || !rules.parked.is_empty() {
        let sentinel = rules
            .parked_expires_at
            .as_deref()
            .ok_or("site patch declares lane expiries but no parked_expires_at sentinel")?;
        missing = lane_expiries(document, rules, sentinel, now, counts)?;
    }
    if let Some(vibe) = &rules.vibe {
        vibe_reassign(document, vibe, counts);
        if let Some(lane2) = &vibe.lane2 {
            vibe_lane2(document, vibe, lane2, counts);
        }
    }

    // 6. Declared alias additions, against the spellings that survived 1-5.
    apply_alias_rules(document, rules, counts, warnings)?;
    Ok(missing)
}

// ---------------------------------------------------------------------------
// Model and deployment access

fn models(document: &Value) -> Option<&Vec<Value>> {
    document.get("models").and_then(Value::as_array)
}

fn models_mut(document: &mut Value) -> Result<&mut Vec<Value>> {
    document
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            "candidate configuration has no models array"
                .to_string()
                .into()
        })
}

fn name(model: &Value) -> Option<&str> {
    model.get("name").and_then(Value::as_str)
}

fn deployments(model: &Value) -> Option<&Vec<Value>> {
    model.get("deployments").and_then(Value::as_array)
}

fn deployments_mut(model: &mut Value) -> Option<&mut Vec<Value>> {
    model.get_mut("deployments").and_then(Value::as_array_mut)
}

fn deployments_or_create(model: &mut Value) -> Result<&mut Vec<Value>> {
    let Some(map) = model.as_table_mut() else {
        return Err("candidate model entry is not a table".into());
    };
    if !map.get("deployments").map(Value::is_array).unwrap_or(false) {
        map.insert("deployments".into(), Value::Array(Vec::new()));
    }
    deployments_mut(model).ok_or_else(|| "candidate deployments is not an array".into())
}

fn string_field(leg: &Value, field: &str) -> Option<String> {
    leg.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn has_leg(model: &Value, id: &str) -> bool {
    deployments(model)
        .map(|list| {
            list.iter()
                .any(|leg| string_field(leg, "id").as_deref() == Some(id))
        })
        .unwrap_or(false)
}

fn retain_legs(list: &mut Vec<Value>, counts: &mut Counts, mut drop: impl FnMut(&Value) -> bool) {
    let before = list.len();
    list.retain(|leg| !drop(leg));
    counts.legs_dropped += before - list.len();
}

fn string_array(items: &[String]) -> Vec<Value> {
    items.iter().cloned().map(Value::String).collect()
}

/// A TOML value for a declared string: an integer when the declaration is one
/// (priorities and token caps are numbers), a string otherwise.
fn declared(text: &str) -> Value {
    match text.parse::<i64>() {
        Ok(number) => Value::Integer(number),
        Err(_) => Value::String(text.to_owned()),
    }
}

/// A declared RFC3339 UTC timestamp. The helper accepted exactly
/// `YYYY-MM-DDTHH:MM:SSZ`, so anything else is a failure here too.
fn datetime(text: &str) -> Result<Value> {
    let stamp: toml::value::Datetime = text
        .parse()
        .map_err(|error| format!("expiry {text:?} is not a TOML datetime: {error}"))?;
    Ok(Value::Datetime(stamp))
}

fn epoch(stamp: &toml::value::Datetime) -> Result<u64> {
    let (Some(date), Some(time)) = (stamp.date, stamp.time) else {
        return Err(format!("expiry {stamp} carries no date or no time").into());
    };
    if !matches!(stamp.offset, None | Some(toml::value::Offset::Z)) {
        return Err(format!("expiry {stamp} is not UTC").into());
    }
    if time.nanosecond.is_some_and(|nanoseconds| nanoseconds != 0) {
        return Err(format!("expiry {stamp} carries fractional seconds").into());
    }
    let days = days_from_civil(date.year as i64, date.month as i64, date.day as i64);
    let seconds = days * 86_400
        + time.hour as i64 * 3_600
        + time.minute as i64 * 60
        + time.second.unwrap_or(0) as i64;
    u64::try_from(seconds).map_err(|_| format!("expiry {stamp} is before 1970").into())
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn set_field(table: &mut Value, field: &str, value: Value) {
    if let Some(map) = table.as_table_mut() {
        map.insert(field.to_owned(), value);
    }
}

// ---------------------------------------------------------------------------
// Rule bodies

/// Add the declared factory prefix at the head of the catch-all exclusion
/// list. The helper refused to do this when the list had been created by the
/// deny rule alone (it marked that list with a comment). Comments do not
/// survive a parse, so the structural equivalent is used instead: skip when
/// every entry is one of the exact ids the deny rule adds.
fn keep_factory_out_of_catch_all(model: &mut Value, rules: &Rules, counts: &mut Counts) {
    let Some(prefix) = &rules.catch_all_factory_prefix else {
        return;
    };
    let Some(map) = model.as_table_mut() else {
        return;
    };
    let Some(Value::Array(exclude)) = map.get_mut("exclude") else {
        return;
    };
    if exclude
        .iter()
        .any(|item| item.as_str() == Some(prefix.as_str()))
    {
        return;
    }
    let only_declared = !exclude.is_empty()
        && exclude.iter().all(|item| {
            item.as_str()
                .map(|text| rules.catch_all_exclude.iter().any(|listed| listed == text))
                .unwrap_or(false)
        });
    if only_declared {
        return;
    }
    exclude.insert(0, Value::String(prefix.clone()));
    counts.fields += 1;
}

fn fix_numes(
    leg: &mut Value,
    numes: &Numes,
    hosts: &BTreeMap<String, BTreeMap<String, String>>,
    counts: &mut Counts,
) {
    let Some(map) = leg.as_table() else {
        return;
    };
    if !map.values().any(|value| {
        value
            .as_str()
            .map(|text| text.contains(&numes.host))
            .unwrap_or(false)
    }) {
        return;
    }
    let Some(upstream) = string_field(leg, "upstream_model") else {
        return;
    };
    if upstream.contains('/') {
        return;
    }
    let connection = connection_id(leg, &numes.connection_marker);
    let replacement = numes.fix.get(&upstream).cloned().or_else(|| {
        let connection = connection.as_ref()?;
        hosts.get(connection)?.get(&normalized(&upstream)).cloned()
    });
    if let Some(replacement) = replacement {
        set_field(leg, "upstream_model", Value::String(replacement));
        counts.fields += 1;
    }
}

fn connection_id(leg: &Value, marker: &str) -> Option<String> {
    let map = leg.as_table()?;
    for value in map.values() {
        let Some(text) = value.as_str() else {
            continue;
        };
        let Some(at) = text.find(marker) else {
            continue;
        };
        let mut end = at + marker.len();
        for byte in text[end..].bytes() {
            if byte.is_ascii_hexdigit() || byte == b'-' {
                end += 1;
            } else {
                break;
            }
        }
        return Some(text[at..end].to_owned());
    }
    None
}

fn normalized(value: &str) -> String {
    let leaf = value.rsplit('/').next().unwrap_or(value).to_lowercase();
    leaf.replace('.', "-")
}

/// `conn-uuid -> {normalized leaf -> author/model}`, read from model names.
fn numes_namespaces(document: &Value, marker: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for model in models(document).into_iter().flatten() {
        let Some(name) = name(model) else {
            continue;
        };
        let parts: Vec<&str> = name.split('/').collect();
        if parts.len() == 3 && parts[0].starts_with(marker) {
            out.entry(parts[0].to_owned())
                .or_default()
                .insert(normalized(parts[2]), format!("{}/{}", parts[1], parts[2]));
        }
    }
    out
}

fn expired_upstream(upstream: &str, ids: &[String]) -> bool {
    let mut leaf = upstream.rsplit('/').next().unwrap_or(upstream);
    if let Some(stripped) = leaf.strip_suffix(":free") {
        leaf = stripped;
    }
    ids.iter().any(|id| id == leaf)
}

/// `<prefix><family>-<major>[.<minor>]`, at the start or after a `/`, followed
/// by the end of the string or a `-_.:/` separator.
fn claude_identity(value: &str, identity: &Identity) -> Option<(String, u64, Option<u64>)> {
    let lower = value.to_lowercase();
    let bytes = lower.as_bytes();
    let mut search = 0;
    while let Some(at) = lower[search..].find(&identity.prefix) {
        let start = search + at;
        if start != 0 && bytes[start - 1] != b'/' {
            search = start + 1;
            continue;
        }
        let rest = &lower[start + identity.prefix.len()..];
        let found = identity.families.iter().find(|family| {
            rest.starts_with(family.as_str()) && rest[family.len()..].starts_with('-')
        });
        let Some(family) = found else {
            search = start + 1;
            continue;
        };
        let digits = family.len() + 1;
        let mut cursor = digits;
        while cursor < rest.len() && rest.as_bytes()[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == digits {
            search = start + 1;
            continue;
        }
        let major: u64 = rest[digits..cursor].parse().ok()?;
        let mut minor = None;
        let mut after = cursor;
        if cursor < rest.len() && matches!(rest.as_bytes()[cursor], b'-' | b'.') {
            let mut next = cursor + 1;
            let minor_start = next;
            while next < rest.len() && rest.as_bytes()[next].is_ascii_digit() {
                next += 1;
            }
            if next > minor_start {
                if let Ok(parsed) = rest[minor_start..next].parse::<u64>() {
                    minor = Some(parsed);
                    after = next;
                }
            }
        }
        let separator = |byte: u8| matches!(byte, b'-' | b'_' | b'.' | b':' | b'/');
        if after == rest.len() || separator(rest.as_bytes()[after]) {
            return Some((family.clone(), major, minor));
        }
        if cursor == rest.len() || separator(rest.as_bytes()[cursor]) {
            return Some((family.clone(), major, None));
        }
        search = start + 1;
    }
    None
}

/// Walk a dotted table path. A block parsed from `[[a.b]]` is
/// `{ a = { b = [ ... ] } }`, so intermediate steps are plain tables; a
/// `[[a]]` block is `{ a = [ ... ] }`, so an intermediate step may also be an
/// array whose first element is the table. The last step is the table array
/// itself.
fn navigate<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    let mut parts = path.split('.');
    let last = parts.next_back()?;
    for part in parts {
        let next = current.get(part)?;
        current = match next {
            Value::Array(list) => list.first()?,
            other => other,
        };
    }
    current.get(last)
}

/// Every table a declared `block` carries under its own table name, in the
/// order the block declares them.
fn parse_block(table: &str, block: &str, context: &str) -> Result<Vec<Value>> {
    let text = format!("{}\n", block.trim_matches('\n'));
    let parsed: Value =
        toml::from_str(&text).map_err(|error| format!("{context} is not valid TOML: {error}"))?;
    navigate(&parsed, table)
        .and_then(Value::as_array)
        .cloned()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| format!("{context} has no [[{table}]] entry").into())
}

/// Insert every leg a declared block carries at the head of the model, in
/// block order. A block that names more than one leg keeps that order; the
/// next block lands in front of it, so the helper's final order is the
/// declaration order reversed by block.
fn add_leg(model: &mut Value, block: &str, counts: &mut Counts) -> Result<()> {
    let mut legs = parse_block("models.deployments", block, "site patch deployment block")?;
    for leg in legs.iter() {
        if leg.get("id").and_then(Value::as_str).is_none() {
            return Err("site patch deployment block has a leg without an id".into());
        }
    }
    if let Some(first) = legs.first() {
        if let Some(id) = first.get("id").and_then(Value::as_str) {
            if has_leg(model, id) {
                return Ok(());
            }
        }
    }
    let target = deployments_or_create(model)?;
    for (offset, leg) in legs.drain(..).enumerate() {
        target.insert(offset, leg);
        counts.legs_added += 1;
    }
    Ok(())
}

fn apply_field_rule(model: &mut Value, rule: &FieldRule, counts: &mut Counts) {
    let Some(list) = deployments_mut(model) else {
        return;
    };
    let target = declared(&rule.value);
    for leg in list.iter_mut() {
        if string_field(leg, "id").as_deref() != Some(rule.id.as_str()) {
            continue;
        }
        if let Some(from) = &rule.only_from {
            if leg.get(&rule.field) != Some(&declared(from)) {
                continue;
            }
        }
        if leg.get(&rule.field) == Some(&target) {
            continue;
        }
        set_field(leg, &rule.field, target.clone());
        counts.fields += 1;
    }
}

fn ensure_field(model: &mut Value, rule: &EnsureField, counts: &mut Counts) {
    let Some(list) = deployments_mut(model) else {
        return;
    };
    for leg in list.iter_mut() {
        if string_field(leg, "id").as_deref() != Some(rule.id.as_str()) {
            continue;
        }
        if leg.get(&rule.field).is_some() {
            return;
        }
        set_field(leg, &rule.field, declared(&rule.value));
        counts.fields += 1;
        return;
    }
}

fn demote_morph(model: &mut Value, marker: &str, counts: &mut Counts) {
    let Some(list) = deployments_mut(model) else {
        return;
    };
    if list.len() < 2 {
        return;
    }
    let mut parsed = Vec::with_capacity(list.len());
    for leg in list.iter() {
        let Some(priority) = leg.get("priority").and_then(Value::as_integer) else {
            return;
        };
        let morph = string_field(leg, "base_url")
            .map(|url| url.contains(marker))
            .unwrap_or(false);
        parsed.push((priority, morph));
    }
    if !parsed.iter().any(|(_, morph)| *morph) || !parsed.iter().any(|(_, morph)| !*morph) {
        return;
    }
    let mut order: Vec<(i64, bool, usize)> = parsed
        .iter()
        .enumerate()
        .map(|(index, (priority, morph))| (*priority, *morph, index))
        .collect();
    order.sort_by_key(|(priority, morph, index)| (u8::from(*morph), *priority, *index));
    let mut target = vec![0_i64; parsed.len()];
    let mut current: i64 = -1;
    let mut last: Option<(bool, i64)> = None;
    for (priority, morph, index) in order {
        let key = (morph, priority);
        if last != Some(key) {
            current += 1;
            last = Some(key);
        }
        target[index] = current;
    }
    if parsed
        .iter()
        .enumerate()
        .all(|(index, (priority, _))| target[index] == *priority)
    {
        return;
    }
    for (index, leg) in list.iter_mut().enumerate() {
        set_field(leg, "priority", Value::Integer(target[index]));
    }
    counts.fields += 1;
}

/// Every spelling one model answers to: its name, then its string aliases.
fn spellings(model: &Value) -> Vec<String> {
    std::iter::once(name(model))
        .flatten()
        .map(str::to_owned)
        .chain(
            model
                .get("aliases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|alias| alias.as_str().map(str::to_owned)),
        )
        .collect()
}

/// Apply `[alias_add]` and `[alias_any]` last, against the model spellings the
/// run keeps. Ownership is built in model-name order so a pre-existing
/// duplicate resolves to the same owner on every run, and every target is
/// visited in that order: document order never decides a spelling. The stage
/// re-runs the alias collapse after an addition, so a spelling the filter
/// rejects does not block a later target that legitimately wants it.
fn apply_alias_rules(
    document: &mut Value,
    rules: &Rules,
    counts: &mut Counts,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let mut survivors: Vec<String> = models(document)
        .into_iter()
        .flatten()
        .filter_map(|model| name(model).map(str::to_owned))
        .collect();
    survivors.sort_unstable();
    let mut owned: BTreeMap<String, String> = BTreeMap::new();
    for model_name in &survivors {
        let Some(model) = models(document).and_then(|list| {
            list.iter()
                .find(|model| name(model) == Some(model_name.as_str()))
        }) else {
            continue;
        };
        for spelling in spellings(model) {
            owned.entry(spelling).or_insert_with(|| model_name.clone());
        }
    }

    let targets: BTreeSet<String> = rules
        .alias_add
        .keys()
        .chain(rules.alias_any.keys())
        .cloned()
        .collect();
    for model_name in targets {
        let Some(index) = models(document).and_then(|list| {
            list.iter()
                .position(|model| name(model) == Some(model_name.as_str()))
        }) else {
            // The run dropped the model the rule named.
            continue;
        };
        let mut added: Vec<String> = Vec::new();
        {
            let target = models_mut(document)?;
            let model = &mut target[index];
            if let Some(wanted) = rules.alias_add.get(&model_name) {
                added.extend(add_aliases(
                    model,
                    &model_name,
                    wanted,
                    false,
                    &owned,
                    counts,
                    warnings,
                ));
            }
            if let Some(wanted) = rules.alias_any.get(&model_name) {
                added.extend(add_aliases(
                    model,
                    &model_name,
                    wanted,
                    true,
                    &owned,
                    counts,
                    warnings,
                ));
            }
            if let Some(filter) = &rules.alias_filter {
                collapse_aliases(model, &model_name, filter, &rules.remove_aliases, counts);
            }
            // A spelling the collapse just removed is free for a later target.
            let carried: BTreeSet<String> = spellings(model).into_iter().collect();
            for spelling in added {
                if carried.contains(&spelling) {
                    owned.insert(spelling, model_name.clone());
                }
            }
        }
    }
    Ok(())
}

fn add_aliases(
    model: &mut Value,
    model_name: &str,
    wanted: &[String],
    create: bool,
    owned: &BTreeMap<String, String>,
    counts: &mut Counts,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let Some(map) = model.as_table_mut() else {
        return Vec::new();
    };
    let existing = map.get("aliases").and_then(Value::as_array).cloned();
    if existing.is_none() && !create {
        return Vec::new();
    }
    let mut current: Vec<String> = existing
        .as_ref()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    let mut added: Vec<String> = Vec::new();
    for alias in wanted {
        if current.iter().any(|have| have == alias) {
            continue;
        }
        if let Some(owner) = owned.get(alias.as_str()) {
            warnings.push(format!(
                "WARN site-patch: alias {alias:?} is not added to {model_name}: {owner} already owns that spelling"
            ));
            continue;
        }
        current.push(alias.clone());
        added.push(alias.clone());
    }
    if added.is_empty() {
        return Vec::new();
    }
    map.insert("aliases".into(), Value::Array(string_array(&current)));
    counts.aliases += 1;
    added
}

fn suffixes(value: &str, set: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut leaf = value.rsplit('/').next().unwrap_or(value).to_lowercase();
    loop {
        let mut found = None;
        for suffix in set {
            let tail = format!("-{suffix}");
            if let Some(stem) = leaf.strip_suffix(&tail) {
                if !stem.is_empty() {
                    found = Some((suffix.clone(), stem.to_owned()));
                    break;
                }
            }
        }
        match found {
            Some((suffix, stem)) => {
                out.push(suffix);
                leaf = stem;
            }
            None => return out,
        }
    }
}

fn collapse_aliases(
    model: &mut Value,
    model_name: &str,
    filter: &AliasFilter,
    remove_aliases: &[String],
    counts: &mut Counts,
) {
    let Some(map) = model.as_table_mut() else {
        return;
    };
    let Some(Value::Array(items)) = map.get("aliases") else {
        return;
    };
    let model_suffixes = suffixes(model_name, &filter.suffixes);
    let keep: BTreeSet<&str> = filter.keep_aliases.iter().map(String::as_str).collect();
    let mut kept = Vec::new();
    for item in items {
        let Some(alias) = item.as_str() else {
            kept.push(item.clone());
            continue;
        };
        let item_suffixes = suffixes(alias, &filter.suffixes);
        let drop = if !item_suffixes.is_empty()
            && item_suffixes != model_suffixes
            && !keep.contains(alias)
        {
            true
        } else {
            (alias.contains(&filter.factory_prefix) && !keep.contains(alias))
                || remove_aliases.iter().any(|removed| removed == alias)
        };
        if drop {
            counts.aliases += 1;
        } else {
            kept.push(item.clone());
        }
    }
    if kept.len() != items.len() {
        map.insert("aliases".into(), Value::Array(kept));
    }
}

// ---------------------------------------------------------------------------
// Whole-document additions

fn insert_block(document: &mut Value, block: &InsertBlock, counts: &mut Counts) -> Result<()> {
    let entries = parse_block(&block.table, &block.block, "site patch insert block")?;
    let table = document
        .as_table_mut()
        .ok_or("candidate configuration is not a table")?;
    for entry in entries {
        let key = ["id", "name"]
            .into_iter()
            .find(|key| entry.get(*key).and_then(Value::as_str).is_some())
            .ok_or_else(|| format!("site patch {} block has neither id nor name", block.table))?;
        let value = entry
            .get(key)
            .and_then(Value::as_str)
            .expect("key found above")
            .to_owned();
        let list = table
            .entry(block.table.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let list = list
            .as_array_mut()
            .ok_or_else(|| format!("candidate {} is not an array of tables", block.table))?;
        if list
            .iter()
            .any(|row| row.get(key).and_then(Value::as_str) == Some(value.as_str()))
        {
            continue;
        }
        list.push(entry);
        counts.blocks += 1;
    }
    Ok(())
}

fn converge_allowlists(
    document: &mut Value,
    allowlist: &BTreeMap<String, Vec<String>>,
    counts: &mut Counts,
) {
    if allowlist.is_empty() {
        return;
    }
    let Some(rows) = document
        .get_mut("credentials")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for row in rows.iter_mut() {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let Some(need) = allowlist.get(&id) else {
            continue;
        };
        let existing: Vec<String> = row
            .get("allowed_upstream_models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let missing: Vec<String> = need
            .iter()
            .filter(|item| !existing.iter().any(|have| have == *item))
            .cloned()
            .collect();
        if missing.is_empty() {
            continue;
        }
        let mut merged = existing;
        merged.extend(missing);
        set_field(
            row,
            "allowed_upstream_models",
            Value::Array(string_array(&merged)),
        );
        counts.fields += 1;
    }
}

fn disable_credentials(document: &mut Value, ids: &[String], counts: &mut Counts) {
    if ids.is_empty() {
        return;
    }
    let Some(rows) = document
        .get_mut("credentials")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for row in rows.iter_mut() {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !ids.iter().any(|listed| listed == id) {
            continue;
        }
        if row.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        set_field(row, "disabled", Value::Boolean(true));
        counts.fields += 1;
    }
}

fn bind_shared_quota(document: &mut Value, bind: &BindQuota, counts: &mut Counts) {
    each_leg(document, counts, |leg, counts| {
        let Some(id) = leg.get("id").and_then(Value::as_str) else {
            return;
        };
        if !id.starts_with(&bind.id_prefix) || leg.get("shared_quota").is_some() {
            return;
        }
        set_field(leg, "shared_quota", Value::String(bind.family.clone()));
        counts.fields += 1;
    });
}

/// Visit every deployment of every model, wherever it sits, with the run's
/// counters.
fn each_leg(document: &mut Value, counts: &mut Counts, mut f: impl FnMut(&mut Value, &mut Counts)) {
    let Some(list) = models_mut(document).ok() else {
        return;
    };
    for model in list.iter_mut() {
        if let Some(legs) = deployments_mut(model) {
            for leg in legs.iter_mut() {
                f(leg, counts);
            }
        }
    }
}

fn class_legs(document: &mut Value, class: &ClassLeg, counts: &mut Counts) {
    each_leg(document, counts, |leg, counts| {
        if string_field(leg, "base_url").as_deref() != Some(class.base_url.as_str())
            || string_field(leg, "credential").as_deref() != Some(class.credential.as_str())
        {
            return;
        }
        if string_field(leg, "billing").as_deref() == Some(class.billing_from.as_str()) {
            set_field(leg, "billing", Value::String(class.billing_to.clone()));
            counts.fields += 1;
        }
        let target = string_field(leg, "id")
            .map(|id| class.priority_ids.iter().any(|listed| listed == &id))
            .unwrap_or(false);
        if let (true, Some(from), Some(to)) = (target, &class.priority_from, &class.priority_to) {
            if leg.get("priority") == Some(&declared(from)) {
                set_field(leg, "priority", declared(to));
                counts.fields += 1;
            }
        }
    });
}

fn park_legs(document: &mut Value, park: &Park, counts: &mut Counts) -> Result<()> {
    let stamp = datetime(&park.expires_at)?;
    each_leg(document, counts, |leg, counts| {
        let direct = string_field(leg, "credential")
            .map(|cred| park.credentials.iter().any(|listed| listed == &cred))
            .unwrap_or(false);
        let omniroute = match (&park.upstream_prefix, string_field(leg, "upstream_model")) {
            (Some(prefix), Some(upstream)) => {
                upstream.to_lowercase().starts_with(&prefix.to_lowercase())
            }
            _ => false,
        };
        if !direct && !omniroute {
            return;
        }
        if leg.get("expires_at") == Some(&stamp) {
            return;
        }
        set_field(leg, "expires_at", stamp.clone());
        counts.expiries += 1;
    });
    Ok(())
}

fn rows(document: &mut Value, rules: &Rules, counts: &mut Counts) -> Result<()> {
    let remove: BTreeSet<(String, String, String)> = rules
        .remove_row
        .iter()
        .map(|row| (row.model.clone(), row.id.clone(), row.upstream.clone()))
        .collect();
    let mut extracted: BTreeMap<String, Value> = BTreeMap::new();
    if let Ok(list) = models_mut(document) {
        for model in list.iter_mut() {
            let model_name = name(model).unwrap_or("").to_owned();
            let Some(legs) = deployments_mut(model) else {
                continue;
            };
            let mut kept = Vec::with_capacity(legs.len());
            for leg in legs.drain(..) {
                let id = string_field(&leg, "id").unwrap_or_default();
                let upstream = string_field(&leg, "upstream_model").unwrap_or_default();
                if remove.contains(&(model_name.clone(), id.clone(), upstream.clone())) {
                    counts.legs_dropped += 1;
                    counts.rows += 1;
                    continue;
                }
                let movable = rules.move_row.iter().any(|row| {
                    row.source_models.iter().any(|listed| listed == &model_name)
                        && row.ids.iter().any(|listed| listed == &id)
                        && upstream == row.upstream
                        && string_field(&leg, "billing").as_deref() == Some(row.billing.as_str())
                });
                if movable {
                    extracted.insert(id.clone(), leg);
                    counts.legs_dropped += 1;
                    counts.rows += 1;
                    continue;
                }
                kept.push(leg);
            }
            *legs = kept;
        }
    }

    for row in &rules.move_row {
        let active = row
            .active_preference
            .iter()
            .find(|id| extracted.contains_key(*id))
            .cloned();
        let Some(active) = active else {
            continue;
        };
        let mut to_insert = Vec::new();
        let mut active_leg = extracted[&active].clone();
        retarget(&mut active_leg, row, false);
        to_insert.push(active_leg);
        if let Some(park) = row
            .active_preference
            .iter()
            .find(|id| **id != active && extracted.contains_key(*id))
        {
            let mut parked = extracted[park].clone();
            retarget(&mut parked, row, true);
            to_insert.push(parked);
        }
        let Some(list) = models_mut(document).ok() else {
            continue;
        };
        let Some(dest) = list
            .iter_mut()
            .find(|model| name(model) == Some(row.dest_model.as_str()))
        else {
            continue;
        };
        for leg in to_insert {
            let id = string_field(&leg, "id").unwrap_or_default();
            if has_leg(dest, &id) {
                continue;
            }
            let at = deployments(dest)
                .and_then(|legs| {
                    legs.iter().position(|leg| {
                        string_field(leg, "id").as_deref() == Some(row.anchor_id.as_str())
                    })
                })
                .unwrap_or_else(|| deployments(dest).map(Vec::len).unwrap_or(0));
            deployments_or_create(dest)?.insert(at, leg);
            counts.legs_added += 1;
        }
    }
    Ok(())
}

fn retarget(leg: &mut Value, row: &MoveRow, park: bool) {
    if leg.get("priority") == Some(&Value::Integer(0)) {
        set_field(leg, "priority", declared(&row.priority));
    }
    if park && leg.get("expires_at").is_none() {
        if let Ok(stamp) = datetime(&row.park_expires_at) {
            set_field(leg, "expires_at", stamp);
        }
    }
}

fn key_policy(document: &mut Value, policy: &KeyPolicy, counts: &mut Counts) {
    let Some(server) = document.get_mut("server").and_then(Value::as_table_mut) else {
        return;
    };
    let Some(policies) = server.get_mut("key_policies").and_then(Value::as_array_mut) else {
        return;
    };
    for entry in policies.iter_mut() {
        let Some(table) = entry.as_table_mut() else {
            continue;
        };
        if table.remove("models").is_some() {
            counts.fields += 1;
        }
        if !table.contains_key("free_only") {
            table.insert("free_only".into(), Value::Boolean(policy.free_only));
            counts.fields += 1;
        }
    }
}

fn add_deny(document: &mut Value, ids: &[String], counts: &mut Counts) {
    if ids.is_empty() {
        return;
    }
    let Some(server) = document.get_mut("server").and_then(Value::as_table_mut) else {
        return;
    };
    let existing = server.get("deny").and_then(Value::as_array).cloned();
    match existing {
        Some(items) => {
            let have: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect();
            let missing: Vec<String> = ids
                .iter()
                .filter(|id| !have.iter().any(|listed| listed == *id))
                .cloned()
                .collect();
            if missing.is_empty() {
                return;
            }
            let mut merged = have;
            merged.extend(missing);
            server.insert("deny".into(), Value::Array(string_array(&merged)));
            counts.fields += 1;
        }
        None => {
            server.insert("deny".into(), Value::Array(string_array(ids)));
            counts.fields += 1;
        }
    }
}

fn add_catch_all_exclude(document: &mut Value, rules: &Rules, id: &str, counts: &mut Counts) {
    let Some(name) = &rules.catch_all_model else {
        return;
    };
    let Some(list) = models_mut(document).ok() else {
        return;
    };
    let Some(model) = list
        .iter_mut()
        .find(|model| self::name(model) == Some(name.as_str()))
    else {
        return;
    };
    let Some(table) = model.as_table_mut() else {
        return;
    };
    let existing = table.get("exclude").and_then(Value::as_array).cloned();
    match existing {
        Some(items) => {
            if items.iter().any(|item| item.as_str() == Some(id)) {
                return;
            }
            let mut merged = items;
            merged.push(Value::String(id.to_owned()));
            table.insert("exclude".into(), Value::Array(merged));
            counts.fields += 1;
        }
        None => {
            table.insert(
                "exclude".into(),
                Value::Array(string_array(&[id.to_owned()])),
            );
            counts.fields += 1;
        }
    }
}

fn lane_expiries(
    document: &mut Value,
    rules: &Rules,
    sentinel: &str,
    now: u64,
    counts: &mut Counts,
) -> Result<Vec<String>> {
    let sentinel = datetime(sentinel)?;
    let sentinel_epoch = epoch(
        sentinel
            .as_datetime()
            .expect("datetime() returns a datetime"),
    )?;
    let mut present = BTreeSet::new();
    if let Ok(list) = models_mut(document) {
        for model in list.iter_mut() {
            let Some(legs) = deployments_mut(model) else {
                continue;
            };
            for leg in legs.iter_mut() {
                let Some(id) = string_field(leg, "id") else {
                    continue;
                };
                let declared_expiry = rules.expiries.get(&id);
                let is_parked = rules.parked.get(&id).copied();
                if declared_expiry.is_none() && is_parked.is_none() {
                    continue;
                }
                present.insert(id.clone());
                let effective = if is_parked == Some(true) {
                    sentinel.clone()
                } else {
                    let stamp = match declared_expiry {
                        Some(text) => datetime(text)?,
                        None => sentinel.clone(),
                    };
                    let at = epoch(stamp.as_datetime().expect("datetime() returns a datetime"))
                        .map_err(|error| format!("lane expiry for {id}: {error}"))?;
                    if at <= now {
                        sentinel.clone()
                    } else {
                        stamp
                    }
                };
                if leg.get("expires_at") == Some(&effective) {
                    continue;
                }
                set_field(leg, "expires_at", effective);
                counts.expiries += 1;
            }
        }
    }
    let mut missing: Vec<String> = rules
        .expiries
        .keys()
        .chain(rules.parked.keys())
        .filter(|id| !present.contains(*id))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    // Baseline sanity: the sentinel must be a parked state, not a live one.
    if sentinel_epoch > now {
        return Err(format!(
            "parked_expires_at {sentinel} is in the future of now {now}; a parked leg must never become eligible"
        )
        .into());
    }
    Ok(missing)
}

fn vibe_reassign(document: &mut Value, vibe: &Vibe, counts: &mut Counts) {
    let Some(list) = models_mut(document).ok() else {
        return;
    };
    let mut edited = 0;
    for model in list.iter_mut() {
        if !self::name(model)
            .map(|name| name.starts_with(&vibe.model_prefix))
            .unwrap_or(false)
        {
            continue;
        }
        let Some(legs) = deployments_mut(model) else {
            continue;
        };
        for leg in legs.iter_mut() {
            let Some(id) = string_field(leg, "id") else {
                continue;
            };
            if !id.starts_with(&vibe.id_prefix)
                || string_field(leg, "credential").as_deref()
                    != Some(vibe.imported_credential.as_str())
            {
                continue;
            }
            if vibe.site_ids.iter().any(|listed| listed == &id) {
                set_field(
                    leg,
                    "credential",
                    Value::String(vibe.site_credential.clone()),
                );
                edited += 1;
            }
            if string_field(leg, "billing").as_deref() == Some(vibe.billing_from.as_str()) {
                set_field(leg, "billing", Value::String(vibe.billing_to.clone()));
                edited += 1;
            }
        }
    }
    counts.vibe += edited;
}

fn vibe_lane2(document: &mut Value, vibe: &Vibe, lane2: &VibeLane2, counts: &mut Counts) {
    let Some(list) = models_mut(document).ok() else {
        return;
    };
    let mut added = 0;
    for model in list.iter_mut() {
        if !self::name(model)
            .map(|name| name.starts_with(&vibe.model_prefix))
            .unwrap_or(false)
        {
            continue;
        }
        let Some(legs) = deployments(model) else {
            continue;
        };
        let primary = legs.iter().position(|leg| {
            string_field(leg, "id")
                .map(|id| {
                    id.ends_with(&lane2.primary_suffix)
                        && string_field(leg, "credential")
                            .map(|cred| {
                                cred == vibe.site_credential || cred == vibe.imported_credential
                            })
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        });
        let Some(primary) = primary else {
            continue;
        };
        let block = legs[primary].clone();
        let id = string_field(&block, "id").expect("primary id checked");
        // Strip the primary suffix exactly once: the helper does
        // `pid[:-2] + '-1'`, and `trim_end_matches` would also eat a second
        // `-0` that is part of the model's own lane numbering.
        let base = id.strip_suffix(&lane2.primary_suffix).unwrap_or(&id);
        let new_id = format!("{base}{}", lane2.added_suffix);
        if has_leg(model, &new_id) {
            continue;
        }
        let credential = string_field(&block, "credential").expect("primary credential checked");
        let other = if credential == vibe.site_credential {
            vibe.imported_credential.clone()
        } else {
            vibe.site_credential.clone()
        };
        let mut clone = block.clone();
        set_field(&mut clone, "id", Value::String(new_id));
        set_field(&mut clone, "credential", Value::String(other));
        // The helper pinned the clone's first priority line to 1. The value is
        // declared in the data so a lane-priority change is a data edit.
        if let Some(priority) = lane2.clone_priority {
            set_field(&mut clone, "priority", Value::Integer(priority));
        }
        let Ok(legs) = deployments_or_create(model) else {
            continue;
        };
        legs.insert(primary + 1, clone);
        added += 1;
    }
    counts.vibe += added;
}

// ---------------------------------------------------------------------------
// Proof

/// Check the invariants the brief names on the document that is about to
/// replace the candidate. A failure stops the run before the write; an absent
/// anchor is a warning, not a failure, because the helper skipped it.
fn verify(document: &Value, rules: &Rules) -> Result<Vec<String>> {
    let list = models(document).ok_or("regenerated candidate has no models array")?;
    let mut warnings = Vec::new();

    for model in list {
        let model_name = name(model).unwrap_or_default();
        if rules
            .remove_models
            .iter()
            .any(|dropped| dropped == model_name)
        {
            return Err(format!(
                "regenerated candidate still carries the dropped model {model_name}"
            )
            .into());
        }
        for leg in deployments(model).into_iter().flatten() {
            if let Some(upstream) = string_field(leg, "upstream_model") {
                if expired_upstream(&upstream, &rules.expired_upstream_ids) {
                    return Err(format!(
                        "regenerated candidate still carries the expired upstream {upstream} on {model_name}"
                    )
                    .into());
                }
            }
        }
        if let Some(dead) = rules.remove_deploys.get(model_name) {
            for id in dead {
                if has_leg(model, id) {
                    return Err(format!(
                        "regenerated candidate still carries the dropped leg {id} on {model_name}"
                    )
                    .into());
                }
            }
        }
        for row in &rules.remove_row {
            if row.model == model_name
                && string_field_any(model, &row.id).as_deref() == Some(row.upstream.as_str())
            {
                return Err(format!(
                    "regenerated candidate still carries the removed row {}/{}",
                    row.model, row.id
                )
                .into());
            }
        }
    }

    // A rule that names a model the candidate does not carry changes
    // nothing. The untracked helper skipped that anchor silently; this stage
    // reports it so a stale declaration is visible without failing a run
    // whose regenerated supply legitimately dropped the model.
    let present: BTreeSet<&str> = list.iter().filter_map(name).collect();
    let mut declared: Vec<&str> = Vec::new();
    declared.extend(rules.deployment_add.iter().map(|add| add.model.as_str()));
    declared.extend(
        rules
            .ensure_field
            .iter()
            .map(|ensure| ensure.model.as_str()),
    );
    declared.extend(
        rules
            .deployment_field
            .iter()
            .filter_map(|rule| rule.model.as_deref()),
    );
    declared.sort_unstable();
    declared.dedup();
    for model in declared {
        if !present.contains(model) {
            warnings.push(format!(
                "WARN site-patch: {model} is declared but not in the candidate (regenerated supply may have dropped it)"
            ));
        }
    }

    // A declared leg on a present anchor must survive the whole run. It may
    // legitimately leave the model it was declared on: the WO-312 row move
    // relocates a free Alibaba row into the exact canonical after the add, so
    // the model ends empty while the leg is served elsewhere. Losing it
    // altogether is the failure.
    for add in &rules.deployment_add {
        if !present.contains(add.model.as_str()) {
            continue;
        }
        let block = parse_block(
            "models.deployments",
            &add.block,
            "site patch deployment block",
        )?;
        let id = block
            .first()
            .and_then(|leg| leg.get("id"))
            .and_then(Value::as_str)
            .ok_or("site patch deployment block has no id")?;
        if !list.iter().any(|model| has_leg(model, id)) {
            return Err(format!(
                "regenerated candidate lost the declared leg {id} (declared on {})",
                add.model
            )
            .into());
        }
    }

    for row in &rules.move_row {
        let left_behind = models(document).into_iter().flatten().any(|model| {
            name(model)
                .map(|name| row.source_models.iter().any(|source| source == name))
                .unwrap_or(false)
                && row
                    .active_preference
                    .iter()
                    .any(|id| string_field_any(model, id).as_deref() == Some(row.upstream.as_str()))
        });
        if left_behind {
            return Err(format!(
                "regenerated candidate left a moved row on its source model for {}",
                row.dest_model
            )
            .into());
        }
        let dest = models(document)
            .into_iter()
            .flatten()
            .find(|model| name(model) == Some(row.dest_model.as_str()));
        let carried = dest.map(|dest| row.active_preference.iter().any(|id| has_leg(dest, id)));
        if carried == Some(false) {
            return Err(format!(
                "regenerated candidate did not receive a moved row on {}",
                row.dest_model
            )
            .into());
        }
    }

    if let Some(vibe) = &rules.vibe {
        for model in list.iter().filter(|model| {
            name(model)
                .map(|name| name.starts_with(&vibe.model_prefix))
                .unwrap_or(false)
        }) {
            for leg in deployments(model).into_iter().flatten() {
                let Some(id) = string_field(leg, "id") else {
                    continue;
                };
                // Only the declared site ids are the rule. Their clones are a
                // second lane the helper reconciles on the next pass: the first
                // pass leaves the clone billed, the rerun flips it, and the
                // rerun fixture proves that. Demanding it here would fail the
                // helper's own first-pass output.
                if !vibe.site_ids.iter().any(|site| site == &id) {
                    continue;
                }
                if string_field(leg, "credential").as_deref()
                    == Some(vibe.imported_credential.as_str())
                {
                    return Err(format!(
                        "regenerated candidate still holds the imported credential on site id {id}"
                    )
                    .into());
                }
                if string_field(leg, "billing").as_deref() == Some(vibe.billing_from.as_str()) {
                    return Err(format!("regenerated candidate still bills site id {id}").into());
                }
            }
        }
    }

    if let (Some(name), Some(prefix)) = (&rules.catch_all_model, &rules.catch_all_factory_prefix) {
        if let Some(model) = list
            .iter()
            .find(|model| self::name(model) == Some(name.as_str()))
        {
            let excludes: Vec<String> = model
                .get("exclude")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if excludes
                .iter()
                .any(|item| rules.catch_all_exclude.iter().any(|listed| listed == item))
                && !excludes.iter().any(|item| item == prefix)
            {
                return Err(format!(
                    "regenerated catch-all {name} hides {} but not the declared factory prefix {prefix}",
                    rules.catch_all_exclude.join(", ")
                )
                .into());
            }
        }
    }

    if !rules.deny.is_empty() {
        let denied = document
            .get("server")
            .and_then(|server| server.get("deny"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for id in &rules.deny {
            if !denied.iter().any(|listed| listed == id) {
                return Err(format!("regenerated candidate does not deny {id}").into());
            }
        }
    }

    if !rules.allowlist.is_empty() {
        let rows = document
            .get("credentials")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for row in rows {
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(need) = rules.allowlist.get(id) else {
                continue;
            };
            let allowed: Vec<String> = row
                .get("allowed_upstream_models")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for required in need {
                if !allowed.iter().any(|have| have == required) {
                    return Err(
                        format!("regenerated allowlist for {id} is missing {required}").into(),
                    );
                }
            }
        }
    }

    if rules.parked_expires_at.is_some() {
        for model in list {
            for leg in deployments(model).into_iter().flatten() {
                let Some(id) = string_field(leg, "id") else {
                    continue;
                };
                if !rules.expiries.contains_key(&id) && !rules.parked.contains_key(&id) {
                    continue;
                }
                if leg.get("expires_at").is_none() {
                    return Err(format!(
                        "regenerated candidate has no expires_at on the declared lane {id}"
                    )
                    .into());
                }
            }
        }
    }
    Ok(warnings)
}

fn string_field_any(model: &Value, id: &str) -> Option<String> {
    deployments(model)
        .into_iter()
        .flatten()
        .find(|leg| string_field(leg, "id").as_deref() == Some(id))
        .and_then(|leg| string_field(leg, "upstream_model"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{drop_credential, real_serving_slot};

    /// The credential the deploy guard accepts as retired in the same release.
    const RETIRED: &str = "omniroute-fallback";

    fn parse(text: &str) -> Value {
        toml::from_str(text).expect("a configuration document parses")
    }

    fn released_rules() -> Rules {
        from_text(
            include_str!("../site-patch.toml"),
            Path::new("deploy/site-patch.toml"),
        )
        .expect("the released site patch parses")
    }

    fn names(document: &Value) -> BTreeSet<String> {
        models(document)
            .map(|list| {
                list.iter()
                    .filter_map(|model| name(model))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn leg_ids(document: &Value) -> BTreeSet<String> {
        models(document)
            .map(|list| {
                list.iter()
                    .filter_map(deployments)
                    .flatten()
                    .filter_map(|leg| string_field(leg, "id"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn model_mut<'a>(document: &'a mut Value, wanted: &str) -> Option<&'a mut Value> {
        models_mut(document)
            .ok()?
            .iter_mut()
            .find(|model| name(model) == Some(wanted))
    }

    /// Apply one in-place rule the way `run` gates it: a rule with
    /// `require_id` runs only when the model still carries that id.
    fn apply_field_rule_at(rule: &FieldRule, document: &mut Value, counts: &mut Counts) {
        match &rule.model {
            Some(model_name) => {
                let Some(model) = model_mut(document, model_name) else {
                    return;
                };
                if rule
                    .require_id
                    .as_ref()
                    .is_some_and(|require| !has_leg(model, require))
                {
                    return;
                }
                apply_field_rule(model, rule, counts);
            }
            None => {
                let Ok(list) = models_mut(document) else {
                    return;
                };
                for model in list.iter_mut() {
                    if rule
                        .require_id
                        .as_ref()
                        .is_some_and(|require| !has_leg(model, require))
                    {
                        continue;
                    }
                    apply_field_rule(model, rule, counts);
                }
            }
        }
    }

    /// T6: the rules that correct the retired credential's legs, and the
    /// catch-all rules that name them, are no-ops once the whole supply left.
    /// The same rules do change a field on the served slot, so the test says
    /// something: a rule whose leg the retire declaration removed edits
    /// nothing, prints nothing and fails nothing.
    #[test]
    fn the_retired_supply_leaves_the_catch_all_rules_with_nothing_to_change() {
        let rules = released_rules();
        let targets: Vec<&FieldRule> = rules
            .deployment_field
            .iter()
            .filter(|rule| rule.id.starts_with("omniroute-fallback-"))
            .collect();
        assert_eq!(
            targets.len(),
            4,
            "the released patch carries four in-place rules on the retired credential"
        );

        let served_text = real_serving_slot();
        let served = parse(&served_text);
        let mut document = parse(&drop_credential(&served_text, RETIRED));

        // Before: every rule had a target, and the retired leg served the
        // catch-all model. After: the credential axis took both away.
        let served_ids = leg_ids(&served);
        for rule in &targets {
            assert!(
                served_ids.contains(&rule.id),
                "{} is not a leg the serving slot carries",
                rule.id
            );
        }
        assert!(
            names(&served).contains("*"),
            "the served slot owns a catch-all"
        );
        assert!(
            names(&document).iter().all(|name| name != "*"),
            "the catch-all left with its last leg"
        );
        let carried = leg_ids(&document);
        for rule in &targets {
            assert!(!carried.contains(&rule.id), "{} is still carried", rule.id);
        }

        // The contrast: the same rules edit a field while their legs are
        // served. One of the four is active on the fixture, the other three
        // already hold their declared value there.
        let mut counts = Counts::default();
        for rule in &targets {
            let mut served_copy = served.clone();
            apply_field_rule_at(rule, &mut served_copy, &mut counts);
        }
        assert_eq!(
            counts.fields, 1,
            "one in-place rule changes a field while its leg is served"
        );

        // The retired candidate: no rule finds an id to edit, and the
        // catch-all exclusion list has no catch-all to add an entry to.
        let mut counts = Counts::default();
        let before = toml::to_string_pretty(&document).unwrap();
        for rule in &targets {
            apply_field_rule_at(rule, &mut document, &mut counts);
        }
        for id in &rules.catch_all_exclude {
            add_catch_all_exclude(&mut document, &rules, id, &mut counts);
        }
        let after = toml::to_string_pretty(&document).unwrap();
        assert_eq!(
            counts.fields, 0,
            "no rule changed a field the retired candidate no longer carries"
        );
        assert_eq!(after, before, "the retired candidate is unchanged");
        println!(
            "T6: {} in-place rules and {} catch-all entries applied to the retired candidate: 0 fields, 0 warnings",
            targets.len(),
            rules.catch_all_exclude.len()
        );
    }
}
