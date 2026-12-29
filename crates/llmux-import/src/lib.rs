//! Import OmniRoute JSON exports and SQLite table dumps into a static llmux configuration.

mod aliases;
mod approved_drops;
mod bridge;
mod connection;
mod context;
mod db_dump;
mod deepai_code;
mod devin;
mod direct;
pub mod discovery;
mod fallback;
pub mod fallback_policy;
mod free_conditions;
pub mod google_tier;
mod morph;
mod nous;
mod policy;
mod regen_guard;
mod replacements;
mod secondary;
mod upstream;
mod validation;
pub mod verify_free;
mod xplabs;

/// Upstream ids in the reviewed XPLabs free map — the "already listed"
/// baseline for free-model discovery scans.
pub fn xplabs_free_ids() -> impl Iterator<Item = &'static str> {
    xplabs::FREE.iter().map(|(_, id)| *id)
}

/// Records the zero-cost evidence a `--scan-free experlabs` probe produced:
/// one sidecar entry per `:free` variant this run measured at
/// `usage.cost == 0`, so a newly published free model needs no hand-written
/// file and no Rust edit. The file is rebuilt from this run, and anything
/// the probe did not prove free contributes nothing.
pub fn write_xplabs_free_variant_evidence(
    path: &std::path::Path,
    rows: &[discovery::ScanRow],
    measured_at: std::time::SystemTime,
) -> Result<usize, String> {
    xplabs::write_free_variant_evidence(path, rows, measured_at)
}

use llmux_config::{
    model_identity_conflict, parked_legs::ParkedLegs, retire_credentials::RetireCredentials,
    snapshot_retarget, ConfigInventory,
};

/// Removes every leg whose upstream is not the model it is filed under and
/// prunes the budget guards that named them. Configuration validation rejects
/// those legs; dropping them here lets the rest of the import through and tells
/// the site which routes it lost.
///
/// The `[[model_upgrades]]` pairs are not judged by their request row here: a
/// pair whose request name the export never carried is the name's only
/// statement, so [`materialize_pair_opened_shells`] adds the row it needs, and
/// the request-row pruning runs at the end, after the settle, against the rows
/// the result really keeps. A pair whose supply left is pruned now, because no
/// row can make it open a name.
///
/// Returns the models left without a leg. Which of those stay as the legless
/// shell a pair allows beside it is not decided here and not decided twice: the
/// caller settles that once, after this pass, because the identity cleanup can
/// still take the supply leg a pair named and leave the row an orphan.
fn drop_unserving_parts(config: &mut Value, warnings: &mut Vec<String>) -> Vec<String> {
    let (dropped_ids, emptied) = drop_unserving_legs(config, warnings);
    drop_unserving_supplies(config, warnings);
    prune_dropped_leg_references(config, &dropped_ids, warnings);
    if !emptied.is_empty() {
        warnings.push(format!(
            "models left without a leg, not advertised: {}",
            emptied.join(", ")
        ));
    }
    emptied
}

/// Removes every leg the parked list names and reports the models the removal
/// left without a leg, so the caller drops them everywhere.
///
/// The match is the supply, not the deployment id: the ids this import writes
/// are per-run positions, so an id that named one leg can name another after a
/// supply leaves the export. A supply the list names two ways stops the import
/// instead of dropping either leg, and so does a model that would be dropped
/// twice under one name.
fn drop_parked_legs(
    config: &mut Value,
    parked: &ParkedLegs,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    if parked.is_empty() {
        return Ok(Vec::new());
    }
    let mut emptied = Vec::new();
    let mut dropped = Vec::new();
    let mut matched: BTreeSet<String> = BTreeSet::new();
    if let Some(models) = config["models"].as_array_mut() {
        for model in models.iter_mut() {
            let model_name = string(model, "name").to_owned();
            let Some(deployments) = model.get_mut("deployments").and_then(Value::as_array_mut)
            else {
                continue;
            };
            let length = deployments.len();
            // How many legs each credential serves under this model: a parked
            // entry without `upstream_model` is refused when that is more than
            // the one leg it would otherwise take with it.
            let mut served: BTreeMap<String, usize> = BTreeMap::new();
            for deployment in deployments.iter() {
                *served
                    .entry(string(deployment, "credential").to_owned())
                    .or_default() += 1;
            }
            let mut kept = Vec::with_capacity(length);
            for deployment in deployments.drain(..) {
                let credential = deployment["credential"].as_str();
                let upstream = string(&deployment, "upstream_model").to_owned();
                let siblings = credential
                    .and_then(|credential| served.get(credential).copied())
                    .unwrap_or(1);
                let Some(entry) = parked.resolve(&model_name, credential, &upstream, siblings)?
                else {
                    kept.push(deployment);
                    continue;
                };
                matched.insert(entry.deployment.clone());
                dropped.push(format!(
                    "{} ({})",
                    string(&deployment, "id"),
                    entry.deployment
                ));
            }
            let left = kept.len();
            *deployments = kept;
            if left == 0 && length > 0 {
                emptied.push(model_name);
            }
        }
    }
    if !dropped.is_empty() {
        let sample: Vec<&str> = dropped.iter().take(3).map(String::as_str).collect();
        let tail = if dropped.len() > sample.len() {
            format!(" and {} more", dropped.len() - sample.len())
        } else {
            String::new()
        };
        warnings.push(format!(
            "parked legs: dropped {} deployment(s) from the candidate ({}{})",
            dropped.len(),
            sample.join(", "),
            tail
        ));
    }
    let missing: Vec<&str> = parked
        .entries()
        .filter(|(label, _)| !matched.contains(*label))
        .map(|(label, _)| label)
        .collect();
    if !missing.is_empty() {
        let sample: Vec<&str> = missing.iter().take(3).copied().collect();
        let tail = if missing.len() > sample.len() {
            format!(" and {} more", missing.len() - sample.len())
        } else {
            String::new()
        };
        warnings.push(format!(
            "parked legs: {} listed leg(s) are not served under that model and credential in this export ({}{}); they stay parked",
            missing.len(),
            sample.join(", "),
            tail
        ));
    }
    Ok(emptied)
}

/// Removes identity-conflicting legs. Returns their ids and the models that
/// had a leg before and none after.
fn drop_unserving_legs(
    config: &mut Value,
    warnings: &mut Vec<String>,
) -> (Vec<String>, Vec<String>) {
    let Some(models) = config["models"].as_array_mut() else {
        return (Vec::new(), Vec::new());
    };
    let mut dropped = Vec::new();
    let mut dropped_ids = Vec::new();
    let mut emptied = Vec::new();
    for model in models.iter_mut() {
        let name = string(model, "name").to_owned();
        let Some(deployments) = model.get_mut("deployments").and_then(Value::as_array_mut) else {
            continue;
        };
        let had_legs = !deployments.is_empty();
        deployments.retain(|deployment| {
            let upstream = string(deployment, "upstream_model");
            let Some(conflict) = model_identity_conflict(&name, upstream) else {
                return true;
            };
            dropped_ids.push(string(deployment, "id").to_owned());
            dropped.push(format!(
                "model {name}: dropped leg {} (upstream {}, {})",
                string(deployment, "id"),
                upstream,
                conflict.reason()
            ));
            false
        });
        if had_legs && deployments.is_empty() {
            emptied.push(name);
        }
    }
    warnings.extend(dropped);
    (dropped_ids, emptied)
}

/// A budget guard that parked a dropped leg keeps its other entries and is
/// told about the removed reference.
fn prune_dropped_leg_references(
    config: &mut Value,
    dropped_ids: &[String],
    warnings: &mut Vec<String>,
) {
    let Some(guards) = config
        .get_mut("budget_guards")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for guard in guards.iter_mut() {
        let id = string(guard, "id").to_owned();
        let Some(deployments) = guard.get_mut("deployments").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut removed = Vec::new();
        deployments.retain(|deployment| {
            let id = deployment.as_str().unwrap_or("");
            if dropped_ids.iter().any(|dropped| dropped == id) {
                removed.push(id.to_owned());
                false
            } else {
                true
            }
        });
        if !removed.is_empty() {
            warnings.push(format!(
                "budget guard {id}: dropped removed deployment reference(s) {}",
                removed.join(", ")
            ));
        }
    }
}

/// A `[[model_upgrades]]` pair the result can still serve, and the legs it
/// opens there. While this holds, the pair's request name is a route the
/// active slot answers, even when the export carries no row for it.
struct PairOpening {
    request: String,
    supply: String,
    legs: Vec<String>,
}

/// The pairs in `config` whose supply the result still carries: the supply
/// model is present and either every leg the pair names is present, or,
/// when it names none, the supply model still has a leg. Expiry and a disabled
/// credential are not judged here: the deploy's inventory guard owns whether
/// the supply can serve. Only the pair's own name reachability is this
/// module's business, because dropping the pair drops the name.
fn pair_openings(config: &Value) -> Vec<PairOpening> {
    let models = array(config, "models");
    let names: HashSet<String> = models
        .iter()
        .map(|model| string(model, "name").to_owned())
        .collect();
    let leg_ids: HashSet<String> = models
        .iter()
        .flat_map(|model| array(model, "deployments").iter())
        .map(|deployment| string(deployment, "id").to_owned())
        .collect();
    let mut openings = Vec::new();
    for pair in array(config, "model_upgrades") {
        let request = string(pair, "request").to_owned();
        let supply = string(pair, "supply").to_owned();
        if request.is_empty() || !names.contains(&supply) {
            continue;
        }
        let named: Vec<String> = array(pair, "supply_deployments")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let legs: Vec<String> = if named.is_empty() {
            models
                .iter()
                .filter(|model| string(model, "name") == supply.as_str())
                .flat_map(|model| array(model, "deployments").iter())
                .map(|deployment| string(deployment, "id").to_owned())
                .collect()
        } else if named.iter().any(|id| !leg_ids.contains(id)) {
            continue;
        } else {
            named
        };
        if legs.is_empty() {
            continue;
        }
        openings.push(PairOpening {
            request,
            supply,
            legs,
        });
    }
    openings
}

/// Names what the import kept and why: the pair an operator declared is now
/// the only thing that answers this request name.
fn announce_shell(opening: &PairOpening, warnings: &mut Vec<String>) {
    warnings.push(format!(
        "model {}: kept as a pair-opened shell; model upgrade {} -> {} opens {}",
        opening.request,
        opening.request,
        opening.supply,
        opening.legs.join(", ")
    ));
}

/// Adds the legless request row for a pair the export and the site overlay
/// both leave out, and returns the names it added through `added`. The pair is
/// the only statement of that name: while its supply model and the legs it
/// names are carried, the name is inventory, so the row joins the result as the
/// zero-leg shell the loader allows beside the pair. A name a declaration
/// removed is never added, and a request spelling another model already answers
/// as an alias adds no row: the alias would then be a duplicate spelling.
///
/// The row is not `{"name": ...}` alone. The loader's defaults are not the
/// served copy's settings: a synthesized row would start supporting streaming,
/// and the pair validation would then refuse a supply that never supported it
/// even though the slot served that pair. So the row is the served copy's row
/// when the trusted configuration states one, its legs aside, and otherwise the
/// supply models' settings the pair validation reads.
fn materialize_pair_opened_shells(
    config: &mut Value,
    trusted: Option<&regen_guard::TrustedConfig>,
    declared: &HashSet<String>,
    dead: &mut HashSet<String>,
    added: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let openings = pair_openings(config);
    for opening in &openings {
        if declared.contains(&opening.request) {
            continue;
        }
        let present = array(config, "models")
            .iter()
            .any(|model| string(model, "name") == opening.request);
        if present {
            continue;
        }
        // The loader refuses a pair whose request is an alias ("must name
        // existing canonical models, not aliases"), and the site's declared pair
        // is this name's only statement. So the pair's canonical spelling wins
        // and the alias the restore brought back yields: the served owner keeps
        // its row and its route, but not the spelling the pair declares. The
        // owner's key restriction travels with the spelling instead of being
        // left behind: a spelling a key was denied must not come back wider on
        // a row synthesized for a pair.
        let mut yielded: Vec<String> = Vec::new();
        let mut owner_keys: Vec<Vec<String>> = Vec::new();
        if let Some(models) = config["models"].as_array_mut() {
            for model in models.iter_mut() {
                let name = string(model, "name").to_owned();
                let restricted: Option<Vec<String>> = model
                    .get("allowed_keys")
                    .and_then(Value::as_array)
                    .map(|keys| {
                        keys.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .filter(|keys| !keys.is_empty());
                let mut emptied = false;
                if let Some(aliases) = model.get_mut("aliases").and_then(Value::as_array_mut) {
                    let before = aliases.len();
                    aliases.retain(|alias| alias.as_str() != Some(opening.request.as_str()));
                    emptied = aliases.is_empty();
                    if aliases.len() != before && !yielded.contains(&name) {
                        yielded.push(name);
                        if let Some(keys) = restricted {
                            owner_keys.push(keys);
                        }
                    }
                }
                if emptied {
                    if let Some(object) = model.as_object_mut() {
                        object.remove("aliases");
                    }
                }
            }
        }
        if !yielded.is_empty() {
            warnings.push(format!(
                "model {}: the spelling a declared upgrade pair opens as its request; \
                 dropped from {} where the restore had stated it as an alias, \
                 carrying that row's key restriction onto the added row",
                opening.request,
                yielded.join(", ")
            ));
        }
        let mut row = match trusted
            .and_then(|trusted| regen_guard::model_row(trusted, opening.request.as_str()))
        {
            Some(served) => served.clone(),
            None => derived_shell_row(config, &opening.request, &openings)?,
        };
        if let Some(object) = row.as_object_mut() {
            // The shell states no leg: the pair's supply legs are the routes.
            object.remove("deployments");
        }
        row["name"] = json!(opening.request);
        state_shell_settings(&mut row, &opening.request, config, dead, &owner_keys)?;
        if let Some(models) = config["models"].as_array_mut() {
            models.push(row);
        }
        dead.remove(&opening.request);
        if !added.contains(&opening.request) {
            added.push(opening.request.clone());
        }
        warnings.push(format!(
            "model {}: no row in the export or the site overlay; added as the legless shell; \
             model upgrade {} -> {} opens {}",
            opening.request,
            opening.request,
            opening.supply,
            opening.legs.join(", ")
        ));
    }
    Ok(())
}

/// A stated `allowed_keys` entry and, when this host can read it, the gateway
/// key it names.
///
/// The configuration loader compares resolved values, not reference strings: a
/// key stated as `env:NAME` in one row and as `file:PATH` in another is one key
/// when their values match. A reference this host cannot read cannot be
/// compared by value, and the name is then all there is to go on.
#[derive(Clone)]
struct StatedKey {
    reference: String,
    value: Option<String>,
}

/// What two stated keys say about each other.
enum Agreement {
    /// They name the same gateway key.
    Same,
    /// They name different gateway keys.
    Different,
    /// One cannot be read here and they are stated differently, so nothing
    /// proves they name the same gateway key.
    Unproven,
}

/// The gateway key a `allowed_keys` reference resolves to, or `None` when it
/// names an `env:`/`file:` reference this host cannot read. A reference with
/// neither prefix is the key itself.
fn resolved_key(reference: &str) -> Option<String> {
    if let Some(name) = reference
        .strip_prefix("env:")
        .filter(|name| !name.is_empty())
    {
        return std::env::var(name)
            .ok()
            .map(|value| value.trim_end_matches(['\r', '\n']).to_owned());
    }
    if let Some(path) = reference
        .strip_prefix("file:")
        .filter(|path| !path.is_empty())
    {
        return std::fs::read_to_string(path)
            .ok()
            .map(|value| value.trim_end_matches(['\r', '\n']).to_owned());
    }
    Some(reference.to_owned())
}

fn stated_key(reference: &str) -> StatedKey {
    StatedKey {
        reference: reference.to_owned(),
        value: resolved_key(reference),
    }
}

fn agreement(left: &StatedKey, right: &StatedKey) -> Agreement {
    match (&left.value, &right.value) {
        (Some(left), Some(right)) if left == right => Agreement::Same,
        (Some(_), Some(_)) => Agreement::Different,
        _ if left.reference == right.reference => Agreement::Same,
        _ => Agreement::Unproven,
    }
}

/// One row's stated `allowed_keys`, each reference beside the key it names when
/// this host can read it.
fn stated_keys(row: &Value) -> Option<Vec<StatedKey>> {
    row.get("allowed_keys")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(stated_key)
                .collect()
        })
}

/// The entries of `left` whose key `right` also allows, keeping `left`'s
/// references, and whether a comparison could not be decided on this host.
fn keys_both_allow(left: &[StatedKey], right: &[StatedKey]) -> (Vec<StatedKey>, bool) {
    let mut kept = Vec::new();
    let mut unproven = false;
    for stated in left {
        let mut shared = false;
        for other in right {
            match agreement(stated, other) {
                Agreement::Same => {
                    shared = true;
                    break;
                }
                Agreement::Different => {}
                Agreement::Unproven => unproven = true,
            }
        }
        if shared {
            kept.push(stated.clone());
        }
    }
    (kept, unproven)
}

/// The settings of an added shell that the result decides, not the source row:
/// its aliases and its key restriction.
///
/// Aliases: a spelling the operator excluded (`dead`, which carries
/// `--exclude-models` and the approved drops) never returns on a synthesized
/// row, the row's own name is not restated as an alias, and a spelling another
/// row already answers to is not added twice, so the shell cannot reintroduce a
/// collision the loader would refuse.
///
/// Keys: the shell states the restriction both the row it copies and the rows
/// that yielded the spelling allow, compared by the gateway key each reference
/// resolves to rather than by the reference string, because the loader compares
/// resolved values. Reassigning a spelling to a pair must neither widen who may
/// call it nor deny a key the row that held it allowed. When the two sides allow
/// no key in common the import stops: stating either set would widen one way and
/// deny the other, and the pair cannot be served honestly.
/// When this host cannot read an `env:`/`file:` reference either side states,
/// the comparison cannot decide a shared key, and the stop says so: it reports
/// that no shared key could be proven here rather than a confirmed disjoint set.
/// No reference and no key is printed, because a reference may be the key itself
/// and the message reaches the importer's log.
fn state_shell_settings(
    row: &mut Value,
    request: &str,
    config: &Value,
    dead: &HashSet<String>,
    owner_keys: &[Vec<String>],
) -> Result<(), String> {
    let occupied: HashSet<String> = array(config, "models")
        .iter()
        .flat_map(|model| {
            std::iter::once(string(model, "name").to_owned()).chain(
                array(model, "aliases")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            )
        })
        .collect();
    if let Some(aliases) = row.get_mut("aliases").and_then(Value::as_array_mut) {
        aliases.retain(|alias| {
            alias.as_str().is_some_and(|alias| {
                alias != request && !dead.contains(alias) && !occupied.contains(alias)
            })
        });
        if aliases.is_empty() {
            if let Some(object) = row.as_object_mut() {
                object.remove("aliases");
            }
        }
    }
    let mut owners: Option<Vec<StatedKey>> = None;
    let mut unproven = false;
    for keys in owner_keys {
        let yielding: Vec<StatedKey> = keys.iter().map(|reference| stated_key(reference)).collect();
        owners = Some(match owners {
            None => yielding,
            Some(previous) => {
                let (kept, undecided) = keys_both_allow(&previous, &yielding);
                unproven |= undecided;
                kept
            }
        });
    }
    let Some(owners) = owners else {
        return Ok(());
    };
    let own = stated_keys(row);
    let stated = match &own {
        Some(own) => {
            let (kept, undecided) = keys_both_allow(own, &owners);
            unproven |= undecided;
            kept
        }
        None => owners.clone(),
    };
    if stated.is_empty() {
        if unproven {
            return Err(format!(
                "model {request}: the spelling a declared upgrade pair opens is restricted by the \
                 row the shell copies and by the row that held it as an alias, and this host \
                 cannot read every `env:`/`file:` key reference they state, so it cannot prove a \
                 key the two allow; the import stops rather than widen who may call the spelling \
                 (no reference is printed: a reference may be the key)"
            ));
        }
        return Err(format!(
            "model {request}: the spelling a declared upgrade pair opens is restricted by the row \
             the shell copies and by the row that held it as an alias, and the two allow no key in \
             common; stating either set would grant a key the other denied or deny a key the other \
             allowed, so the import stops (no reference is printed: a reference may be the key)"
        ));
    }
    let references: Vec<String> = stated.into_iter().map(|stated| stated.reference).collect();
    row["allowed_keys"] = json!(references);
    Ok(())
}

/// The settings a pair's validation reads, taken from the supply models that
/// open `request`: a nonstreaming supply forces a nonstreaming request, and
/// a restricted supply forces a request restricted to the keys all its pairs
/// allow. Everything else stays at the loader's defaults, which the shell states
/// by leaving the key out.
fn derived_shell_row(
    config: &Value,
    request: &str,
    openings: &[PairOpening],
) -> Result<Value, String> {
    let supplies: Vec<&Value> = openings
        .iter()
        .filter(|opening| opening.request == request)
        .filter_map(|opening| {
            array(config, "models")
                .iter()
                .find(|model| string(model, "name") == opening.supply)
        })
        .collect();
    let mut row = json!({"name": request});
    let streams = supplies
        .iter()
        .all(|supply| supply["capabilities"]["stream"].as_bool().unwrap_or(true));
    if !streams {
        row["capabilities"] = json!({"stream": false});
    }
    let mut allowed: Option<Vec<StatedKey>> = None;
    let mut unproven = false;
    let mut every_states = !supplies.is_empty();
    for supply in &supplies {
        let Some(keys) = stated_keys(supply) else {
            every_states = false;
            continue;
        };
        allowed = Some(match allowed {
            None => keys,
            Some(previous) => {
                let (kept, undecided) = keys_both_allow(&previous, &keys);
                unproven |= undecided;
                kept
            }
        });
    }
    if every_states {
        if let Some(allowed) = allowed {
            if allowed.is_empty() {
                if unproven {
                    return Err(format!(
                        "model {request}: the supply models that open it restrict it to key sets \
                         this host cannot compare, because it cannot read every \
                         `env:`/`file:` key reference they state, so the request row cannot \
                         prove a shared key; the import stops rather than widen access (no \
                         reference is printed: a reference may be the key)"
                    ));
                }
                return Err(format!(
                    "model {request}: the supply models that open it restrict it to key sets \
                     they do not share; the request row cannot honour both, so the import stops \
                     (no reference is printed: a reference may be the key)"
                ));
            }
            let references: Vec<String> =
                allowed.into_iter().map(|stated| stated.reference).collect();
            row["allowed_keys"] = json!(references);
        }
    }
    Ok(row)
}

/// Decides every legless row once, after every stage that can take a leg: a row
/// whose pair still opens its request name stays as the shell the loader allows
/// beside an explicit pair, and every other row joins `removed` for the
/// ordinary removal path. A pair judged before the identity cleanup can lose the
/// supply leg it named right after, so keeping the shell at that moment leaves a
/// row with no leg and no pair, which the loader refuses. A name an operator's
/// drop list or the sweep named is never kept: a declared removal stands, and
/// its pair leaves with it in `drop_unserving_upgrades`.
fn settle_pair_opened_shells(
    config: &mut Value,
    removed: &mut Vec<String>,
    dead: &mut HashSet<String>,
    declared: &HashSet<String>,
    added: &[String],
    warnings: &mut Vec<String>,
) {
    let openings = pair_openings(config);
    let Some(models) = config["models"].as_array_mut() else {
        return;
    };
    for model in models.iter_mut() {
        let name = string(model, "name").to_owned();
        let opening = openings
            .iter()
            .find(|opening| opening.request == name && !declared.contains(&name));
        if !emptied_by_legs(model) {
            if added.contains(&name) && opening.is_none() {
                // A row this import added for a pair the later stages left
                // unserving is an orphan: it leaves like an emptied row.
                if !removed.contains(&name) {
                    removed.push(name);
                }
                continue;
            }
            // A row the trusted-config restore refilled after parking emptied
            // it is not a removal: this stage is the one place that decides,
            // so it takes the name back out of every list an earlier stage put
            // it on. A surviving row was never declared dead, or the earlier
            // filter would have dropped it.
            dead.remove(&name);
            removed.retain(|kept| *kept != name);
            continue;
        }
        match opening {
            Some(opening) => {
                // The loader reads `deployments` omitted, not empty, for a
                // model a pair opens.
                if let Some(table) = model.as_object_mut() {
                    table.remove("deployments");
                }
                dead.remove(&name);
                removed.retain(|kept| *kept != name);
                announce_shell(opening, warnings);
            }
            None => {
                if !removed.contains(&name) {
                    removed.push(name);
                }
            }
        }
    }
}

/// Whether every leg of this row left: an empty `deployments` list is what the
/// drops write, and a row that never stated the key is the catch-all, which is
/// not a model a pair opens.
fn emptied_by_legs(model: &Value) -> bool {
    model
        .get("deployments")
        .is_some_and(|deployments| deployments.as_array().is_some_and(Vec::is_empty))
}

/// Leaves out an overlay `[[model_upgrades]]` pair whose request or supply
/// model, or whose named supply leg, is not in the result, and says so. A
/// pair whose models both exist stays, so configuration validation keeps
/// rejecting a reverse or cross-family substitution. Whether the pair still
/// opens its request name is not this pass's business: the row it needs is kept
/// or removed by `settle_pair_opened_shells`, and a pair left without that row
/// leaves here.
fn drop_unserving_upgrades(config: &mut Value, warnings: &mut Vec<String>) {
    drop_upgrades(config, warnings, true);
}

/// Leaves out the pairs whose supply left -- the supply model, or a leg the
/// pair names, is not in the result. The request row is not judged here: a
/// pair the export never carried a request row for may still get one
/// (`materialize_pair_opened_shells`), and the settle decides whether it stays,
/// so the final [`drop_unserving_upgrades`] owns that judgment.
fn drop_unserving_supplies(config: &mut Value, warnings: &mut Vec<String>) {
    drop_upgrades(config, warnings, false);
}

/// The one pair pruning the two stages above call: `judge_request` decides
/// whether a missing request row drops the pair now or waits for the settle.
fn drop_upgrades(config: &mut Value, warnings: &mut Vec<String>, judge_request: bool) {
    let names: HashSet<String> = array(config, "models")
        .iter()
        .map(|model| string(model, "name").to_owned())
        .collect();
    let leg_ids: HashSet<String> = array(config, "models")
        .iter()
        .flat_map(|model| array(model, "deployments").iter())
        .map(|deployment| string(deployment, "id").to_owned())
        .collect();
    let Some(upgrades) = config
        .get_mut("model_upgrades")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let mut dropped = Vec::new();
    upgrades.retain(|pair| {
        let request = string(pair, "request");
        let supply = string(pair, "supply");
        let mut missing: Vec<String> = Vec::new();
        if judge_request && !names.contains(request) {
            missing.push(format!("model {request}"));
        }
        if !names.contains(supply) {
            missing.push(format!("model {supply}"));
        }
        let missing_legs: Vec<String> = array(pair, "supply_deployments")
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| !leg_ids.contains(*id))
            .map(|id| format!("leg {id}"))
            .collect();
        if !missing.is_empty() || !missing_legs.is_empty() {
            dropped.push(format!(
                "model upgrade {request} -> {supply}: skipped, the result has no {}",
                missing
                    .into_iter()
                    .chain(missing_legs)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            false
        } else {
            true
        }
    });
    if !dropped.is_empty() {
        warnings.extend(dropped);
    }
}
use llmux_types::provider::{
    ANTHROPIC as KIND_ANTHROPIC, DEEPAI as KIND_DEEPAI, DEVIN_ACP as KIND_DEVIN_ACP,
    OPENAI as KIND_OPENAI, OPENAI_COMPAT as KIND_OPENAI_COMPAT,
    OPENAI_RESPONSES as KIND_OPENAI_RESPONSES,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

pub struct ImportReport {
    pub warnings: Vec<String>,
    pub models: usize,
    pub deployments: usize,
    pub credentials: usize,
    pub client_keys: usize,
}

#[derive(Default)]
pub struct ImportOptions<'a> {
    pub cloudflare_account_id_file: Option<&'a Path>,
    pub cloudflare_token_file: Option<&'a Path>,
    pub workers_ai_models: Option<&'a Path>,
    /// Optional per-minute request cap for imported Workers AI deployments;
    /// defaults to `policy::WORKERS_DEFAULT_RPM` and requires the Cloudflare
    /// opt-in. The hard daily token cap `policy::WORKERS_TPD` always applies.
    pub workers_ai_rpm: Option<u32>,
    pub kilo_free_models: Option<&'a Path>,
    pub kilo_key_file: Option<&'a Path>,
    pub openrouter_replacements: bool,
    /// Treat keyed official Morph connections as Ultra-plan credentials: emit
    /// only plan-covered upstream models and record that exact allowlist in
    /// the credential so hand-added out-of-plan legs fail config validation.
    pub morph_ultra: bool,
    /// Saved `devin models` output; its `Free` rows rank ahead of Devin-plan models.
    pub devin_models: Option<&'a Path>,
    /// Nous Portal login state (`llmux-login nous`) and a saved `GET /v1/models`
    /// listing; together they add `nous/<id>` models, free ones first.
    pub nous_state: Option<&'a Path>,
    pub nous_models: Option<&'a Path>,
    pub omniroute_fallback: Option<OmniRouteFallback<'a>>,
    /// Emitted `[server].listen` address; defaults to `127.0.0.1:8080`.
    /// Scheduled re-imports must pass the deployed address — deploy rejects a
    /// regenerated config whose listen differs from the installed one.
    pub listen: Option<&'a str>,
    /// Site overlay TOML merged into the emitted config before validation:
    /// `[server]`/`[routing]` keys and extra `[[credentials]]`/`[[models]]`
    /// the export does not carry. Scheduled re-imports must pass the site's
    /// overlay or the regenerated config drops its local settings.
    pub overlay: Option<&'a Path>,
    /// JSON list of dead route names (e.g. `llmux2-probe --dead-file` output).
    /// Listed models are dropped from the import instead of being advertised,
    /// their aliases are pruned, and with `--omniroute-fallback` they land in
    /// the catch-all's `exclude` so the wildcard never serves them again.
    pub exclude_models: Option<&'a Path>,
    /// TOML list of parked legs (see `llmux_config::parked_legs`): reviewed
    /// entries naming the supply as model plus credential (optionally narrowed
    /// by upstream model), a reason and an evidence date. Each listed supply
    /// is dropped from the regenerated catalog, and a trusted free route for
    /// it is not restored, so the candidate never carries a class the billing
    /// gate would have to compare. An entry that cannot name one supply stops
    /// the import instead of dropping supply the list did not review.
    pub parked_legs: Option<&'a Path>,
    /// TOML list of retired credentials (see `llmux_config::retire_credentials`):
    /// reviewed entries naming the credential whose whole supply the site is
    /// retiring, a reason and an evidence date. The trusted-config guard does
    /// not restore a free route or credential row the input no longer carries
    /// under a listed credential, and does not count that absence as a lost
    /// route; a route the input still carries stays. One entry explains the
    /// whole supply, however many legs draw on it.
    pub retire_credentials: Option<&'a Path>,
    /// Trusted active configuration from the running slot. When regeneration
    /// loses a model whose trusted config carries eligible same-version free
    /// routes, those routes and aliases are restored, and a row the candidate
    /// already carries keeps the class, credential and address regeneration
    /// wrote because a declared site rule owns them after this stage. The
    /// refusal therefore belongs to [`verify_trusted_config`], which reads the
    /// config the patch stage produced. Secret references are copied only as
    /// references, never resolved into the generated config.
    pub trusted_config: Option<&'a Path>,
    /// JSON list of `{"provider": ..., "evidence": ...}` entries marking
    /// custom provider legs free: `provider` matches the provider-node id or
    /// the connection's base-url host, and `evidence` must record how the
    /// operator confirmed the provider is free (a plan or pricing page, or
    /// the account usage API). Custom legs bill unless listed.
    pub free_providers: Option<&'a Path>,
    /// DeepAI Code discovery output (non-secret): a reachable model bridge
    /// `base_url` and the catalog ids that are free (`theosPerRequest == 0`)
    /// plus, optionally, the session token's model `scope`. Discovered free
    /// legs join reviewed canonical models ahead of billed ones. Without it,
    /// `deepai-code` connections import exactly as before.
    pub deepai_code_state: Option<&'a Path>,
    /// Google AI Studio free-tier verdicts (non-secret), one per key and
    /// model, from the discovery tool's minimal probes: a listed model is
    /// free on a key only when that key's probe of it answered 200. Without
    /// it Google legs import exactly as before.
    pub google_tier_state: Option<&'a Path>,
    /// File holding the DeepAI Code session bearer token; emitted as a
    /// `file:` credential on the discovered connection. Rotates per harness
    /// session. Requires `deepai_code_state`; without it the export's own
    /// credential is kept.
    pub deepai_code_token_file: Option<&'a Path>,
    /// Optional path for `canonical-map.json`, the review artifact listing
    /// every spelling that resolves to each emitted model name. Suffixed
    /// ids (effort/`-fast`/`-no-think`) are distinct entries — they never
    /// merge into a differently-suffixed name.
    pub canonical_map: Option<&'a Path>,
}

#[derive(Clone, Copy)]
pub struct OmniRouteFallback<'a> {
    pub base_url: &'a str,
    pub key: &'a str,
}

struct Connection {
    headers: Value,
    source_id: String,
    provider: upstream::ProviderIdentity,
    credential: Option<String>,
    kind: String,
    base_url: String,
    priority: i64,
    policy: policy::ModelPolicy,
}

impl Connection {
    /// True only when the leg reaches upstream with no authentication — the
    /// sole case a per-IP anonymous offer can apply. A custom node may carry
    /// headers that authenticate upstream (`Authorization`, cookies, tokens)
    /// with `auth_type = "none"` and no credential; rather than enumerate
    /// every auth-bearing header name, any custom header marks the leg
    /// authenticated — a false positive only forgoes a free tag, never admits
    /// a keyed leg into a per-IP allowance.
    fn anonymous(&self) -> bool {
        self.credential.is_none()
            && !self
                .headers
                .as_object()
                .is_some_and(|headers| !headers.is_empty())
    }
}

// OmniRoute registry/<id>/index.ts; Gemini uses Google's documented OpenAI compatibility API.
pub const PROVIDERS: &[(&str, &str, &str)] = &[
    ("openai", KIND_OPENAI, "https://api.openai.com/v1"),
    ("anthropic", KIND_ANTHROPIC, "https://api.anthropic.com/v1"),
    ("groq", KIND_OPENAI_COMPAT, "https://api.groq.com/openai/v1"),
    ("deepseek", KIND_OPENAI_COMPAT, "https://api.deepseek.com"),
    ("mistral", KIND_OPENAI_COMPAT, "https://api.mistral.ai/v1"),
    ("xai", KIND_OPENAI_COMPAT, "https://api.x.ai/v1"),
    (
        "together",
        KIND_OPENAI_COMPAT,
        "https://api.together.xyz/v1",
    ),
    (
        "fireworks",
        KIND_OPENAI_COMPAT,
        "https://api.fireworks.ai/inference/v1",
    ),
    ("cerebras", KIND_OPENAI_COMPAT, "https://api.cerebras.ai/v1"),
    (
        "gemini",
        KIND_OPENAI_COMPAT,
        "https://generativelanguage.googleapis.com/v1beta/openai",
    ),
    ("morph", KIND_OPENAI_COMPAT, "https://api.morphllm.com/v1"),
    ("deepai", KIND_DEEPAI, upstream::DEEPAI_BASE),
    ("deepai-code", KIND_OPENAI_COMPAT, ""),
    ("aihorde", KIND_OPENAI_COMPAT, "https://oai.aihorde.net/v1"),
    (
        "kilo",
        KIND_OPENAI_COMPAT,
        "https://ai-gateway.kilo.ai/api/v1",
    ),
    (
        "kilocode",
        KIND_OPENAI_COMPAT,
        "https://ai-gateway.kilo.ai/api/v1",
    ),
];

fn string<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or("").trim()
}

/// Whether a `billing` value adds no cost to a free-only request: free
/// offers and flat-rate capacity already paid for both qualify.
fn no_cost(billing: &str) -> bool {
    matches!(billing, "free" | "included")
}

fn array<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value[field].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn deepseek_model(model: &str) -> bool {
    let mut parts = model.rsplit('/');
    let leaf = parts.next().unwrap_or_default();
    !leaf.is_empty()
        && ((leaf.len() > "deepseek-".len() && leaf.to_ascii_lowercase().starts_with("deepseek-"))
            || parts.any(|part| {
                part.eq_ignore_ascii_case("deepseek") || part.eq_ignore_ascii_case("deepseek-ai")
            }))
}

/// Anthropic rejects `temperature` and `top_p` unless they equal 1 on the
/// Claude 5 generation, Fable 5 and Opus 4.8.
fn anthropic_rejects_sampling(model: &str) -> bool {
    let leaf = model.rsplit('/').next().unwrap_or_default();
    let normalized = leaf.to_ascii_lowercase().replace('.', "-");
    let parts: Vec<_> = normalized.split('-').collect();
    matches!(parts.as_slice(), ["claude", family, "5", ..] if family.chars().all(|c| c.is_ascii_alphabetic()))
        || matches!(parts.as_slice(), ["claude", "opus", "4", "8", ..])
}

fn deployment_identity(
    dep: &Value,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    (
        string(dep, "credential").to_owned(),
        string(dep, "upstream_model").to_owned(),
        string(dep, "base_url").to_owned(),
        header_identity(&dep["headers"]),
        identity_field(&dep["strip_request_fields"]),
        identity_field(&dep["max_context"]),
        identity_field(&dep["quota"]),
        identity_field(&dep["timeout_ms"]),
        string(dep, "billing").to_owned(),
        identity_field(&dep["shared_quota"]),
        identity_field(&dep["expires_at"]),
    )
}

fn identity_field(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Array(items) if items.is_empty() => String::new(),
        other => other.to_string(),
    }
}

fn header_identity(headers: &Value) -> String {
    let Some(map) = headers.as_object() else {
        return String::new();
    };
    if map.is_empty() {
        return String::new();
    }
    let mut parts: Vec<_> = map
        .iter()
        .map(|(name, value)| format!("{name}={}", header_material(value.as_str().unwrap_or(""))))
        .collect();
    parts.sort();
    parts.join("\n")
}

/// A `file:` header reference is compared by the file bytes when that file can
/// be read at import time. If it cannot be read, the reference string itself
/// is the identity, so two unreadable paths are not treated as the same header.
fn header_material(reference: &str) -> String {
    let Some(path) = reference.strip_prefix("file:") else {
        return reference.to_owned();
    };
    if path.is_empty() {
        return reference.to_owned();
    }
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => reference.to_owned(),
    }
}

fn fallback_leg(dep: &Value) -> bool {
    dep["fallback"] == true || string(dep, "id").starts_with("omniroute-fallback")
}

fn dedupe_deployments(models: &mut [Value], ids: &mut HashSet<String>, warnings: &mut Vec<String>) {
    for model in models.iter_mut() {
        let name = string(model, "name").to_owned();
        let Some(deployments) = model.get_mut("deployments").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut order: Vec<usize> = (0..deployments.len()).collect();
        order.sort_by_key(|&index| (deployments[index]["priority"].as_i64().unwrap_or(0), index));
        let mut seen = HashSet::new();
        let mut keep = Vec::new();
        for index in order {
            if seen.insert(deployment_identity(&deployments[index])) {
                keep.push(index);
            }
        }
        let dropped = deployments.len() - keep.len();
        if dropped == 0 {
            continue;
        }
        let noun = if dropped == 1 {
            "deployment"
        } else {
            "deployments"
        };
        warnings.push(format!("{name}: dropped {dropped} duplicate {noun}"));
        *deployments = keep
            .into_iter()
            .map(|index| deployments[index].clone())
            .collect();
        renumber_deployments(deployments, &name, ids);
    }
}

fn renumber_deployments(deployments: &mut [Value], name: &str, ids: &mut HashSet<String>) {
    for dep in deployments.iter() {
        if !fallback_leg(dep) {
            ids.remove(string(dep, "id"));
        }
    }
    let native_priorities: Vec<i64> = deployments
        .iter()
        .filter(|dep| !fallback_leg(dep))
        .map(|dep| dep["priority"].as_i64().unwrap_or(0))
        .collect();
    let uniform = native_priorities.windows(2).all(|pair| pair[0] == pair[1]);
    let shared = native_priorities.first().copied().unwrap_or(0);
    let mut native_index = 0usize;
    let mut sequential = 0i64;
    let mut fallback_priority = if native_priorities.is_empty() {
        0
    } else if uniform {
        shared + 1
    } else {
        i64::try_from(native_priorities.len()).unwrap_or(i64::MAX)
    };
    for dep in deployments.iter_mut() {
        if fallback_leg(dep) {
            dep["priority"] = json!(fallback_priority);
            fallback_priority = fallback_priority.saturating_add(1);
            continue;
        }
        dep["id"] = unique(&format!("{name}-{native_index}"), ids).into();
        native_index += 1;
        if !uniform {
            dep["priority"] = json!(sequential);
            sequential += 1;
        }
    }
}

/// Merge legs evicted from undated combos into their dated canonical. A leg
/// that already serves that canonical wins, so a free route is neither
/// duplicated nor deleted; a new free leg is placed ahead of billed legs.
fn merge_relocated(
    models: &mut Vec<Value>,
    relocated: BTreeMap<String, Vec<Value>>,
    round_robin: &HashSet<String>,
    deployment_ids: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) {
    for (target, legs) in relocated {
        let index = match models
            .iter()
            .position(|model| string(model, "name") == target)
        {
            Some(index) => index,
            None => {
                warnings.push(format!(
                    "canonical {target}: created for legs moved out of undated combos"
                ));
                models.push(json!({"name":target,"aliases":[],"deployments":[]}));
                models.len() - 1
            }
        };
        let Some(deployments) = models[index]["deployments"].as_array_mut() else {
            continue;
        };
        let mut added = false;
        for leg in legs {
            // Full deployment identity, so two anonymous legs that differ only
            // by headers are distinct routes and neither is dropped.
            let duplicate = deployments
                .iter()
                .any(|existing| deployment_identity(existing) == deployment_identity(&leg));
            if duplicate {
                warnings.push(format!(
                    "canonical {target}: kept its existing {} leg instead of duplicating the moved one",
                    string(&leg, "upstream_model")
                ));
                continue;
            }
            let leg_is_no_cost = no_cost(string(&leg, "billing"));
            let position = if leg_is_no_cost {
                deployments
                    .iter()
                    .position(|existing| !no_cost(string(existing, "billing")))
                    .unwrap_or(deployments.len())
            } else {
                deployments.len()
            };
            let mut leg = leg;
            leg["id"] = unique(&format!("{target}-{position}"), deployment_ids).into();
            if round_robin.contains(&target) {
                leg["priority"] = 0.into();
            }
            deployments.insert(position, leg);
            added = true;
        }
        // Round-robin encodes its strategy as equal priorities; never rewrite
        // them, and leave priorities alone when nothing was added.
        if added && !round_robin.contains(&target) {
            for (position, dep) in deployments.iter_mut().enumerate() {
                dep["priority"] = position.into();
            }
        }
    }
}

fn unique(raw: &str, used: &mut HashSet<String>) -> String {
    let base: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let base = if base.is_empty() { "imported" } else { &base };
    let mut name = base.to_owned();
    let mut n = 2;
    while !used.insert(name.clone()) {
        name = format!("{base}-{n}");
        n += 1;
    }
    name
}

fn connection_headers(
    connection: &Value,
    nodes: &[Value],
    anonymous: bool,
    kind: &str,
    base_url: &str,
) -> Result<HashMap<String, String>, &'static str> {
    let metadata = upstream::metadata(connection)?;
    let node = nodes
        .iter()
        .find(|node| string(node, "id") == string(connection, "provider"));
    let raw = metadata
        .get("customHeaders")
        .filter(|v| !v.is_null())
        .or_else(|| node.and_then(|node| node.get("customHeaders")));
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(HashMap::new());
    };
    let parsed;
    let raw = if let Some(text) = raw.as_str() {
        parsed = serde_json::from_str::<Value>(text).map_err(|_| "invalid custom headers")?;
        &parsed
    } else {
        raw
    };
    let raw = raw.as_object().ok_or("invalid custom headers")?;
    let mut headers = HashMap::new();
    for (name, value) in raw {
        let value = value.as_str().ok_or("invalid custom headers")?;
        llmux_config::validate_deployment_header(name, value, anonymous, kind)
            .map_err(|_| "unsupported or forbidden custom headers")?;
        // The loader refuses these in their target context; refusing here too
        // keeps one bad connection from aborting the whole export.
        if let Some(message) = llmux_config::deployment_header_refusal(kind, base_url, name, value)
        {
            return Err(message);
        }
        if headers
            .insert(name.to_ascii_lowercase(), value.to_owned())
            .is_some()
        {
            return Err("duplicate custom headers");
        }
    }
    Ok(headers)
}

fn valid_secret(secret: &str) -> bool {
    !secret.is_empty()
        && !secret.starts_with("enc:v1:")
        && secret.bytes().all(|b| b.is_ascii_graphic())
}

fn unrestricted_client_key(key: &Value) -> bool {
    let Some(fields) = key.as_object() else {
        return false;
    };
    fields.iter().all(|(field, value)| {
        let field = field.replace('_', "").to_ascii_lowercase();
        if value.is_null() {
            return true;
        }
        match field.as_str() {
            "allowedmodels" | "blockedmodels" | "allowedcombos" | "allowedconnections"
            | "allowedquotas" | "ipallowlist" | "scopes" | "allowedendpoints" | "ratelimits" => {
                value.as_array().is_some_and(Vec::is_empty)
            }
            "modelaccessmode" | "catalogscope" => value.as_str() == Some("all"),
            "isactive" | "allowautocombos" | "allowccdiscoveryaliases" => {
                value == true || value.as_u64() == Some(1)
            }
            "isbanned" | "disablenonpublicmodels" | "usagelimitenabled" => {
                value == false || value.as_u64() == Some(0)
            }
            "maxrequestsperday"
            | "maxrequestsperminute"
            | "throttledelayms"
            | "maxsessions"
            | "dailyusagelimitusd"
            | "weeklyusagelimitusd"
            | "fivehourusagelimitusd" => value.as_f64() == Some(0.0),
            "accessschedule" | "revokedat" | "expiresat" | "forcedmodel" | "machineid"
            | "teamid" | "groupid" => value.as_str() == Some(""),
            "source" => value.as_str().is_some_and(|s| s != "sso"),
            _ => true,
        }
    })
}

/// Field lookup accepting the export's `camelCase` and `snake_case`
/// spellings alike, normalized the same way `unrestricted_client_key` does.
fn key_field<'a>(key: &'a Value, name: &str) -> Option<&'a Value> {
    key.as_object()?.iter().find_map(|(field, value)| {
        field
            .replace('_', "")
            .eq_ignore_ascii_case(name)
            .then_some(value)
    })
}

fn glob_list(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// Restricted fields OmniRoute enforces outside model access that have no
/// llmux2 equivalent and do not change which models a key may call: API
/// scopes (llmux2 keys are chat-only), combo/connection allowlists
/// (OmniRoute object ids — the objects they name cease to exist
/// post-migration, and the emitted `models`/`blocked` lists are the access
/// gate), the catalog-scope flag (the `models` list already gates /models),
/// and the machine binding (embedded in the key value itself).
const OMNIROUTE_INTERNAL_FIELDS: &[&str] = &[
    "scopes",
    "allowedcombos",
    "allowedconnections",
    "catalogscope",
    "machineid",
];

/// A restricted key is portable only when its whole restriction is
/// `model_access_mode = restricted` plus `allowed_models`/`blocked_models`
/// glob lists, which `server.key_policies` expresses exactly (blocked
/// matches always win), and OmniRoute-internal fields — the model lists are
/// ported, the internals are dropped and named in a warning. Any other
/// restricted field — ip allowlists, quotas, rate limits, schedules —
/// has no llmux2 equivalent, so the key keeps the fail-closed skip rather
/// than silently widening access.
fn portable_key_policy(key: &Value) -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    if key_field(key, "modelaccessmode").and_then(Value::as_str) != Some("restricted") {
        return None;
    }
    let mut dropped = Vec::new();
    let mut stripped = key.clone();
    stripped.as_object_mut()?.retain(|field, value| {
        let name = field.replace('_', "").to_ascii_lowercase();
        if OMNIROUTE_INTERNAL_FIELDS.contains(&name.as_str()) {
            if !value_is_unset(Some(value)) {
                dropped.push(field.clone());
            }
            return false;
        }
        !matches!(
            name.as_str(),
            "allowedmodels" | "blockedmodels" | "modelaccessmode"
        )
    });
    dropped.sort_unstable();
    if !unrestricted_client_key(&stripped) {
        return None;
    }
    let allowed = glob_list(key_field(key, "allowedmodels"))?;
    // Restricted mode with an empty allow list denies every model; there is
    // no usable key policy to port.
    if allowed.is_empty() {
        return None;
    }
    let blocked = match key_field(key, "blockedmodels") {
        None | Some(Value::Null) => Vec::new(),
        value => glob_list(value)?,
    };
    Some((allowed, blocked, dropped))
}

fn value_is_unset(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Bool(flag)) => !*flag,
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        _ => false,
    }
}

fn write_secret(dir: &Path, id: &str, secret: &str) -> Result<String, String> {
    let path = dir.join(id);
    // Scheduled re-imports regenerate the same credentials into a shared
    // secrets directory: an identical existing file is reused; a differing
    // one (rotated by hand or a changed export) still fails closed.
    if let Ok(existing) = fs::read_to_string(&path) {
        if existing == secret {
            return Ok(format!("file:{}", path.display()));
        }
        return Err(
            "could not create secret file (existing files are never overwritten)".to_owned(),
        );
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|_| {
        "could not create secret file (existing files are never overwritten)".to_owned()
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| "could not secure secret file")?;
    }
    file.write_all(secret.as_bytes())
        .map_err(|_| "could not write secret file".to_owned())?;
    Ok(format!("file:{}", path.display()))
}

struct Expander<'a> {
    context: &'a mut context::Overrides,
    combos: &'a HashMap<String, Value>,
    connections: &'a [Connection],
    nodes: &'a [Value],
    warnings: &'a mut Vec<String>,
    /// Families emitted as `[[shared_quotas]]`: name → the row's quota spec.
    shared_quotas: &'a mut BTreeMap<&'static str, &'static [(&'static str, u32)]>,
    remaining_steps: usize,
    exhausted: bool,
    policy: &'a policy::Policy,
    dead: &'a HashSet<String>,
    fallback_blocked: &'a mut HashSet<String>,
}

fn interrupted_direct_model(
    raw: &str,
    provider: &upstream::ProviderIdentity,
    model: &str,
    nodes: &[Value],
) -> bool {
    if matches!(provider.as_str(), "codex" | "cx") && model == "gpt-5.6-luna" {
        return false;
    }
    approved_drops::lookup(raw).is_some()
        || approved_drops::lookup(model).is_some()
        || approved_drops::lookup(&format!("{provider}/{model}")).is_some()
        || nodes.iter().any(|node| {
            string(node, "id") == provider.as_str()
                && approved_drops::lookup(&format!("{}/{model}", string(node, "prefix"))).is_some()
        })
}

fn combo_has_only_dropped_unofficial_steps(
    combos: &HashMap<String, Value>,
    combo: &Value,
    nodes: &[Value],
    explicit_dead: &HashSet<String>,
    stack: &mut Vec<String>,
    memo: &mut HashMap<String, bool>,
) -> bool {
    let steps = array(combo, "models");
    !steps.is_empty()
        && steps.iter().all(|step| {
            if step["usable"] == false
                || !string(step, "connectionId").is_empty()
                || !array(step, "allowedConnectionIds").is_empty()
            {
                return false;
            }
            let raw = step
                .as_str()
                .unwrap_or_else(|| string(step, "model"))
                .trim();
            let provider_id = match string(step, "providerId") {
                "" => string(step, "provider"),
                id => id,
            };
            let target = if string(step, "kind") == "combo-ref" {
                string(step, "comboName")
            } else if string(step, "kind") != "model"
                && provider_id.is_empty()
                && combos.contains_key(raw)
            {
                raw
            } else {
                ""
            };
            if !target.is_empty() {
                if let Some(&cached) = memo.get(target) {
                    return cached;
                }
                if explicit_dead.contains(target) || stack.iter().any(|seen| seen == target) {
                    return false;
                }
                stack.push(target.to_owned());
                let result = combos.get(target).is_some_and(|nested| {
                    combo_has_only_dropped_unofficial_steps(
                        combos,
                        nested,
                        nodes,
                        explicit_dead,
                        stack,
                        memo,
                    )
                });
                stack.pop();
                memo.insert(target.to_owned(), result);
                return result;
            }
            if raw.is_empty() {
                return false;
            }
            if approved_drops::lookup(raw).is_some() {
                return true;
            }
            let Some((provider, model)) = upstream::model_target(step, nodes) else {
                return false;
            };
            interrupted_direct_model(raw, &provider, model, nodes)
        })
}

fn references_dead(
    combos: &HashMap<String, Value>,
    nodes: &[Value],
    name: &str,
    dead: &HashSet<String>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(name.to_owned()) {
        return false;
    }
    let Some(combo) = combos.get(name) else {
        return false;
    };
    for step in array(combo, "models") {
        if step["usable"] == false {
            continue;
        }
        let raw = step
            .as_str()
            .unwrap_or_else(|| string(step, "model"))
            .trim();
        let provider_id = match string(step, "providerId") {
            "" => string(step, "provider"),
            id => id,
        };
        let target = if string(step, "kind") == "combo-ref" {
            string(step, "comboName")
        } else if string(step, "kind") != "model"
            && provider_id.is_empty()
            && combos.contains_key(raw)
        {
            raw
        } else {
            ""
        };
        if !target.is_empty()
            && (dead.contains(target) || references_dead(combos, nodes, target, dead, visited))
        {
            return true;
        }
        if target.is_empty()
            && upstream::model_target(step, nodes).is_some_and(|(provider, model)| {
                interrupted_direct_model(raw, &provider, model, nodes)
            })
        {
            return true;
        }
    }
    false
}

impl Expander<'_> {
    fn expand(&mut self, name: &str, stack: &mut Vec<String>, out: &mut Vec<Value>) {
        if stack.iter().any(|n| n == name) || stack.len() >= 64 {
            self.warnings.push(format!(
                "combo {name}: skipped cyclic or overly deep reference"
            ));
            return;
        }
        let Some(combo) = self.combos.get(name) else {
            self.warnings
                .push(format!("combo {name}: skipped missing reference"));
            return;
        };
        stack.push(name.to_owned());
        for (index, step) in array(combo, "models").iter().enumerate() {
            if self.exhausted {
                break;
            }
            if self.remaining_steps == 0 {
                self.exhausted = true;
                self.warnings.push(format!(
                    "combo {}: stopped expansion at 1024-step work budget",
                    stack[0]
                ));
                break;
            }
            self.remaining_steps -= 1;
            if step["usable"] == false {
                self.warnings
                    .push(format!("combo {name} step {index}: skipped usable: false"));
                continue;
            }
            if out.len() >= 10_000 {
                self.warnings.push(format!(
                    "combo {name}: skipped remaining steps at 10000-deployment safety limit"
                ));
                break;
            }
            let raw = step
                .as_str()
                .unwrap_or_else(|| string(step, "model"))
                .trim();
            let provider_id = match string(step, "providerId") {
                "" => string(step, "provider"),
                id => id,
            };
            let reference = if string(step, "kind") == "combo-ref" {
                Some(string(step, "comboName"))
            } else if string(step, "kind") != "model"
                && provider_id.is_empty()
                && self.combos.contains_key(raw)
            {
                Some(raw)
            } else {
                None
            };
            if let Some(target) = reference {
                if self.dead.contains(target) {
                    self.warnings.push(format!(
                        "combo {name} step {index}: skipped dead reference {target}"
                    ));
                    self.fallback_blocked.insert(stack[0].clone());
                    continue;
                }
                self.warnings.push(format!("combo {name} step {index}: expanded nested combo {target} inline; nested routing policy is not preserved"));
                self.expand(target, stack, out);
                continue;
            }
            let Some((p, model)) = upstream::model_target(step, self.nodes) else {
                self.warnings.push(format!(
                    "combo {name} step {index}: skipped invalid or wildcard model"
                ));
                continue;
            };
            if interrupted_direct_model(raw, &p, model, self.nodes) {
                self.warnings.push(format!(
                    "combo {name} step {index}: skipped interrupted direct upstream model {raw}"
                ));
                self.fallback_blocked.insert(stack[0].clone());
                continue;
            }
            let pinned = string(step, "connectionId");
            let allowed = array(step, "allowedConnectionIds");
            if !connection::valid_restrictions(step) {
                self.warnings.push(format!(
                    "combo {name} step {index}: skipped malformed connection restriction"
                ));
                continue;
            }
            let native_antigravity = self.connections.iter().any(|connection| {
                connection.provider.is_builtin("antigravity") && connection.kind == "antigravity"
            });
            let antigravity = p.is_builtin("antigravity")
                && replacements::antigravity(model).is_some()
                && !native_antigravity;
            let bridge = self
                .policy
                .openrouter_replacements
                .then(|| bridge::source(&p, self.nodes))
                .flatten()
                .filter(|_| step.get("deepaiCodeDiscovery").and_then(Value::as_bool) != Some(true));
            let redirected = antigravity || bridge.is_some();
            let replacement = if antigravity {
                if !pinned.is_empty() || !allowed.is_empty() {
                    self.warnings.push(format!("combo {name} step {index}: reviewed Antigravity replacement uses eligible Gemini connections instead of source connection restrictions"));
                }
                replacements::antigravity(model)
            } else if let Some(source) = bridge {
                let Some(replacement) = bridge::find(source, model) else {
                    self.warnings.push(format!("combo {name} step {index}: no reviewed bridge replacement for {source}/{model}"));
                    continue;
                };
                if !pinned.is_empty() || !allowed.is_empty() {
                    self.warnings.push(format!("combo {name} step {index}: reviewed bridge replacement uses eligible official connections instead of source connection restrictions"));
                }
                Some(replacement)
            } else if p.is_builtin("openrouter") && self.policy.openrouter_replacements {
                let replacement = replacements::find(model);
                if replacement.is_none() || !pinned.is_empty() || !allowed.is_empty() {
                    self.warnings.push(format!("combo {name} step {index}: no verified connected OpenRouter replacement (or source connection restriction)"));
                    continue;
                }
                replacement
            } else {
                None
            };
            let mut candidates: Vec<_> = self
                .connections
                .iter()
                .filter(|c| {
                    replacement.map_or(c.provider == p, |r| {
                        if antigravity {
                            replacements::antigravity_connection(r, c)
                        } else if bridge.is_some() {
                            bridge::matches(r, c)
                        } else {
                            replacements::matches(r, c)
                        }
                    }) && if redirected {
                        true
                    } else if !pinned.is_empty() {
                        c.source_id == pinned
                    } else {
                        allowed.is_empty()
                            || allowed.iter().any(|id| id.as_str() == Some(&c.source_id))
                    }
                })
                .collect();
            if replacement.is_some() {
                let mut seen = HashSet::new();
                candidates.retain(|c| seen.insert((&c.base_url, &c.credential)));
                if model.contains(":batch") {
                    self.warnings.push(format!("combo {name} step {index}: synchronous same-model replacement does not preserve batch scheduling or discounts"));
                }
            }
            if candidates.is_empty() {
                self.warnings.push(format!("combo {name} step {index}: skipped provider {p}: no eligible imported connection"));
            }
            if step.get("weight").is_some() || step.get("config").is_some() {
                self.warnings.push(format!(
                    "combo {name} step {index}: ignored weight/config routing metadata"
                ));
            }
            if !pinned.is_empty() && !allowed.is_empty() {
                self.warnings.push(format!("combo {name} step {index}: connectionId takes precedence over allowedConnectionIds"));
            }
            for id in allowed
                .iter()
                .filter(|_| !redirected)
                .filter_map(Value::as_str)
            {
                if !self
                    .connections
                    .iter()
                    .any(|c| c.provider == p && c.source_id == id)
                {
                    self.warnings.push(format!(
                        "combo {name} step {index}: skipped unavailable allowed connection {id}"
                    ));
                }
            }
            if candidates.len() > 10_000 - out.len() {
                self.warnings.push(format!("combo {name} step {index}: truncated connections at 10000-deployment safety limit"));
            }
            for c in candidates.into_iter().take(10_000 - out.len()) {
                let target = replacement.map_or(model, |r| r.2);
                let model = match self.policy.model(c.policy, target) {
                    Ok(model) => model,
                    Err(reason) => {
                        self.warnings
                            .push(format!("combo {name} step {index}: skipped {reason}"));
                        continue;
                    }
                };
                if c.policy == policy::ModelPolicy::DeepAiCode
                    && self
                        .policy
                        .deepai_code
                        .as_ref()
                        .is_some_and(|state| deepai_code::outside_scope(state, &model))
                {
                    self.warnings.push(format!(
                        "combo {name} step {index}: skipped DeepAI Code leg {model} — outside the session token's model scope"
                    ));
                    continue;
                }
                if c.base_url == xplabs::BASE_URL
                    && !xplabs::free_model(&model, &self.policy.xplabs_free)
                {
                    self.warnings.push(format!(
                        "combo {name} step {index}: dropped billed XPLabs route {model}"
                    ));
                    continue;
                }
                let mut deployment = json!({"base_url":c.base_url,"upstream_model":model});
                // A step's own `billing` or `_reviewed_free` is source data
                // and is never read: raw JSON cannot declare a leg free. A
                // reviewed secondary takes the same verdict as every other
                // leg on its credential, so one credential is not read two
                // ways (the loader's `consistent_free_billing` check).
                deployment["billing"] = if morph::is_included(c, &model) {
                    "included".into()
                } else if policy::billed(c, &model, self.policy) {
                    "billed".into()
                } else {
                    "free".into()
                };
                if bridge.is_some() {
                    deployment["_bridge_replacement"] = true.into();
                }
                if let Some(limit) = self.context.limit(&c.provider, &model) {
                    deployment["max_context"] = limit.into();
                }
                if c.headers
                    .as_object()
                    .is_some_and(|headers| !headers.is_empty())
                {
                    deployment["headers"] = c.headers.clone();
                }
                if c.policy == policy::ModelPolicy::Workers {
                    deployment["quota"] = json!({"rpm":self.policy.workers_rpm});
                }
                if deployment["billing"] == "free" {
                    if let Some(cond) = free_conditions::lookup(&c.base_url, &model, c.anonymous())
                    {
                        match cond.shared {
                            // Account-wide cap: legs bind the family and the
                            // gateway scopes one window per credential or
                            // provider+base URL — not per model leg.
                            Some(family) => {
                                deployment["shared_quota"] = family.into();
                                self.shared_quotas.entry(family).or_insert(cond.quota);
                            }
                            None => {
                                for &(field, value) in cond.quota {
                                    deployment["quota"][field] = value.into();
                                }
                            }
                        }
                        if let Some(stamp) = cond.expires_at {
                            deployment["expires_at"] = stamp.into();
                        }
                    }
                }
                if let Some(credential) = &c.credential {
                    deployment["credential"] = credential.clone().into();
                } else {
                    deployment["auth"] = "none".into();
                    deployment["provider"] = c.kind.clone().into();
                }
                out.push(deployment);
            }
        }
        stack.pop();
    }
}

fn overlay_value(value: toml::Value) -> Result<Value, String> {
    Ok(match value {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(n) => json!(n),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(overlay_value)
                .collect::<Result<_, _>>()?,
        ),
        toml::Value::Table(table) => {
            let mut object = serde_json::Map::new();
            for (key, value) in table {
                object.insert(key, overlay_value(value)?);
            }
            Value::Object(object)
        }
    })
}

/// Deployment fields typed as TOML datetimes in llmux-config — the only
/// schema positions needing restoration. `overlay_value` converts them to
/// RFC 3339 strings for the JSON merge; `config_to_toml` restores them to
/// bare datetimes before emission — a quoted `expires_at` fails
/// llmux-config's parse. Extend when the schema adds datetime fields.
const TOML_DATETIME_KEYS: &[&str] = &["expires_at", "priority_boost_until", "free_until"];

fn restore_toml_datetimes(value: &mut toml::Value) {
    // Restore only at the declared schema paths — models[*].deployments[*]
    // and credit_pools[*]. Same-named keys inside free-form maps (headers,
    // credential env) are user strings: converting one breaks
    // `HashMap<String, String>` on load.
    let toml::Value::Table(root) = value else {
        return;
    };
    if let Some(toml::Value::Array(pools)) = root.get_mut("credit_pools") {
        for pool in pools {
            restore_row_datetimes(pool, &["reset_at", "valid_until"]);
        }
    }
    let Some(toml::Value::Array(models)) = root.get_mut("models") else {
        return;
    };
    for model in models {
        let toml::Value::Table(model) = model else {
            continue;
        };
        let Some(toml::Value::Array(deployments)) = model.get_mut("deployments") else {
            continue;
        };
        for deployment in deployments {
            restore_row_datetimes(deployment, TOML_DATETIME_KEYS);
        }
    }
}

fn restore_row_datetimes(row: &mut toml::Value, keys: &[&str]) {
    let toml::Value::Table(row) = row else {
        return;
    };
    for key in keys {
        if let Some(toml::Value::String(stamp)) = row.get(*key).cloned() {
            if let Ok(at) = stamp.parse() {
                row.insert((*key).to_owned(), toml::Value::Datetime(at));
            }
        }
    }
}

/// JSON config → `toml::Value` for validation and emission, with the
/// overlay's datetime fields restored so they serialize bare.
pub(crate) fn config_to_toml(config: &Value) -> Result<toml::Value, String> {
    let mut value = toml::Value::try_from(config).map_err(|_| "could not encode configuration")?;
    restore_toml_datetimes(&mut value);
    Ok(value)
}

/// Overlay `[[credentials]]` rows upsert by `id`: a row naming an emitted
/// credential merges its fields into that row (e.g. `disabled = true`),
/// while a new id appends. Without this a site could never mark an emitted
/// credential disabled — a second row with the same id fails config
/// validation on duplicate ids.
fn merge_credentials(existing: &mut Vec<Value>, extra: &[Value]) {
    for row in extra {
        let id = row["id"].as_str();
        match existing
            .iter_mut()
            .find(|current| id.is_some() && current["id"].as_str() == id)
        {
            Some(current) => {
                if let (Some(current), Some(patch)) = (current.as_object_mut(), row.as_object()) {
                    for (field, value) in patch {
                        current.insert(field.clone(), value.clone());
                    }
                }
            }
            None => existing.push(row.clone()),
        }
    }
}

/// Routing fields an overlay author may set that `deployment_identity` does not
/// compare. An overlay leg that names one explicitly is a distinct route unless
/// the survivor already carries the same value.
const OVERLAY_ROUTING_FIELDS: [&str; 7] = [
    "auth",
    "provider",
    "fallback",
    "priority",
    "priority_boost",
    "priority_boost_until",
    "nonstream_max_output_tokens",
];

/// True when the overlay leg adds no route the survivor does not already serve.
/// Absent routing fields mean "no opinion", so a verbatim repeat still merges,
/// and a field spelled out with its default value (`priority = 0`,
/// `fallback = false`) is the same as leaving it out.
fn overlay_leg_matches(existing: &Value, overlay: &Value) -> bool {
    deployment_identity(existing) == deployment_identity(overlay)
        && OVERLAY_ROUTING_FIELDS
            .iter()
            .all(|field| overlay_field_matches(existing, overlay, field))
}

fn overlay_field_matches(existing: &Value, overlay: &Value, field: &str) -> bool {
    match overlay.get(field) {
        None | Some(Value::Null) => true,
        Some(value) => match field {
            // A default spelled out is the same route. A value of the wrong
            // type is not a default: keep the leg so config validation rejects
            // the overlay instead of silently merging it away.
            "priority" => value.as_i64().is_some_and(|priority| {
                existing
                    .get("priority")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    == priority
            }),
            "fallback" => value.as_bool().is_some_and(|fallback| {
                existing
                    .get("fallback")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    == fallback
            }),
            _ => existing.get(field) == Some(value),
        },
    }
}

/// `aliases` and `exclude` must be string lists; a scalar would otherwise be
/// silently discarded while the import still succeeds.
fn overlay_string_list(name: &str, field: &str, value: &Value) -> Result<(), String> {
    let valid = value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "site overlay model {name}: {field} must be an array of strings"
        ))
    }
}

/// Merge two string lists without losing either side's entries.
fn union_strings(existing: &Value, extra: &Value) -> Value {
    let mut merged: Vec<Value> = existing.as_array().cloned().unwrap_or_default();
    for item in extra.as_array().into_iter().flatten() {
        if !merged.iter().any(|current| current == item) {
            merged.push(item.clone());
        }
    }
    Value::Array(merged)
}

/// Upsert overlay models by name: an overlay row for a model the export already
/// emits (or that snapshot relocation created) merges its deployments into that
/// row instead of defining the name twice.
fn merge_overlay_models(
    existing: &mut Vec<Value>,
    extra: &[Value],
    redirected: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut ids: HashSet<String> = existing
        .iter()
        .flat_map(|model| array(model, "deployments").iter())
        .map(|deployment| string(deployment, "id").to_owned())
        .collect();
    for row in extra {
        let name = string(row, "name");
        if let Some(deployments) = row.get("deployments") {
            if !deployments.is_array() {
                return Err(format!(
                    "site overlay model {name}: deployments must be an array of tables ([[models.deployments]])"
                ));
            }
        }
        let deployments = array(row, "deployments");
        for field in ["aliases", "exclude"] {
            if let Some(value) = row.get(field) {
                overlay_string_list(name, field, value)?;
            }
        }
        let target = existing
            .iter_mut()
            .find(|model| string(model, "name") == name);
        let Some(target) = target else {
            for deployment in deployments {
                ids.insert(string(deployment, "id").to_owned());
            }
            existing.push(row.clone());
            continue;
        };
        if let (Some(fields), Some(row)) = (target.as_object_mut(), row.as_object()) {
            for (field, value) in row {
                if field == "name" || field == "deployments" {
                    continue;
                }
                // Aliases and catch-all exclusions are access surfaces: merge
                // them so neither the export nor the site loses a name.
                let merged = if field == "aliases" || field == "exclude" {
                    Some(union_strings(
                        fields.get(field).unwrap_or(&Value::Null),
                        value,
                    ))
                } else {
                    None
                };
                fields.insert(field.clone(), merged.unwrap_or_else(|| value.clone()));
            }
        }
        let Some(target_deployments) = target["deployments"].as_array_mut() else {
            continue;
        };
        for deployment in deployments {
            let mut deployment = deployment.clone();
            let id = string(&deployment, "id").to_owned();
            // A leg that repeats a route already on the target is dropped, but
            // a budget guard naming its id must follow the survivor: validation
            // rejects an unknown deployment id.
            if let Some(survivor) = target_deployments
                .iter()
                .find(|current| overlay_leg_matches(current, &deployment))
            {
                ids.insert(id.clone());
                let survivor_id = string(survivor, "id").to_owned();
                if survivor_id != id {
                    redirected.push((id, survivor_id));
                }
                continue;
            }
            if ids.contains(&id) {
                let renamed_id = unique(&format!("{name}-overlay"), &mut ids);
                deployment["id"] = renamed_id.clone().into();
                redirected.push((id, renamed_id));
            } else {
                ids.insert(id);
            }
            target_deployments.push(deployment);
        }
    }
    Ok(())
}

/// A renamed or dropped overlay deployment keeps its budget-guard reference in
/// step, and a guard never lists the same surviving leg twice.
fn rewrite_guard_ids(config: &mut serde_json::Map<String, Value>, redirected: &[(String, String)]) {
    let Some(guards) = config
        .get_mut("budget_guards")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for guard in guards {
        let Some(deployments) = guard.get_mut("deployments").and_then(Value::as_array_mut) else {
            continue;
        };
        for deployment in deployments.iter_mut() {
            let Some(current) = deployment.as_str() else {
                continue;
            };
            if let Some((_, new)) = redirected.iter().find(|(old, _)| old == current) {
                *deployment = new.clone().into();
            }
        }
        let mut seen = HashSet::new();
        deployments.retain(|deployment| match deployment.as_str() {
            Some(id) => seen.insert(id.to_owned()),
            None => true,
        });
    }
}

fn merge_overlay(config: &mut Value, overlay: Value) -> Result<(), String> {
    let (config, overlay) = match (config.as_object_mut(), overlay.as_object()) {
        (Some(config), Some(overlay)) => (config, overlay),
        _ => return Err("site overlay must be a TOML table".to_owned()),
    };
    let mut redirected = Vec::new();
    for (key, value) in overlay {
        if key == "models" {
            if let (Some(existing), Value::Array(extra)) = (
                config.get_mut("models").and_then(Value::as_array_mut),
                &value,
            ) {
                merge_overlay_models(existing, extra, &mut redirected)?;
                continue;
            }
        }
        match (config.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(extra)) => {
                for (inner, inner_value) in extra {
                    existing.insert(inner.clone(), inner_value.clone());
                }
            }
            (Some(Value::Array(existing)), Value::Array(extra)) => {
                if key == "credentials" {
                    merge_credentials(existing, extra);
                } else {
                    existing.extend(extra.iter().cloned());
                }
            }
            (_, value) => {
                config.insert(key.clone(), value.clone());
            }
        }
    }
    if !redirected.is_empty() {
        rewrite_guard_ids(config, &redirected);
    }
    Ok(())
}

/// Writes a new configuration and exclusive secret files. Existing files are never overwritten.
/// Paths in the resulting configuration are absolute; warnings never include credential values.
pub fn import(
    input: &str,
    output: &Path,
    secrets_dir: Option<&Path>,
) -> Result<ImportReport, String> {
    import_with_options(input, output, secrets_dir, &ImportOptions::default())
}

pub fn import_with_fallback(
    input: &str,
    output: &Path,
    secrets_dir: Option<&Path>,
    fallback: Option<OmniRouteFallback<'_>>,
) -> Result<ImportReport, String> {
    import_with_options(
        input,
        output,
        secrets_dir,
        &ImportOptions {
            omniroute_fallback: fallback,
            ..Default::default()
        },
    )
}

fn no_importable_models_error(warnings: &[String]) -> String {
    if warnings
        .iter()
        .any(|warning| warning.contains("--omniroute-fallback"))
    {
        "no importable models; pass --omniroute-fallback and --omniroute-key to keep serving DuckDuckGo and Cloudflare Playground through OmniRoute".into()
    } else {
        "no importable models; no configuration written".into()
    }
}

/// Seven GPT models migrated off OmniRoute combos onto native Codex OAuth legs
/// (`openai_responses` -> `https://chatgpt.com/backend-api/codex`).
///
/// Per OpenAI Terms of Use and Codex CLI OAuth documentation, personal ChatGPT
/// / Codex OAuth is restricted to the owner's individual account; every emitted
/// model is gated via `allowed_keys` to unrestricted owner gateway keys only
/// and is never exposed to restricted buyer keys or fallback pools.
const NATIVE_CODEX_GPT_MODELS: &[&str] = &[
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
];

/// The model spellings regeneration must treat as dead: the reviewed drop
/// table plus the sweep's own list. The sweep writes
/// `{"schema_version":1,"run_id":…,"observed_at_unix":…,"models":[…]}` so the
/// deploy guard can tell its evidence from a hand-edited list; a bare array
/// (the pre-evidence format) stays accepted here. The second set is what the
/// sweep named on its own, which the import also uses for the legacy on/off
/// switches it must not flip.
fn dead_models(
    exclude_models: Option<&Path>,
) -> Result<(HashSet<String>, HashSet<String>), String> {
    let mut dead: HashSet<String> = approved_drops::USER_APPROVED_DROPS
        .iter()
        .map(|drop| drop.spelling.to_owned())
        .collect();
    let mut explicit_dead: HashSet<String> = HashSet::new();
    let Some(path) = exclude_models else {
        return Ok((dead, explicit_dead));
    };
    let text = fs::read_to_string(path)
        .map_err(|e| format!("could not read --exclude-models {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "--exclude-models {} must be a JSON array of nonempty model names or the sweep's evidence object with `models`: {e}",
            path.display()
        )
    })?;
    let listed = match &value {
        Value::Object(map) => map.get("models").cloned().ok_or_else(|| {
            format!(
                "--exclude-models {} is an object without a `models` list",
                path.display()
            )
        })?,
        other => other.clone(),
    };
    let listed: Vec<String> = serde_json::from_value(listed).map_err(|_| {
        format!(
            "--exclude-models {} must be a JSON array of nonempty model names",
            path.display()
        )
    })?;
    if listed
        .iter()
        .any(|name| name.is_empty() || name.contains('*'))
    {
        return Err(format!(
            "--exclude-models {} must be a JSON array of nonempty model names",
            path.display()
        ));
    }
    explicit_dead.extend(listed.iter().cloned());
    dead.extend(listed);
    Ok((dead, explicit_dead))
}

/// `llmux-import --verify-trusted CONFIG`: the trusted free-route guard on the
/// config the site patch produced.
///
/// `import_with_options` repairs the routes regeneration lost, but a declared
/// site rule may rewrite a leg's class, credential or address afterwards. This
/// entry point therefore re-reads the patched candidate and applies the same
/// refusal to it: a served free route that now carries another supply, another
/// authentication identity, another header value or a narrower key set, and a
/// model left with no free same-version route, still stop the run before any
/// slot swap. It writes nothing.
pub fn verify_trusted_config(
    config: &Path,
    trusted_config: &Path,
    secrets_dir: &Path,
    parked_legs: Option<&Path>,
    exclude_models: Option<&Path>,
    retire_credentials: Option<&Path>,
) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(config)
        .map_err(|e| format!("could not read --verify-trusted {}: {e}", config.display()))?;
    ConfigInventory::parse(&text).map_err(|error| {
        format!(
            "--verify-trusted {} is not loadable: {error}",
            config.display()
        )
    })?;
    let document = toml::from_str::<toml::Value>(&text)
        .map_err(|_| format!("--verify-trusted {} must be valid TOML", config.display()))?;
    let final_config = overlay_value(document)?;
    let (dead, _explicit_dead) = dead_models(exclude_models)?;
    let parked = match parked_legs {
        Some(path) => ParkedLegs::load(path)?,
        None => ParkedLegs::default(),
    };
    let retired = match retire_credentials {
        Some(path) => RetireCredentials::load(path)?,
        None => RetireCredentials::default(),
    };
    let mut warnings = Vec::new();
    let Some(trusted) = regen_guard::load(trusted_config, secrets_dir, &mut warnings)? else {
        warnings.push(format!(
            "--verify-trusted {}: no model survives the identity guard; nothing to compare",
            trusted_config.display()
        ));
        return Ok(warnings);
    };
    regen_guard::verify_trusted_routes(
        &final_config,
        &trusted,
        &dead,
        &parked,
        &retired,
        &mut warnings,
    )?;
    Ok(warnings)
}

pub fn import_with_options(
    input: &str,
    output: &Path,
    secrets_dir: Option<&Path>,
    options: &ImportOptions<'_>,
) -> Result<ImportReport, String> {
    let mut policy = policy::Policy::load(options)?;
    // Free XPLabs variants published after the reviewed table was written are
    // read from the sidecar beside the emitted config, so a new free model
    // needs no Rust edit. Entries without their own zero-cost evidence fail
    // closed, and a malformed sidecar stops the import instead of guessing.
    policy.xplabs_free = xplabs::sidecar_variants(output)?;
    let (mut dead, explicit_dead) = dead_models(options.exclude_models)?;
    let parked = match options.parked_legs {
        Some(path) => ParkedLegs::load(path)?,
        None => ParkedLegs::default(),
    };
    let retired = match options.retire_credentials {
        Some(path) => RetireCredentials::load(path)?,
        None => RetireCredentials::default(),
    };
    let nous = match (options.nous_state, options.nous_models) {
        (None, None) => None,
        (Some(state), Some(models)) => Some(nous::Nous::load(state, models)?),
        _ => return Err("--nous-state and --nous-models must be provided together".into()),
    };
    let fallback = options.omniroute_fallback;
    if let Some(options) = &fallback {
        if upstream::openrouter_url(options.base_url) {
            return Err("--omniroute-fallback cannot target OpenRouter".into());
        }
        if !["env:", "file:"].iter().any(|prefix| {
            options
                .key
                .strip_prefix(prefix)
                .is_some_and(|value| !value.is_empty())
        }) {
            return Err("--omniroute-key must be a nonempty env: or file: secret reference".into());
        }
    }
    let root: Value =
        serde_json::from_str(input).map_err(|_| "invalid OmniRoute JSON".to_owned())?;
    if !root.is_object() {
        return Err("export must be a JSON object".into());
    }
    let mut warnings = Vec::new();
    let root = if root.get("provider_connections").is_some() {
        warnings.push("SQLite table dump: normalized rows; unrelated roots are ignored".into());
        db_dump::normalize(&root)?
    } else {
        root
    };
    match root["_meta"]["version"].as_str() {
        Some("omniroute-v3-legacy-export") => {}
        None => warnings.push("missing export version; interpreting as legacy db.json".into()),
        _ => return Err("unsupported OmniRoute export version".into()),
    }
    for key in ["providerConnections", "providerNodes", "combos", "apiKeys"] {
        if root.get(key).is_some_and(|v| !v.is_array()) {
            return Err(format!("{key} must be an array"));
        }
    }
    let output = std::path::absolute(output).map_err(|_| "could not resolve output path")?;
    if output.exists() {
        return Err("output already exists".into());
    }
    let dir: PathBuf = secrets_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output.parent().unwrap().join("secrets"));
    let dir = std::path::absolute(dir).map_err(|_| "could not resolve secrets path")?;
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("secrets directory must not be a symlink".into());
    }
    // The map artifact is a plain truncating write: it must not be able to
    // stand in for the output configuration or overwrite a credential file.
    if let Some(path) = options.canonical_map {
        let path =
            std::path::absolute(path).map_err(|_| "could not resolve --canonical-map path")?;
        if path == output || path.starts_with(&dir) {
            return Err(
                "--canonical-map must not collide with the output configuration or secrets directory"
                    .into(),
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .map_err(|_| "could not create secrets directory")?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|_| "could not secure secrets directory")?;
    }
    #[cfg(not(unix))]
    return Err("secure secret-file creation currently requires Unix".into());
    let mut ids = HashSet::new();
    let mut credentials = Vec::new();
    let mut connections = Vec::new();
    let mut source_ids = HashSet::new();
    let workers_credential = policy.workers.as_ref().map(|workers| {
        let id = unique("workers-ai", &mut ids);
        credentials.push(json!({"id":id,"kind":"api_key","provider":"openai_compat","key":workers.reference,"quota":{"fixed":[{"unit":"tokens","max":policy::WORKERS_TPD,"span_secs":86_400,"anchor":"1970-01-01T00:00:00Z"}]}}));
        warnings.push(format!("Workers AI deployments cap at rpm={} each and share one credential {} estimated-token daily limit (fixed window, resets 00:00 UTC) across the account, NOT an account-wide neuron/daily spending cap; enforce free-only billing at Cloudflare", policy.workers_rpm, policy::WORKERS_TPD));
        connections.push(Connection {headers:json!({}),source_id:"workers-ai-opt-in".into(),provider:upstream::ProviderIdentity::Builtin("workers-ai".into()),credential:Some(id.clone()),kind:"openai_compat".into(),base_url:workers.base_url.clone(),priority:i64::MAX,policy:policy::ModelPolicy::Workers});
        id
    });
    // The site overlay is read once here: the self-referential guard below
    // needs the emitted listen port, which comes from --listen, else the
    // overlay's [server].listen, else the 8080 default — and the merged
    // config reuses the same parsed value later.
    let overlay = options
        .overlay
        .map(|path| {
            overlay_value(
                toml::from_str::<toml::Value>(
                    &fs::read_to_string(path)
                        .map_err(|_| "could not read site overlay TOML".to_owned())?,
                )
                .map_err(|_| "invalid site overlay TOML".to_owned())?,
            )
        })
        .transpose()?;
    if overlay.as_ref().is_some_and(|overlay| {
        array(overlay, "models").iter().any(|model| {
            array(model, "deployments")
                .iter()
                .any(|dep| upstream::openrouter_url(string(dep, "base_url")))
        })
    }) {
        return Err("site overlay cannot target OpenRouter".into());
    }
    let trusted = options
        .trusted_config
        .map(|path| regen_guard::load(path, &dir, &mut warnings))
        .transpose()?
        .flatten();
    // Connections resolving to this gateway's own listen port through a
    // container host alias are the OmniRoute -> llmux2 bridge; importing
    // them would loop requests. Guard the port the emitted config actually
    // binds: --listen, else the overlay's [server].listen, else 8080.
    let listen_port = match options.listen {
        Some(listen) => listen
            .parse::<std::net::SocketAddr>()
            .map_or(8080, |addr| addr.port()),
        None => overlay
            .as_ref()
            .and_then(|value| value["server"]["listen"].as_str())
            .and_then(|listen| listen.parse::<std::net::SocketAddr>().ok())
            .map_or(8080, |addr| addr.port()),
    };
    let nodes = array(&root, "providerNodes");
    for (index, c) in array(&root, "providerConnections").iter().enumerate() {
        let label = format!("connection {index} ({})", string(c, "id"));
        let identity = connection::identity(c, nodes);
        if let Some(reason) = devin::excluded(identity) {
            warnings.push(format!("{label}: skipped {reason}"));
            continue;
        }
        if upstream::openrouter_connection(c, nodes) {
            warnings.push(format!("{label}: skipped OpenRouter"));
            continue;
        }
        let auth = match connection::select_auth(
            c,
            array(&root, "providerNodes"),
            policy.workers.is_some(),
        ) {
            Ok(key) => key,
            Err(reason) => {
                warnings.push(format!("{label}: skipped {reason}"));
                continue;
            }
        };
        let (kind, base_url) = match if matches!(auth, connection::SelectedAuth::Workers) {
            Ok((
                "openai_compat".into(),
                policy.workers.as_ref().unwrap().base_url.clone(),
            ))
        } else if let connection::SelectedAuth::Oauth(oauth) = &auth {
            Ok((oauth.kind.to_owned(), oauth.base_url.to_owned()))
        } else {
            let nodes = array(&root, "providerNodes");
            let discovered_endpoint = policy
                .deepai_code
                .as_ref()
                .filter(|_| {
                    deepai_code::reviewed_source(c, nodes)
                        && upstream::declares_no_endpoint(c, nodes)
                })
                .map(|state| deepai_code::with_endpoint(c, &state.base_url));
            upstream::resolve(
                discovered_endpoint.as_ref().unwrap_or(c),
                nodes,
                matches!(auth, connection::SelectedAuth::Key(_)),
                &mut warnings,
                listen_port,
            )
        } {
            Ok(provider) => provider,
            Err(reason) => {
                warnings.push(format!("{label}: skipped {reason}"));
                continue;
            }
        };
        let headers = match connection_headers(
            c,
            array(&root, "providerNodes"),
            matches!(auth, connection::SelectedAuth::None),
            &kind,
            &base_url,
        ) {
            Ok(headers) => headers,
            Err(reason) => {
                warnings.push(format!("{label}: skipped {reason}"));
                continue;
            }
        };
        let source_id = string(c, "id");
        let mut header_refs = serde_json::Map::new();
        for (name, value) in headers {
            // Deterministic per connection+header name so a scheduled
            // re-import resolves the same secret file; the `header-` prefix
            // can never collide with `upstream-{source_id}` credential names.
            let id = unique(&format!("header-{source_id}-{name}"), &mut ids);
            header_refs.insert(name, write_secret(&dir, &id, &value)?.into());
        }
        if source_id.is_empty() || !source_ids.insert(source_id.to_owned()) {
            warnings.push(format!("{label}: skipped missing/duplicate connection id"));
            continue;
        }
        let keyed = matches!(auth, connection::SelectedAuth::Key(_));
        let workers_auth = matches!(auth, connection::SelectedAuth::Workers);
        let credential = match auth {
            connection::SelectedAuth::Workers => workers_credential.clone(),
            connection::SelectedAuth::Key(value) => {
                if policy::kilo(identity) && policy.kilo_free.is_none() {
                    warnings.push(format!(
                        "{label}: keyed Kilo requires --kilo-free-models; skipped to avoid cost"
                    ));
                    continue;
                }
                let id = unique(&format!("upstream-{source_id}"), &mut ids);
                let key = write_secret(&dir, &id, value)?;
                let mut credential = json!({"id":id,"kind":"api_key","provider":kind,"key":key});
                if policy.morph_ultra && base_url == morph::OFFICIAL_URL {
                    credential["allowed_upstream_models"] = json!(morph::ULTRA_MODELS);
                }
                credentials.push(credential);
                Some(id)
            }
            connection::SelectedAuth::Oauth(oauth) => {
                let id = unique(&format!("upstream-{source_id}"), &mut ids);
                let refresh = write_secret(&dir, &id, &oauth.refresh)?;
                let mut credential = json!({
                    "id": id,
                    "kind": "oauth",
                    "provider": kind,
                    "token_url": oauth.token_url,
                    "client_id": oauth.client_id,
                    "refresh_token": refresh,
                });
                if let Some(secret) = &oauth.client_secret {
                    let secret_id = unique(&format!("{id}-secret"), &mut ids);
                    credential["client_secret"] = write_secret(&dir, &secret_id, secret)?.into();
                }
                if let Some(scopes) = &oauth.scopes {
                    credential["scopes"] = json!(scopes);
                }
                credentials.push(credential);
                if kind == "openai_responses" {
                    header_refs.insert("originator".into(), "codex_cli_rs".into());
                    header_refs.insert("version".into(), "0.165.0".into());
                    header_refs.insert(
                        "user-agent".into(),
                        "codex-cli/0.165.0 (Linux; x86_64)".into(),
                    );
                    header_refs.insert("origin".into(), "https://chatgpt.com".into());
                    if let Some(workspace) = &oauth.workspace {
                        header_refs.insert("chatgpt-account-id".into(), workspace.clone().into());
                    }
                }
                if kind == "antigravity" {
                    if let Some(project) = &oauth.project {
                        header_refs.insert("x-llmux-project".into(), project.clone().into());
                    }
                }
                Some(id)
            }
            connection::SelectedAuth::None if kind == KIND_DEVIN_ACP => {
                warnings.push(format!("{label}: Devin CLI bridge uses the host's own devin credentials; none imported"));
                None
            }
            connection::SelectedAuth::None => {
                if kind != KIND_OPENAI_COMPAT {
                    warnings.push(format!(
                        "{label}: skipped anonymous auth requires an OpenAI-compatible provider"
                    ));
                    continue;
                }
                let provider = connection::identity(c, array(&root, "providerNodes"));
                if provider == "aihorde" {
                    warnings.push(format!("{label}: AI Horde anonymous use may be restricted under load; imported without Authorization"));
                } else {
                    warnings.push(format!("{label}: Kilo anonymous access uses per-IP limits; imported without Authorization"));
                }
                None
            }
        };
        let morph_ultra = policy.morph_ultra && keyed && base_url == morph::OFFICIAL_URL;
        connections.push(Connection {
            headers: Value::Object(header_refs),
            source_id: source_id.into(),
            provider: upstream::ProviderIdentity::connection(
                string(c, "provider"),
                array(&root, "providerNodes"),
            ),
            credential,
            base_url,
            priority: c["priority"].as_i64().unwrap_or(0),
            policy: if workers_auth {
                policy::ModelPolicy::Workers
            } else if policy::kilo(identity) && keyed {
                policy::ModelPolicy::KiloFree
            } else if morph_ultra {
                policy::ModelPolicy::MorphUltra
            } else if kind == KIND_DEEPAI {
                policy::ModelPolicy::DeepAiText
            } else if kind == KIND_OPENAI_COMPAT
                && deepai_code::reviewed_source(c, array(&root, "providerNodes"))
            {
                policy::ModelPolicy::DeepAiCode
            } else {
                policy::ModelPolicy::Any
            },
            kind,
        });
        if c.get("globalPriority").is_some()
            || c.get("maxConcurrent").is_some()
            || c.get("rateLimitOverrides").is_some()
        {
            warnings.push(format!(
                "{label}: ignored global priority and account-level limits"
            ));
        }
    }
    if let Some(reference) = &policy.kilo_key {
        if policy.kilo_free.is_none() {
            warnings.push(
                "keyed Kilo requires --kilo-free-models; external key skipped to avoid cost".into(),
            );
        } else {
            let id = unique("kilo-external", &mut ids);
            credentials
                .push(json!({"id":id,"kind":"api_key","provider":"openai_compat","key":reference}));
            let mut providers: Vec<_> = connections
                .iter()
                .filter(|c| c.base_url == "https://ai-gateway.kilo.ai/api/v1")
                .map(|c| c.provider.clone())
                .collect();
            providers.extend(
                ["kilo", "kilocode"].map(|id| upstream::ProviderIdentity::Builtin(id.into())),
            );
            providers.sort();
            providers.dedup();
            let mut external_ids: HashSet<_> = array(&root, "providerConnections")
                .iter()
                .map(|c| string(c, "id").to_owned())
                .collect();
            for provider in providers {
                connections.push(Connection {
                    headers: json!({}),
                    source_id: unique(&format!("kilo-external-{provider}"), &mut external_ids),
                    provider,
                    credential: Some(id.clone()),
                    kind: "openai_compat".into(),
                    base_url: "https://ai-gateway.kilo.ai/api/v1".into(),
                    priority: i64::MAX,
                    policy: policy::ModelPolicy::KiloFree,
                });
            }
        }
    }
    if let Some(state) = &policy.deepai_code {
        for id in deepai_code::unmapped(state) {
            warnings.push(format!("unmapped free DeepAI catalog id {id}"));
        }
        let discovered = match &policy.deepai_code_token {
            Some(token) => {
                let id = unique("deepai-code-discovered", &mut ids);
                credentials
                    .push(json!({"id":id,"kind":"api_key","provider":"openai_compat","key":token}));
                Some(id)
            }
            None => None,
        };
        let mut attached = false;
        for c in &mut connections {
            if deepai_code::discovered(c) {
                c.base_url = state.base_url.clone();
                if let Some(id) = &discovered {
                    c.credential = Some(id.clone());
                }
                attached = true;
            }
        }
        if !attached {
            match discovered {
                Some(credential) => connections.push(Connection {
                    headers: json!({}),
                    source_id: unique("deepai-code-discovered", &mut source_ids),
                    provider: upstream::ProviderIdentity::Builtin("deepai-code".into()),
                    credential: Some(credential),
                    kind: "openai_compat".into(),
                    base_url: state.base_url.clone(),
                    priority: i64::MAX,
                    policy: policy::ModelPolicy::DeepAiCode,
                }),
                None => warnings.push(
                    "deepai-code state given without --deepai-code-token-file and no keyed deepai-code connection exists; no free legs emitted".into(),
                ),
            }
        }
    }
    connections.sort_by_key(|c| c.priority);
    let mut combos = HashMap::new();
    let mut combo_ids = HashMap::new();
    let mut order = Vec::new();
    for (i, entry) in array(&root, "combos").iter().enumerate() {
        let combo = if let Some(data) = entry.get("data") {
            if let Some(data) = data.as_str() {
                match serde_json::from_str(data) {
                    Ok(combo) => combo,
                    Err(_) => {
                        warnings.push(format!("combo {i}: skipped invalid data JSON"));
                        continue;
                    }
                }
            } else {
                data.clone()
            }
        } else {
            entry.clone()
        };
        let name = string(&combo, "name").to_owned();
        if name.is_empty() || combos.contains_key(&name) {
            warnings.push(format!("combo {i}: skipped empty/duplicate name"));
            continue;
        }
        if combo["name"].as_str() != Some(&name) {
            warnings.push(format!("combo {i}: trimmed whitespace from model name"));
        }
        if combo.get("models").is_some_and(|v| !v.is_array()) {
            warnings.push(format!("combo {name}: skipped malformed model steps"));
            continue;
        }
        order.push(name.clone());
        let id = string(entry, "id");
        if !id.is_empty() {
            combo_ids
                .entry(id.to_owned())
                .or_insert_with(|| name.clone());
        }
        combos.insert(name, combo);
    }
    let fallback_exclusions = fallback
        .map(|_| {
            let mut excluded = fallback::exclusions(&root, &combos, &combo_ids, "codex")?;
            excluded.extend(fallback::exclusions(
                &root,
                &combos,
                &combo_ids,
                "openrouter",
            )?);
            Ok::<_, String>(excluded)
        })
        .transpose()?;
    if policy.openrouter_replacements {
        for name in &order {
            if let Some(model) = name.strip_prefix("openrouter/") {
                if let Some(combo) = combos.get_mut(name) {
                    combo["models"] =
                        json!([
                            upstream::ProviderIdentity::Builtin("openrouter".into()).step(model)
                        ]);
                    warnings.push(format!(
                        "combo {name}: source combo replaced by reviewed official-only policy"
                    ));
                }
            }
        }
    }
    let mut context = context::Overrides::load(&root, &mut warnings);
    let mut direct = direct::collect(&combos, nodes, &connections);
    replacements::seed_antigravity(&mut direct, &connections);
    if policy.openrouter_replacements {
        replacements::seed(&mut direct, &connections);
        bridge::seed(&mut direct, nodes, &connections);
    }
    let mut fallback_blocked = HashSet::new();
    let mut unavailable_combos = HashSet::new();
    if policy.openrouter_replacements {
        let mappings = aliases::sorted_mappings(&root);
        let targets: HashSet<_> = mappings
            .iter()
            .filter_map(|row| combo_ids.get(string(row, "comboId")))
            .collect();
        loop {
            unavailable_combos.clear();
            for target in &targets {
                let mut deployments = Vec::new();
                Expander {
                    context: &mut context,
                    combos: &combos,
                    connections: &connections,
                    nodes,
                    warnings: &mut Vec::new(),
                    shared_quotas: &mut BTreeMap::new(),
                    remaining_steps: 1024,
                    exhausted: false,
                    policy: &policy,
                    dead: &dead,
                    fallback_blocked: &mut fallback_blocked,
                }
                .expand(target, &mut Vec::new(), &mut deployments);
                if deployments.is_empty() {
                    if let Some(state) = &policy.deepai_code {
                        let mut scan_warnings = Vec::new();
                        if let Some(step) =
                            deepai_code::step(target, state, &connections, &mut scan_warnings)
                        {
                            let discovered =
                                HashMap::from([((*target).clone(), json!({"models":[step]}))]);
                            Expander {
                                context: &mut context,
                                combos: &discovered,
                                connections: &connections,
                                nodes,
                                warnings: &mut scan_warnings,
                                shared_quotas: &mut BTreeMap::new(),
                                remaining_steps: 1,
                                exhausted: false,
                                policy: &policy,
                                dead: &dead,
                                fallback_blocked: &mut fallback_blocked,
                            }
                            .expand(
                                target,
                                &mut Vec::new(),
                                &mut deployments,
                            );
                        }
                    }
                }
                if deployments.is_empty() {
                    unavailable_combos.insert((*target).clone());
                }
            }
            let blocked: Vec<_> = combos
                .iter()
                .filter(|(name, combo)| {
                    name.starts_with("openrouter/") && !array(combo, "models").is_empty()
                })
                .filter(|(name, _)| {
                    mappings
                        .iter()
                        .find(|row| aliases::matches(string(row, "pattern"), name))
                        .is_some_and(|mapping| {
                            aliases::mapping_target(
                                mapping,
                                &combos,
                                &combo_ids,
                                Some(&unavailable_combos),
                            )
                            .is_none()
                        })
                })
                .map(|(name, _)| name.clone())
                .collect();
            if blocked.is_empty() {
                break;
            }
            for name in blocked {
                if let Some(combo) = combos.get_mut(&name) {
                    combo["models"] = json!([]);
                }
            }
        }
    }
    let prepared = aliases::prepare(
        &root,
        &combos,
        &combo_ids,
        &direct,
        &mut order,
        &mut warnings,
        policy
            .openrouter_replacements
            .then_some(&unavailable_combos),
    );
    let aliases::Prepared {
        resolved: mut aliases,
        mut synthetic,
        unavailable: unavailable_aliases,
        dropped_suffixed,
    } = prepared;
    // Aliases into a dead route die with it and join the exclusion set so the
    // catch-all cannot resurrect them either.
    aliases.retain(|alias, target| {
        let keep = !dead.contains(alias) && !dead.contains(target);
        if !keep {
            dead.insert(alias.clone());
        }
        keep
    });
    direct.extend(direct::collect(&synthetic, nodes, &connections));
    for (name, model) in direct {
        let official = policy.openrouter_replacements
            && name
                .strip_prefix("openrouter/")
                .is_some_and(|model| replacements::find(model).is_some())
            && !unavailable_aliases.contains(&name);
        if combos.contains_key(&name) || (!official && direct::reserved(&root, &name)) {
            warnings.push(format!(
                "direct {name}: collision; existing combo/alias wins"
            ));
        } else if let std::collections::hash_map::Entry::Vacant(entry) =
            synthetic.entry(name.clone())
        {
            order.push(name);
            entry.insert(model);
        }
    }
    let codex_provider = connections
        .iter()
        .find(|c| {
            matches!(c.provider.as_str(), "codex" | "cx")
                && c.kind == KIND_OPENAI_RESPONSES
                && c.credential.is_some()
        })
        .map(|c| c.provider.clone());
    if let Some(provider) = codex_provider.as_ref() {
        if !explicit_dead.contains("gpt-5.6-luna") {
            dead.remove("gpt-5.6-luna");
        }
        for &codex_model in NATIVE_CODEX_GPT_MODELS {
            if direct::reserved(&root, codex_model) {
                continue;
            }
            fallback_blocked.insert(codex_model.to_owned());
            if !dead.contains(codex_model)
                && !combos.contains_key(codex_model)
                && !synthetic.contains_key(codex_model)
            {
                synthetic.insert(
                    codex_model.to_owned(),
                    json!({
                        "name": codex_model,
                        "models": [provider.step(codex_model)]
                    }),
                );
                order.push(codex_model.to_owned());
            }
        }
    }
    let mut models = Vec::new();
    // `[[shared_quotas]]` families collected while expanding: rows whose cap
    // is one account-wide allowance bind the family instead of per-leg quota.
    let mut shared_quotas: BTreeMap<&'static str, &'static [(&'static str, u32)]> = BTreeMap::new();
    context.reset_usage();
    let mut deployment_ids = HashSet::new();
    // Dated legs evicted from undated combos, keyed by their dated canonical.
    let mut relocated: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    // Canonicals emitted with round-robin keep equal priorities after a merge.
    let mut round_robin: HashSet<String> = HashSet::new();
    for name in order {
        if dead.contains(&name) {
            if let Some(drop) = approved_drops::lookup(&name) {
                warnings.push(format!(
                    "model {name}: dropped user-approved buyer-visible interruption ({}; {})",
                    drop.approval, drop.reason
                ));
            } else {
                warnings.push(format!(
                    "model {name}: dropped dead route listed in --exclude-models"
                ));
            }
            continue;
        }
        let lookup = if synthetic.contains_key(&name) {
            &synthetic
        } else {
            &combos
        };
        let combo = &lookup[&name];
        let strategy = string(combo, "strategy");
        if !matches!(strategy, "" | "priority" | "fallback" | "round-robin") {
            warnings.push(format!(
                "combo {name}: approximated strategy {strategy} as priority"
            ));
        }
        if combo["config"].as_object().is_some_and(|c| !c.is_empty()) {
            warnings.push(format!("combo {name}: ignored combo config"));
        }
        let mut deployments = Vec::new();
        Expander {
            context: &mut context,
            combos: lookup,
            connections: &connections,
            nodes: array(&root, "providerNodes"),
            warnings: &mut warnings,
            shared_quotas: &mut shared_quotas,
            remaining_steps: 1024,
            exhausted: false,
            policy: &policy,
            dead: &dead,
            fallback_blocked: &mut fallback_blocked,
        }
        .expand(&name, &mut Vec::new(), &mut deployments);
        if let Some(provider) = codex_provider.as_ref() {
            let mut stack = vec![name.clone()];
            let mut memo = HashMap::new();
            if deployments.is_empty()
                && NATIVE_CODEX_GPT_MODELS.contains(&name.as_str())
                && combo_has_only_dropped_unofficial_steps(
                    lookup,
                    combo,
                    nodes,
                    &explicit_dead,
                    &mut stack,
                    &mut memo,
                )
            {
                let codex_combo =
                    HashMap::from([(name.clone(), json!({"models":[provider.step(&name)]}))]);
                Expander {
                    context: &mut context,
                    combos: &codex_combo,
                    connections: &connections,
                    nodes: array(&root, "providerNodes"),
                    warnings: &mut warnings,
                    shared_quotas: &mut shared_quotas,
                    remaining_steps: 16,
                    exhausted: false,
                    policy: &policy,
                    dead: &dead,
                    fallback_blocked: &mut fallback_blocked,
                }
                .expand(&name, &mut Vec::new(), &mut deployments);
            }
        }
        // Discovered DeepAI Code legs are catalog-free and expand before the
        // free-first sort, so they join the free group ahead of billed legs.
        if let Some(state) = &policy.deepai_code {
            if combos.contains_key(&name) {
                if let Some(step) = deepai_code::step(&name, state, &connections, &mut warnings) {
                    let combo = HashMap::from([(name.clone(), json!({"models":[step]}))]);
                    let mut discovered = Vec::new();
                    Expander {
                        context: &mut context,
                        combos: &combo,
                        connections: &connections,
                        nodes,
                        warnings: &mut warnings,
                        shared_quotas: &mut shared_quotas,
                        remaining_steps: 1,
                        exhausted: false,
                        policy: &policy,
                        dead: &dead,
                        fallback_blocked: &mut fallback_blocked,
                    }
                    .expand(&name, &mut Vec::new(), &mut discovered);
                    let mut added = false;
                    for deployment in discovered {
                        if deployments.iter().any(|existing| {
                            existing["base_url"] == deployment["base_url"]
                                && existing["upstream_model"] == deployment["upstream_model"]
                        }) {
                            continue;
                        }
                        deployments.push(deployment);
                        added = true;
                    }
                    if added {
                        warnings.push(format!("combo {name}: added reviewed free DeepAI Code leg"));
                    }
                }
            }
        }
        // Free and included legs go ahead of billed ones; stable sort keeps each
        // group's existing relative order. Deliberate placement passes below
        // (Morph logprobs order, XPLabs placement, secondary expansion) still
        // decide the positions of the legs they manage.
        deployments.sort_by_key(|dep| usize::from(!no_cost(string(dep, "billing"))));
        morph::order(&name, &mut deployments, &connections, nodes, &mut warnings);
        if let Some(step) = combos
            .contains_key(&name)
            .then(|| {
                xplabs::step(
                    &name,
                    strategy,
                    &deployments,
                    &connections,
                    &root,
                    &policy.xplabs_free,
                    &mut warnings,
                )
            })
            .flatten()
        {
            let mut free = Vec::new();
            let combo = HashMap::from([(name.clone(), json!({"models":[step]}))]);
            Expander {
                context: &mut context,
                combos: &combo,
                connections: &connections,
                nodes,
                warnings: &mut warnings,
                shared_quotas: &mut shared_quotas,
                remaining_steps: 1,
                exhausted: false,
                policy: &policy,
                dead: &dead,
                fallback_blocked: &mut fallback_blocked,
            }
            .expand(&name, &mut Vec::new(), &mut free);
            xplabs::place(&name, &mut deployments, free, &connections, &mut warnings);
        }
        devin::free_first(&mut deployments, &connections, policy.devin_free.as_ref());
        if policy.openrouter_replacements && combos.contains_key(&name) {
            let steps = secondary::steps(
                &name,
                strategy,
                &deployments,
                &connections,
                &root,
                &mut warnings,
            );
            if !steps.is_empty() {
                let extra = HashMap::from([(name.clone(), json!({"models":steps}))]);
                Expander {
                    context: &mut context,
                    combos: &extra,
                    connections: &connections,
                    nodes,
                    warnings: &mut warnings,
                    shared_quotas: &mut shared_quotas,
                    remaining_steps: 1024,
                    exhausted: false,
                    policy: &policy,
                    dead: &dead,
                    fallback_blocked: &mut fallback_blocked,
                }
                .expand(&name, &mut Vec::new(), &mut deployments);
            }
        }
        for deployment in &mut deployments {
            if let Some(fields) = deployment.as_object_mut() {
                fields.remove("_bridge_replacement");
            }
        }
        let mut nonchat = Vec::new();
        deployments.retain(|dep| {
            let chat = !policy::non_chat(string(dep, "upstream_model"));
            if !chat {
                nonchat.push(string(dep, "upstream_model").to_owned());
            }
            chat
        });
        for model in nonchat {
            warnings.push(format!(
                "combo {name}: dropped non-chat model {model} (no chat endpoint)"
            ));
        }
        // A leg whose upstream names a release-date snapshot cannot serve an
        // undated canonical (config validation rejects the mix). Move it to the
        // same-version dated canonical instead of dropping the supply; the
        // merge below keeps an identical leg that already lives there.
        deployments.retain(|dep| {
            let upstream = string(dep, "upstream_model");
            match snapshot_retarget(&name, upstream) {
                Some(target) => {
                    warnings.push(format!(
                        "combo {name}: moved dated leg {upstream} to canonical {target}"
                    ));
                    relocated.entry(target).or_default().push(dep.clone());
                    false
                }
                None => true,
            }
        });
        if deployments.is_empty() {
            warnings.push(format!("combo {name}: skipped: no deployments"));
            // A combo that collapsed entirely into dead references is dead
            // itself: the catch-all must not serve its name either.
            if references_dead(lookup, nodes, &name, &dead, &mut HashSet::new()) {
                dead.insert(name.clone());
            }
            continue;
        }
        for (i, dep) in deployments.iter_mut().enumerate() {
            dep["id"] = unique(&format!("{name}-{i}"), &mut deployment_ids).into();
            dep["priority"] = if strategy == "round-robin" { 0 } else { i }.into();
        }
        if strategy == "round-robin" {
            round_robin.insert(name.to_string());
        }
        models.push(json!({"name":name,"aliases":[],"deployments":deployments}));
    }
    merge_relocated(
        &mut models,
        relocated,
        &round_robin,
        &mut deployment_ids,
        &mut warnings,
    );
    // Combos that collapsed during emit can leave aliases pointing at them:
    // sweep again so those names also join the catch-all exclusion set.
    aliases.retain(|alias, target| {
        let keep = !dead.contains(alias) && !dead.contains(target);
        if !keep {
            dead.insert(alias.clone());
        }
        keep
    });
    aliases::apply_reviewed_exact_aliases(
        &root,
        &combos,
        &dead,
        &mut models,
        &mut aliases,
        &mut warnings,
    );
    aliases::apply_reviewed_gemini_aliases(
        &root,
        overlay.as_ref(),
        &dead,
        &mut models,
        &mut aliases,
        &mut warnings,
    );
    aliases::attach(&mut models, aliases, &mut warnings);
    context.report(&mut warnings);
    if let (Some(options), Some(exclusions)) = (fallback, fallback_exclusions) {
        let credential = unique("omniroute-fallback", &mut ids);
        credentials.push(
            json!({"id":credential,"kind":"api_key","provider":"openai_compat","key":options.key}),
        );
        let mut exclusions = exclusions.clone();
        exclusions.extend(dead.iter().cloned());
        exclusions.extend(fallback_blocked.iter().cloned());
        let session_excluded = exclusions.clone();
        fallback::append(
            &mut models,
            &options,
            &credential,
            &mut deployment_ids,
            exclusions,
        )?;
        fallback::ensure_session_models(
            &mut models,
            &fallback::session_names(&combos, nodes),
            &options,
            &credential,
            &mut deployment_ids,
            &session_excluded,
        )?;
    }
    if let Some(nous) = &nous {
        let credential = unique("nous", &mut ids);
        let taken: HashSet<String> = models
            .iter()
            .flat_map(|model| {
                std::iter::once(string(model, "name")).chain(
                    array(model, "aliases")
                        .iter()
                        .map(|alias| alias.as_str().unwrap_or("")),
                )
            })
            .map(str::to_owned)
            .collect();
        let mut added = nous.models(&credential, &taken, &mut deployment_ids, &mut warnings);
        added.retain(|model| !dead.contains(string(model, "name")));
        if !added.is_empty() {
            credentials.push(nous.credential(&credential));
            models.extend(added);
        }
    }
    let credential_providers: HashMap<_, _> = credentials
        .iter()
        .map(|credential| (string(credential, "id"), string(credential, "provider")))
        .collect();
    for model in &mut models {
        if let Some(deployments) = model["deployments"].as_array_mut() {
            for deployment in deployments {
                let provider = credential_providers
                    .get(string(deployment, "credential"))
                    .copied()
                    .unwrap_or_else(|| string(deployment, "provider"));
                if matches!(provider, KIND_OPENAI | KIND_OPENAI_COMPAT) {
                    if deepseek_model(string(deployment, "upstream_model")) {
                        deployment["strip_request_fields"] =
                            json!(["seed", "user", "safety_identifier", "reasoning.effort"]);
                    } else if string(deployment, "base_url")
                        .parse::<http::Uri>()
                        .is_ok_and(|url| {
                            url.host().is_some_and(|host| {
                                host.eq_ignore_ascii_case("generativelanguage.googleapis.com")
                            })
                        })
                    {
                        deployment["strip_request_fields"] = json!(["seed", "user"]);
                    }
                } else if provider == KIND_ANTHROPIC
                    && anthropic_rejects_sampling(string(deployment, "upstream_model"))
                {
                    deployment["strip_request_fields"] = json!(["temperature", "top_p"]);
                }
            }
        }
    }
    dedupe_deployments(&mut models, &mut deployment_ids, &mut warnings);
    let deployment_count: usize = models
        .iter()
        .map(|model| array(model, "deployments").len())
        .sum();
    if models.is_empty() && trusted.is_none() && overlay.is_none() {
        return Err(no_importable_models_error(&warnings));
    }
    let mut client_keys = Vec::new();
    let mut owner_client_keys = Vec::new();
    let mut key_policies = Vec::new();
    for (i, key) in array(&root, "apiKeys").iter().enumerate() {
        if key["isActive"] == false || !valid_secret(key["key"].as_str().unwrap_or("")) {
            warnings.push(format!(
                "client key {i}: skipped inactive, missing, encrypted or invalid key"
            ));
            continue;
        }
        let policy = if unrestricted_client_key(key) {
            None
        } else {
            match portable_key_policy(key) {
                Some(policy) => Some(policy),
                None => {
                    warnings.push(format!("client key {i}: skipped restricted or malformed per-key access policy; llmux keys grant unrestricted access"));
                    continue;
                }
            }
        };
        let policy = if let Some((mut models, blocked, dropped)) = policy {
            let removed: Vec<_> = models
                .iter()
                .filter(|model| approved_drops::lookup(model).is_some())
                .cloned()
                .collect();
            if !removed.is_empty() {
                models.retain(|model| approved_drops::lookup(model).is_none());
                warnings.push(format!(
                    "client key {i}: removed user-approved interrupted spellings {} from the restricted model allow list",
                    removed.join(", ")
                ));
            }
            if models.is_empty() {
                warnings.push(format!(
                    "client key {i}: skipped restricted key because user-approved interruptions left no allowed models"
                ));
                continue;
            }
            Some((models, blocked, dropped))
        } else {
            None
        };
        let id = unique(&format!("client-{i}"), &mut ids);
        let key_ref = write_secret(&dir, &id, key["key"].as_str().unwrap())?;
        if let Some((models, blocked, dropped)) = policy {
            key_policies.push(json!({"key": key_ref, "models": models, "blocked": blocked}));
            let mut warning =
                format!("client key {i}: restricted model lists ported to server.key_policies");
            if !dropped.is_empty() {
                warning.push_str(&format!(
                    "; dropped OmniRoute-internal fields {}",
                    dropped.join(", ")
                ));
            }
            warnings.push(warning);
        } else {
            owner_client_keys.push(key_ref.clone());
        }
        client_keys.push(key_ref);
    }
    let client_count = client_keys.len();
    if client_keys.is_empty() {
        client_keys.push("env:LLMUX_CLIENT_KEY".into());
        owner_client_keys.push("env:LLMUX_CLIENT_KEY".into());
        warnings.push(
            "no active client keys; set LLMUX_CLIENT_KEY before starting llmux-server".into(),
        );
    }
    let owner_oauth: HashSet<String> = credentials
        .iter()
        .filter(|credential| {
            string(credential, "kind") == "oauth"
                && string(credential, "provider") == KIND_OPENAI_RESPONSES
        })
        .map(|credential| string(credential, "id").to_owned())
        .collect();
    if !owner_oauth.is_empty() {
        if owner_client_keys.is_empty() {
            let mut stripped_codex = false;
            for model in &mut models {
                if let Some(deployments) =
                    model.get_mut("deployments").and_then(Value::as_array_mut)
                {
                    let before = deployments.len();
                    deployments.retain(|deployment| {
                        !owner_oauth.contains(string(deployment, "credential"))
                    });
                    if deployments.len() != before {
                        stripped_codex = true;
                    }
                }
            }
            models.retain(|model| !array(model, "deployments").is_empty());
            if stripped_codex {
                warnings.push(
                    "dropped Codex OAuth deployments because no unrestricted owner gateway key was imported; Codex is personal-account only and cannot be exposed to restricted buyer keys".into(),
                );
            }
        } else {
            for model in &mut models {
                if array(model, "deployments")
                    .iter()
                    .any(|deployment| owner_oauth.contains(string(deployment, "credential")))
                {
                    model["allowed_keys"] = json!(owner_client_keys);
                }
            }
        }
    }
    let mut config = json!({"server":{"listen":options.listen.unwrap_or("127.0.0.1:8080"),"client_keys":client_keys},"credentials":credentials,"models":models});
    if !shared_quotas.is_empty() {
        config["shared_quotas"] = shared_quotas
            .into_iter()
            .map(|(name, quota)| {
                let mut row = json!({"name": name});
                for &(field, value) in quota {
                    row[field] = value.into();
                }
                row
            })
            .collect();
    }
    if !key_policies.is_empty() {
        config["server"]["key_policies"] = json!(key_policies);
    }
    if let Some(overlay) = overlay {
        // An overlay [server].listen is a site choice when no --listen was
        // passed, but it must never silently override the deployed address a
        // scheduled re-import was told to keep.
        if let (Some(expected), Some(actual)) =
            (options.listen, overlay["server"]["listen"].as_str())
        {
            if actual != expected {
                return Err(format!(
                    "site overlay listen {actual} conflicts with --listen {expected}"
                ));
            }
        }
        merge_overlay(&mut config, overlay)?;
    }
    // Every assembled model source obeys the same approved-upstream cleanup;
    // overlay-only filtering leaves catalog additions able to revive drops.
    if !dead.is_empty() {
        if let Some(list) = config["models"].as_array_mut() {
            let mut collapsed = Vec::new();
            for model in list.iter_mut() {
                let model_name = string(model, "name").to_owned();
                let alias_names: Vec<_> = array(model, "aliases")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let mut dropped = Vec::new();
                if let Some(deployments) =
                    model.get_mut("deployments").and_then(Value::as_array_mut)
                {
                    deployments.retain(|deployment| {
                        let upstream = string(deployment, "upstream_model");
                        let native_codex_luna = codex_provider.is_some()
                            && upstream == "gpt-5.6-luna"
                            && owner_oauth.contains(string(deployment, "credential"));
                        let keep = native_codex_luna || approved_drops::lookup(upstream).is_none();
                        if !keep {
                            dropped.push(upstream.to_owned());
                        }
                        keep
                    });
                    if !dropped.is_empty() {
                        warnings.push(format!(
                            "model {model_name}: dropped interrupted upstream deployment(s) {}",
                            dropped.join(", ")
                        ));
                        if deployments.is_empty() {
                            collapsed.push(model_name);
                            collapsed.extend(alias_names);
                        }
                    }
                }
            }
            for spelling in collapsed {
                if !spelling.is_empty() {
                    dead.insert(spelling);
                }
            }
            list.retain(|model| !dead.contains(model["name"].as_str().unwrap_or("")));
            for model in list.iter_mut() {
                if let Some(aliases) = model.get_mut("aliases").and_then(Value::as_array_mut) {
                    aliases.retain(|alias| !dead.contains(alias.as_str().unwrap_or("")));
                }
                if model["name"].as_str() == Some("*") {
                    if model.get("exclude").is_none() {
                        if let Some(object) = model.as_object_mut() {
                            object.insert("exclude".to_owned(), json!([]));
                        }
                    }
                    if let Some(exclude) = model.get_mut("exclude").and_then(Value::as_array_mut) {
                        for name in &dead {
                            if !exclude.iter().any(|e| e.as_str() == Some(name)) {
                                exclude.push(json!(name));
                            }
                        }
                    }
                }
            }
        }
    }
    // Parked legs leave before the trusted-config restore. What an operator or
    // the sweep declared dead, before a parked name joins the set: a parked
    // name is not dead supply, and its unparked routes must still come back.
    let mut emptied = drop_parked_legs(&mut config, &parked, &mut warnings)?;
    let declared = dead.clone();
    for name in &emptied {
        dead.insert(name.clone());
    }
    // A pair the site declared with no request row anywhere is the name's
    // only statement, so its row joins the result -- but only after the
    // trusted restore has had its say: `merge_routes` aborts on a row it finds
    // without a deployments array, and it is the stage that states the served
    // copy's row (aliases and capabilities included) when it has a route to
    // restore. The settle below decides finally whether the row stays: a pair
    // the later stages left unserving explains no name, and the added row
    // leaves with it.
    let mut added_shells: Vec<String> = Vec::new();
    if let Some(trusted) = &trusted {
        // The restore is told only the declared removals: parking empties a
        // row, it does not retire the name. A parked route is left out by the
        // parked list it is passed, so telling the restore the parked names
        // too once skipped the unparked trusted route of a row parking
        // emptied, and the settle below had to drop the pair-opened name.
        regen_guard::restore_free_routes(
            &mut config,
            trusted,
            &declared,
            &parked,
            &retired,
            &mut warnings,
        )?;
    }
    emptied.extend(drop_unserving_parts(&mut config, &mut warnings));
    // The restore or the identity cleanup may leave a pair unserving that
    // could not be judged before it, or make another one served after the
    // supply leg came back: ask the opening question again on the result.
    materialize_pair_opened_shells(
        &mut config,
        trusted.as_ref(),
        &declared,
        &mut dead,
        &mut added_shells,
        &mut warnings,
    )?;
    // The legless rows are decided once here, after every stage that can take
    // a leg: the pair that opened a name before the identity cleanup may have
    // lost the supply leg it named, so a shell kept at that moment is an
    // orphan the loader refuses. The row stays only while its pair opens it
    // now; every other row leaves by the ordinary removal path.
    settle_pair_opened_shells(
        &mut config,
        &mut emptied,
        &mut dead,
        &declared,
        &added_shells,
        &mut warnings,
    );
    if !emptied.is_empty() {
        // A model without a leg fails validation; the same cleanup that
        // handles user-approved drops removes it everywhere. Its aliases
        // leave with it, so the catch-all cannot serve them either.
        if let Some(models) = config["models"].as_array_mut() {
            models.retain(|model| {
                if emptied.contains(&string(model, "name").to_owned()) {
                    for alias in array(model, "aliases") {
                        if let Some(alias) = alias.as_str() {
                            dead.insert(alias.to_owned());
                        }
                    }
                    false
                } else {
                    true
                }
            });
        }
        for spelling in &emptied {
            dead.insert(spelling.clone());
        }
        if let Some(models) = config["models"].as_array_mut() {
            for model in models.iter_mut() {
                if let Some(aliases) = model.get_mut("aliases").and_then(Value::as_array_mut) {
                    aliases.retain(|alias| !dead.contains(alias.as_str().unwrap_or("")));
                }
                if model["name"].as_str() == Some("*") {
                    if model.get("exclude").is_none() {
                        if let Some(object) = model.as_object_mut() {
                            object.insert("exclude".to_owned(), json!([]));
                        }
                    }
                    if let Some(exclude) = model.get_mut("exclude").and_then(Value::as_array_mut) {
                        for name in &dead {
                            if !exclude.iter().any(|e| e.as_str() == Some(name)) {
                                exclude.push(json!(name));
                            }
                        }
                    }
                }
            }
        }
    }
    // A pair naming a model that just left goes with it. Always: a pair that
    // opens a name the result dropped (rather than kept as a shell) fails
    // validation, and this pass is what leaves it out. It runs even when
    // nothing was emptied, because a kept shell is not a removal.
    drop_unserving_upgrades(&mut config, &mut warnings);
    if config["models"]
        .as_array()
        .is_none_or(|models| models.is_empty())
    {
        return Err(no_importable_models_error(&warnings));
    }
    validation::validate(&config, &dir)?;
    if let Some(path) = options.canonical_map {
        write_canonical_map(path, &config, &dropped_suffixed, &dead)?;
    }
    let value = config_to_toml(&config)?;
    let content = toml::to_string_pretty(&value).map_err(|_| "could not encode configuration")?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .map_err(|_| "could not create output configuration")?;
    file.write_all(content.as_bytes())
        .map_err(|_| "could not write output configuration")?;
    Ok(ImportReport {
        warnings,
        models: models.len(),
        deployments: deployment_count,
        credentials: credentials.len(),
        client_keys: client_count,
    })
}

/// `canonical-map.json`: every spelling that resolves to each emitted model
/// name. Each value leads with the name itself, then the spellings resolving
/// to it; spellings the suffix rule kept distinct (effort/`-fast`/`-no-think`)
/// get their own entry — a request for one reaches the catch-all, which
/// forwards the literal id to the real suffixed upstream.
/// `clusters` counts merged groups (a name plus at least one other spelling);
/// `entries_before`/`entries_after` are spelling rows in vs canonical names out.
fn write_canonical_map(
    path: &Path,
    config: &Value,
    dropped_suffixed: &[String],
    dead: &HashSet<String>,
) -> Result<(), String> {
    let mut map = serde_json::Map::new();
    for model in array(config, "models") {
        let name = string(model, "name");
        let spellings = std::iter::once(json!(name))
            .chain(array(model, "aliases").iter().cloned())
            .collect();
        map.insert(name.to_owned(), Value::Array(spellings));
    }
    for name in dropped_suffixed {
        if dead.contains(name) {
            continue;
        }
        map.entry(name.clone()).or_insert_with(|| json!([name]));
    }
    let spellings: usize = map
        .values()
        .map(|names| names.as_array().map_or(0, Vec::len))
        .sum();
    let drop_decisions: Vec<_> = approved_drops::USER_APPROVED_DROPS
        .iter()
        .map(|drop| {
            json!({
                "spelling": drop.spelling,
                "action": "drop",
                "decision_source": "user-approved",
                "approval": drop.approval,
                "reason": drop.reason,
            })
        })
        .collect();
    let doc = json!({
        "clusters": map
            .values()
            .filter(|names| names.as_array().is_some_and(|names| names.len() > 1))
            .count(),
        "entries_before": spellings,
        "entries_after": map.len(),
        "map": Value::Object(map),
        "drop_decisions": drop_decisions,
    });
    std::fs::write(
        path,
        serde_json::to_string_pretty(&doc).map_err(|_| "could not encode canonical map")?,
    )
    .map_err(|_| format!("could not write canonical map {}", path.display()))
}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    fn run(models: &mut [Value]) -> Vec<String> {
        let mut ids = models
            .iter()
            .flat_map(|model| array(model, "deployments").iter())
            .map(|dep| string(dep, "id").to_owned())
            .collect();
        let mut warnings = Vec::new();
        dedupe_deployments(models, &mut ids, &mut warnings);
        warnings
    }

    #[test]
    fn headers_and_strip_fields_keep_otherwise_identical_legs() {
        let mut models = vec![json!({
            "name": "m",
            "deployments": [
                {"id":"m-0","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":0,"headers":{"x-a":"1"}},
                {"id":"m-1","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":1,"headers":{"x-a":"2"}},
                {"id":"m-2","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":2,"strip_request_fields":["seed"]},
                {"id":"m-3","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":3},
                {"id":"m-4","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":4,"headers":{"x-a":"1"}},
                {"id":"m-5","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":5,"headers":{}}
            ]
        })];
        let warnings = run(&mut models);
        let deps = models[0]["deployments"].as_array().unwrap();
        assert_eq!(deps.len(), 4);
        assert_eq!(
            deps.iter().map(|dep| string(dep, "id")).collect::<Vec<_>>(),
            vec!["m-0", "m-1", "m-2", "m-3"]
        );
        assert_eq!(warnings, vec!["m: dropped 2 duplicate deployments"]);
    }

    #[test]
    fn free_and_billed_variants_on_one_route_both_survive_dedupe() {
        // A model-scoped --free-providers entry marks one leg free while a
        // sibling on the same credential+host+model stays billed: billing,
        // shared_quota, and expires_at are routing behavior, not decoration —
        // identical rows here would silently drop the billed leg.
        let mut models = vec![json!({
            "name": "m",
            "deployments": [
                {"id":"m-0","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":0,"billing":"free","shared_quota":"sambanova-free"},
                {"id":"m-1","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":1,"billing":"billed"},
                {"id":"m-2","credential":"c","upstream_model":"u","base_url":"https://example.com/v1","priority":2,"billing":"free","shared_quota":"sambanova-free","expires_at":"2026-12-16T23:59:59Z"}
            ]
        })];
        let warnings = run(&mut models);
        let deps = models[0]["deployments"].as_array().unwrap();
        assert_eq!(
            deps.iter().map(|dep| string(dep, "id")).collect::<Vec<_>>(),
            vec!["m-0", "m-1", "m-2"]
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn duplicate_fallback_is_dropped_and_its_id_is_not_reused() {
        let mut models = vec![json!({
            "name": "m",
            "deployments": [
                {"id":"m-0","credential":"native","upstream_model":"u","base_url":"https://up.example/v1","priority":0},
                {"id":"m-2","credential":"native","upstream_model":"u","base_url":"https://up.example/v1","priority":2},
                {"id":"omniroute-fallback-m","credential":"omniroute-fallback","upstream_model":"m","base_url":"http://127.0.0.1:20128/v1","priority":3,"fallback":true},
                {"id":"omniroute-fallback-m-2","credential":"omniroute-fallback","upstream_model":"m","base_url":"http://127.0.0.1:20128/v1","priority":4,"fallback":true}
            ]
        })];
        let warnings = run(&mut models);
        let deps = models[0]["deployments"].as_array().unwrap();
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0]["id"], "m-0");
        assert_eq!(deps[0]["priority"], 0);
        assert_eq!(deps[1]["id"], "omniroute-fallback-m");
        assert_eq!(deps[1]["priority"], 1);
        assert_eq!(warnings, vec!["m: dropped 2 duplicate deployments"]);
    }

    #[test]
    fn routing_fields_and_unreadable_header_files_stay_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        std::fs::write(&left, "same-bytes").unwrap();
        std::fs::write(&right, "same-bytes").unwrap();
        let missing_a = dir.path().join("missing-a");
        let missing_b = dir.path().join("missing-b");
        let mut models = vec![json!({
            "name": "m",
            "deployments": [
                {"id":"m-0","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":0,"max_context":8192,"headers":{"x-a": format!("file:{}", left.display())}},
                {"id":"m-1","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":1,"max_context":8192,"headers":{"x-a": format!("file:{}", right.display())}},
                {"id":"m-2","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":2,"max_context":32768},
                {"id":"m-3","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":3,"quota":{"rpm":1}},
                {"id":"m-4","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":4,"quota":{"rpm":2}},
                {"id":"m-5","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":5,"timeout_ms":1000},
                {"id":"m-6","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":6,"timeout_ms":2000},
                {"id":"m-7","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":7,"headers":{"x-a": format!("file:{}", missing_a.display())}},
                {"id":"m-8","credential":"","upstream_model":"u","base_url":"https://example.com/v1","priority":8,"headers":{"x-a": format!("file:{}", missing_b.display())}}
            ]
        })];
        let warnings = run(&mut models);
        let deps = models[0]["deployments"].as_array().unwrap();
        assert_eq!(deps.len(), 8);
        assert!(deps.iter().any(|dep| dep["max_context"] == 8192));
        assert!(deps.iter().any(|dep| dep["max_context"] == 32768));
        assert!(deps.iter().any(|dep| dep["quota"]["rpm"] == 1));
        assert!(deps.iter().any(|dep| dep["quota"]["rpm"] == 2));
        assert!(deps.iter().any(|dep| dep["timeout_ms"] == 1000));
        assert!(deps.iter().any(|dep| dep["timeout_ms"] == 2000));
        let unread: Vec<_> = deps
            .iter()
            .filter_map(|dep| dep["headers"]["x-a"].as_str())
            .filter(|value| value.contains("missing-"))
            .collect();
        assert_eq!(unread.len(), 2);
        assert_ne!(unread[0], unread[1]);
        assert_eq!(warnings, vec!["m: dropped 1 duplicate deployment"]);
    }
}
