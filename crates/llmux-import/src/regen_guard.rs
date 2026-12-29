use crate::{approved_drops, overlay_value};
use llmux_config::{
    parked_legs::ParkedLegs, retire_credentials::RetireCredentials, ConfigInventory,
};
use llmux_types::Billing;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::SystemTime,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub(super) struct TrustedConfig {
    raw: Value,
    inventory: ConfigInventory,
}

/// The trusted copy's row for `name`, for the importer to state the row the
/// served copy carried when the export and the overlay both leave it out. The
/// row's legs are not what the caller wants -- regeneration decides those --
/// but its aliases, capabilities and key restrictions are the settings the
/// loader and the pair validation read, and a row synthesized from the name
/// alone would silently take the loader's defaults instead.
pub(super) fn model_row<'a>(trusted: &'a TrustedConfig, name: &str) -> Option<&'a Value> {
    trusted.raw["models"]
        .as_array()?
        .iter()
        .find(|model| model["name"].as_str() == Some(name))
}

pub(super) fn load(
    path: &Path,
    validation_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<TrustedConfig>, String> {
    let text = fs::read_to_string(path).map_err(|error| {
        format!(
            "could not read --trusted-config {}: {error}",
            path.display()
        )
    })?;
    let mut document = toml::from_str::<toml::Value>(&text)
        .map_err(|_| "--trusted-config must be valid TOML".to_owned())?;
    let had_models = document
        .get("models")
        .and_then(toml::Value::as_array)
        .is_some_and(|models| !models.is_empty());
    strip_identity_conflicts(&mut document, warnings)?;
    if had_models
        && document
            .get("models")
            .and_then(toml::Value::as_array)
            .is_none_or(|models| models.is_empty())
    {
        warnings.push(format!(
            "--trusted-config {}: no model survives the identity guard; regenerating without trusted history",
            path.display()
        ));
        return Ok(None);
    }
    let sanitized =
        toml::to_string(&document).map_err(|_| "--trusted-config must be valid TOML".to_owned())?;
    let inventory = ConfigInventory::parse(&sanitized).map_err(|error| {
        format!(
            "--trusted-config {} failed llmux config validation: {error}",
            path.display()
        )
    })?;
    let raw = overlay_value(document)?;
    crate::validation::validate(&raw, validation_dir).map_err(|error| {
        format!(
            "--trusted-config {} failed runtime validation: {error}",
            path.display()
        )
    })?;
    Ok(Some(TrustedConfig { raw, inventory }))
}

/// The provider a trusted deployment actually runs under, whether declared on
/// the leg or inherited from its credential.
fn deployment_provider<'a>(
    deployment: &'a toml::value::Table,
    credential_providers: &'a HashMap<String, String>,
) -> Option<&'a str> {
    if let Some(provider) = deployment.get("provider").and_then(toml::Value::as_str) {
        return Some(provider);
    }
    let id = deployment.get("credential").and_then(toml::Value::as_str)?;
    credential_providers.get(id).map(String::as_str)
}

/// A target the current host rules refuse can never serve a request, so a
/// legacy leg naming one must go rather than abort the whole regeneration.
fn unusable_target(
    deployment: &toml::value::Table,
    credential_providers: &HashMap<String, String>,
) -> Option<&'static str> {
    let provider = deployment_provider(deployment, credential_providers)?;
    let base_url = deployment.get("base_url").and_then(toml::Value::as_str)?;
    llmux_config::deployment_target_refusal(provider, base_url)
}

/// A trusted config is the previous output: regeneration must not fail because
/// that history still carries a leg the identity guard or the current host
/// rules reject, and it must not restore the leg either. Drop such
/// deployments (and a model left with none) before any validation or restore
/// path sees them.
fn strip_identity_conflicts(
    document: &mut toml::Value,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let credential_providers: HashMap<String, String> = document
        .get("credentials")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|credential| {
            let fields = credential.as_table()?;
            let id = fields.get("id")?.as_str()?.to_owned();
            let provider = fields.get("provider")?.as_str()?.to_owned();
            Some((id, provider))
        })
        .collect();
    let Some(toml::Value::Array(models)) = document.get_mut("models") else {
        return Err("trusted config needs a [[models]] entry".to_owned());
    };
    let mut removed: HashSet<String> = HashSet::new();
    let mut restricted_dropped: Vec<String> = Vec::new();
    models.retain_mut(|model| {
        let toml::Value::Table(fields) = model else {
            return true;
        };
        let name = fields
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let Some(toml::Value::Array(deployments)) = fields.get_mut("deployments") else {
            return true;
        };
        let had_deployments = !deployments.is_empty();
        deployments.retain(|deployment| {
            let toml::Value::Table(deployment) = deployment else {
                return true;
            };
            let upstream = deployment
                .get("upstream_model")
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            let conflict = llmux_config::model_identity_conflict(&name, upstream);
            if let Some(conflict) = conflict {
                if let Some(id) = deployment.get("id").and_then(toml::Value::as_str) {
                    removed.insert(id.to_owned());
                }
                warnings.push(format!(
                    "trusted model {name}: dropped upstream {upstream} ({})",
                    conflict.reason()
                ));
            }
            if conflict.is_some() {
                return false;
            }
            let Some(refusal) = unusable_target(deployment, &credential_providers) else {
                return true;
            };
            if let Some(id) = deployment.get("id").and_then(toml::Value::as_str) {
                removed.insert(id.to_owned());
            }
            warnings.push(format!(
                "trusted model {name}: dropped upstream {upstream} ({refusal})"
            ));
            false
        });
        if deployments.is_empty() && had_deployments {
            // Dropping a restricted model would silently widen who may call
            // that name if the overlay or export rebuilds it: refuse instead.
            let restricted = fields
                .get("allowed_keys")
                .and_then(toml::Value::as_array)
                .is_some_and(|keys| !keys.is_empty());
            if restricted {
                restricted_dropped.push(name);
                return true;
            }
            warnings.push(format!(
                "trusted model {name}: dropped after removing every upstream that names another model version"
            ));
            return false;
        }
        true
    });
    if let Some(name) = restricted_dropped.first() {
        return Err(format!(
            "trusted model {name}: every upstream names another model version and the model restricts allowed_keys; remove it explicitly before regenerating"
        ));
    }
    if !removed.is_empty() {
        prune_guard_deployments(document, &removed, warnings);
    }
    Ok(())
}

/// A budget guard parks extra deployments by id. Removing one of those legs
/// leaves a dangling id that fails validation, so drop exactly those references
/// from the trusted copy and keep every other guard entry.
fn prune_guard_deployments(
    document: &mut toml::Value,
    removed: &HashSet<String>,
    warnings: &mut Vec<String>,
) {
    let Some(toml::Value::Array(guards)) = document.get_mut("budget_guards") else {
        return;
    };
    for guard in guards {
        let toml::Value::Table(fields) = guard else {
            continue;
        };
        let Some(toml::Value::Array(deployments)) = fields.get_mut("deployments") else {
            continue;
        };
        let before = deployments.len();
        deployments.retain(|deployment| deployment.as_str().is_none_or(|id| !removed.contains(id)));
        if deployments.len() != before {
            warnings.push(format!(
                "trusted budget guard: dropped {} removed deployment reference(s)",
                before - deployments.len()
            ));
        }
    }
}

fn normalized_leaf(id: &str) -> String {
    let leaf = id.rsplit('/').next().unwrap_or(id);
    let leaf = leaf.split_once(':').map_or(leaf, |(base, _)| base);
    let mut out = String::new();
    let mut separated = true;
    for c in leaf.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            separated = false;
        } else if !separated {
            out.push('-');
            separated = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn same_version(upstream: &str, names: &[String]) -> bool {
    let upstream = normalized_leaf(upstream);
    !upstream.is_empty() && names.iter().any(|name| normalized_leaf(name) == upstream)
}

fn credential_rows(value: &Value) -> HashMap<&str, &Value> {
    value["credentials"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
        .collect()
}

fn direct_anthropic_host(base_url: &str) -> bool {
    let Ok(uri) = base_url.parse::<http::Uri>() else {
        return false;
    };
    uri.host().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("api.anthropic.com")
    })
}

fn forbidden_resurrection(provider: &str, base_url: &str) -> bool {
    matches!(provider, "anthropic" | "antigravity")
        || direct_anthropic_host(base_url)
        || crate::upstream::openrouter_url(base_url)
}

fn unexpired(stamp: Option<&str>, now: SystemTime) -> bool {
    let Some(stamp) = stamp else {
        return true;
    };
    let Ok(expires) = OffsetDateTime::parse(stamp, &Rfc3339) else {
        return false;
    };
    let now = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    expires.unix_timestamp() > now
}

/// A leg stops serving at the earlier of `expires_at` and `free_until`,
/// as the runtime and the deploy inventory guard read it
/// (`DeploymentInventory::effective_expiry`).
fn route_expired(deployment: &Value, now: SystemTime) -> bool {
    ["expires_at", "free_until"]
        .iter()
        .any(|field| !unexpired(deployment[*field].as_str(), now))
}

fn raw_free_eligible(
    deployment: &Value,
    credentials: &HashMap<&str, &Value>,
    now: SystemTime,
) -> bool {
    if deployment["billing"].as_str() != Some("free")
        || deployment["fallback"].as_bool() == Some(true)
        || route_expired(deployment, now)
    {
        return false;
    }
    match deployment["credential"].as_str() {
        Some(id) => credentials
            .get(id)
            .is_some_and(|credential| credential["disabled"].as_bool() != Some(true)),
        None => deployment["provider"].as_str().is_some(),
    }
}

/// `fallback` is `#[serde(default)]` on `RawDeployment`, so a row that omits the
/// field runs as `false`. Comparing the raw JSON reads an omitted field as no
/// value, which makes one supply look like two; the value that decides at
/// runtime is the effective one.
fn fallback_of(deployment: &Value) -> bool {
    deployment["fallback"].as_bool().unwrap_or(false)
}

fn deployment_identity_matches(current: &Value, trusted: &Value) -> bool {
    ["upstream_model", "credential", "base_url", "billing"]
        .iter()
        .all(|field| current[*field] == trusted[*field])
        && fallback_of(current) == fallback_of(trusted)
}

/// The supply a route states: upstream model, credential, address and effective
/// fallback. The class (`billing`) is left out because a declared site rule
/// owns it: a row regeneration demoted is still the same leg, while another
/// credential or address under the same id is another leg wearing the served id.
fn deployment_supply_matches(current: &Value, trusted: &Value) -> bool {
    ["upstream_model", "credential", "base_url"]
        .iter()
        .all(|field| current[*field] == trusted[*field])
        && fallback_of(current) == fallback_of(trusted)
}

/// The value a row states for a header name, matched without case.
fn stated_header<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    row["headers"]
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// The same variant of a supply: the class both rows state and the headers the
/// copy states with another value. One credential may serve a billed and a free
/// lane with one upstream and address, and two free lanes may differ only by
/// headers, which `deployment_identity` tells apart, so a supply match alone
/// does not name the carried leg. A row that states no class is not yet another
/// variant, because a declared site rule may own the class after the patch; a
/// header the row does not state at all is not a difference either, because the
/// carried repair completes it.
fn deployment_variant_matches(current: &Value, trusted: &Value) -> bool {
    if let (Some(current), Some(trusted)) = (
        current.get("billing").and_then(Value::as_str),
        trusted.get("billing").and_then(Value::as_str),
    ) {
        if current != trusted {
            return false;
        }
    }
    !trusted["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(name, value)| stated_header(current, name).is_some_and(|stated| stated != value))
}

/// Two rows that state the same leg apart from where regeneration placed it: an
/// ambiguity between these is no ambiguity at all.
fn same_placement(left: &Value, right: &Value) -> bool {
    let mut stripped: [Value; 2] = [left.clone(), right.clone()];
    for row in &mut stripped {
        if let Some(object) = row.as_object_mut() {
            object.remove("id");
            object.remove("priority");
        }
    }
    stripped[0] == stripped[1]
}

/// An elapsed free window is the site's declared expiry only when the row that
/// states it is the served leg. Regeneration numbers ids by position, so a route
/// that left the export can leave its id to another supply; the stranger's
/// elapsed window says nothing about the served route it displaced.
fn served_leg_holds_the_expiry(config: &Value, route: &Value) -> bool {
    route["id"]
        .as_str()
        .and_then(|id| final_route_row(config, id))
        .is_some_and(|current| deployment_supply_matches(current, route))
}

/// The candidate leg that still carries this trusted route: the same upstream
/// model, credential and address under that model. An id is not enough — a leg
/// that left the export can leave its id to another supply, and one credential
/// can serve a billed and a free lane with one upstream and address — so the
/// row itself is returned: its caller repairs and judges that supply under the
/// id regeneration wrote, not under the id the served copy states.
///
/// The variant decides *which* supply match is the leg, never whether the leg is
/// judged: a leg whose class or header the candidate states differently is still
/// the same supply, and skipping it would turn a header regression into the
/// retirement tolerance the verify stage exists to withhold. So a supply match
/// whose variant also matches is preferred, the served id breaks a tie among
/// those, and only an ambiguity between whole rows leaves the route unrepaired.
fn route_carried<'a>(
    config: &'a Value,
    model: &str,
    route: &Value,
    warnings: &mut Vec<String>,
) -> Option<&'a Value> {
    let supply: Vec<&Value> = config["models"]
        .as_array()?
        .iter()
        .filter(|model_row| model_row["name"].as_str() == Some(model))
        .flat_map(|model_row| model_row["deployments"].as_array().into_iter().flatten())
        .filter(|deployment| deployment_supply_matches(deployment, route))
        .collect();
    let variant: Vec<&Value> = supply
        .iter()
        .copied()
        .filter(|deployment| deployment_variant_matches(deployment, route))
        .collect();
    let matches = if variant.is_empty() {
        &supply
    } else {
        &variant
    };
    let served_id = route["id"].as_str();
    if let Some(served) = matches
        .iter()
        .copied()
        .find(|deployment| served_id.is_some_and(|id| deployment["id"].as_str() == Some(id)))
    {
        return Some(served);
    }
    let first = matches.first().copied()?;
    if matches.len() == 1 || matches.iter().all(|other| same_placement(first, other)) {
        return Some(first);
    }
    // Two lanes the rows cannot tell apart are not one leg: repairing one of them
    // would state this route's headers on a lane that may be another's.
    warnings.push(format!(
        "trusted free route {} on model {model}: {} carried legs could be it; left unrepaired instead of repairing one of them",
        served_id.unwrap_or_default(),
        matches.len()
    ));
    None
}

fn credential_stopped(config: &Value, deployment: &Value) -> bool {
    let Some(id) = deployment["credential"].as_str() else {
        return false;
    };
    credential_rows(config)
        .get(id)
        .is_some_and(|credential| credential["disabled"].as_bool() == Some(true))
}

/// A route the parked list names: the site took it out of regeneration on
/// purpose, so a missing one is not a route regeneration lost. The list is
/// keyed by the supply (model, credential, upstream model), because the ids
/// regeneration writes are per-run positions.
fn parked_route(
    parked: &ParkedLegs,
    model: &str,
    route: &Value,
    siblings: usize,
) -> Result<bool, String> {
    let upstream = route["upstream_model"].as_str().unwrap_or("");
    Ok(parked
        .resolve(model, route["credential"].as_str(), upstream, siblings)?
        .is_some())
}

fn deployment_expired_in_final(config: &Value, route: &Value, now: SystemTime) -> bool {
    let Some(id) = route["id"].as_str() else {
        return false;
    };
    config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .filter(|deployment| deployment["id"].as_str() == Some(id))
        .any(|deployment| route_expired(deployment, now))
}

fn final_provider<'a>(config: &'a Value, deployment: &'a Value) -> Option<&'a str> {
    if let Some(id) = deployment["credential"].as_str() {
        credential_rows(config)
            .get(id)
            .and_then(|credential| credential["provider"].as_str())
    } else {
        deployment["provider"].as_str()
    }
}

fn final_free_route_eligible(config: &Value, deployment: &Value, now: SystemTime) -> bool {
    let credentials = credential_rows(config);
    raw_free_eligible(deployment, &credentials, now)
        && !forbidden_resurrection(
            final_provider(config, deployment).unwrap_or_default(),
            deployment["base_url"].as_str().unwrap_or_default(),
        )
}

fn copy_missing_shared_quotas(
    config: &mut Value,
    trusted: &TrustedConfig,
    routes: &[Value],
) -> Result<(), String> {
    let needed: HashSet<&str> = routes
        .iter()
        .filter_map(|route| route["shared_quota"].as_str())
        .collect();
    if needed.is_empty() {
        return Ok(());
    }
    // A free route binds either a request-limit quota or, through the same
    // `shared_quota` field, a credit pool. Each definition must be copied
    // into its own array, or the restored config names a binding nothing
    // defines.
    let generated_in = |array: &str| -> HashSet<&str> {
        config[array]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["name"].as_str())
            .collect()
    };
    let mut generated_quotas = generated_in("shared_quotas");
    let mut generated_pools = generated_in("credit_pools");
    let mut missing_quotas: Vec<Value> = Vec::new();
    let mut missing_pools: Vec<Value> = Vec::new();
    for name in &needed {
        if generated_quotas.contains(name) || generated_pools.contains(name) {
            continue;
        }
        let (found, from_pools) = [("shared_quotas", false), ("credit_pools", true)]
            .into_iter()
            .find_map(|(array, pools)| {
                trusted.raw[array]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|row| row["name"].as_str() == Some(*name))
                    .map(|row| (row.clone(), pools))
            })
            .ok_or_else(|| {
                "trusted free route references a shared quota missing from trusted config"
                    .to_owned()
            })?;
        if from_pools {
            missing_pools.push(found);
            generated_pools.insert(name);
        } else {
            missing_quotas.push(found);
            generated_quotas.insert(name);
        }
    }
    for (array, missing) in [
        ("shared_quotas", missing_quotas),
        ("credit_pools", missing_pools),
    ] {
        if missing.is_empty() {
            continue;
        }
        if !config.get(array).is_some_and(Value::is_array) {
            config[array] = Value::Array(Vec::new());
        }
        let rows = config[array].as_array_mut().unwrap();
        let mut existing: HashSet<String> = rows
            .iter()
            .filter_map(|row| row["name"].as_str().map(str::to_owned))
            .collect();
        for row in missing {
            let name = row["name"].as_str().unwrap_or_default().to_owned();
            if existing.insert(name) {
                rows.push(row);
            }
        }
    }
    Ok(())
}

fn merge_aliases(model: &mut Value, aliases: &[String]) {
    if aliases.is_empty() {
        return;
    }
    if !model.get("aliases").is_some_and(Value::is_array) {
        model["aliases"] = Value::Array(Vec::new());
    }
    let existing = model["aliases"].as_array_mut().unwrap();
    for alias in aliases {
        if !existing
            .iter()
            .any(|current| current.as_str() == Some(alias))
        {
            existing.push(Value::String(alias.clone()));
        }
    }
}

fn absent_or_empty_array(value: Option<&Value>) -> bool {
    value.is_none() || value.and_then(Value::as_array).is_some_and(Vec::is_empty)
}

fn absent_or_empty_object(value: Option<&Value>) -> bool {
    value.is_none()
        || value
            .and_then(Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
}

fn defaulted_array_identity_matches(current: &Value, trusted: &Value, field: &str) -> bool {
    let current = current.get(field);
    let trusted = trusted.get(field);
    current == trusted || (absent_or_empty_array(current) && absent_or_empty_array(trusted))
}

fn defaulted_object_identity_matches(current: &Value, trusted: &Value, field: &str) -> bool {
    let current = current.get(field);
    let trusted = trusted.get(field);
    current == trusted || (absent_or_empty_object(current) && absent_or_empty_object(trusted))
}

fn effective_acp_cwd(row: &Value) -> Option<&Value> {
    row.get("cwd").or_else(|| row.get("home"))
}

fn credential_identity_matches(current: &Value, trusted: &Value) -> bool {
    [
        "kind",
        "provider",
        "key",
        "refresh_token",
        "client_secret",
        "client_id",
        "token_url",
        "state_file",
        "fingerprint",
        "base_url",
        "command",
        "home",
        "auth_method",
        "scopes",
        "resource",
        "token_field",
        "allowed_upstream_models",
    ]
    .iter()
    .all(|field| current[*field] == trusted[*field])
        && defaulted_array_identity_matches(current, trusted, "args")
        && defaulted_object_identity_matches(current, trusted, "env")
        && effective_acp_cwd(current) == effective_acp_cwd(trusted)
}

fn structural_credential_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "api_key" => &["kind", "provider", "key"],
        "oauth" => &[
            "kind",
            "provider",
            "token_url",
            "client_id",
            "refresh_token",
        ],
        "nous_portal" => &["kind", "provider", "state_file"],
        "dahl" => &[
            "kind",
            "provider",
            "fingerprint",
            "state_file",
            "allocation_tokens",
            "allocate_entire_pool",
        ],
        "acp_agent" => &["kind", "provider", "command", "home"],
        _ => &[],
    }
}

fn complete_disabled_credential_row(current: &mut Value, trusted_row: &Value) {
    let compatible_kind = current.get("kind").is_none() || current["kind"] == trusted_row["kind"];
    if !compatible_kind {
        return;
    }
    let Some(kind) = trusted_row["kind"].as_str() else {
        return;
    };
    if let (Some(current), Some(base)) = (current.as_object_mut(), trusted_row.as_object()) {
        for field in structural_credential_fields(kind) {
            if !current.contains_key(*field) {
                if let Some(value) = base.get(*field) {
                    current.insert((*field).to_owned(), value.clone());
                }
            }
        }
    }
}

fn complete_disabled_overlay_credentials(config: &mut Value, trusted: &TrustedConfig) {
    let trusted_credentials = credential_rows(&trusted.raw);
    let Some(credentials) = config.get_mut("credentials").and_then(Value::as_array_mut) else {
        return;
    };
    for current in credentials.iter_mut() {
        if current["disabled"].as_bool() != Some(true) {
            continue;
        }
        let Some(id) = current["id"].as_str() else {
            continue;
        };
        if let Some(trusted_row) = trusted_credentials.get(id) {
            complete_disabled_credential_row(current, trusted_row);
        }
    }
}

fn ensure_agent_env_references(row: &Value, id: &str) -> Result<(), String> {
    if row["kind"].as_str() != Some("acp_agent") {
        return Ok(());
    }
    if row["env"].as_object().is_some_and(|env| {
        env.values().any(|value| {
            value
                .as_str()
                .is_some_and(|text| !text.starts_with("env:") && !text.starts_with("file:"))
        })
    }) {
        return Err(format!(
            "trusted free route credential {id} has literal agent env; use env:/file: references instead of copying possible credential material"
        ));
    }
    Ok(())
}

fn copy_missing_credentials(
    config: &mut Value,
    trusted: &TrustedConfig,
    routes: &[Value],
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let trusted_credentials = credential_rows(&trusted.raw);
    if !routes.iter().any(|route| route["credential"].is_string()) {
        return Ok(());
    }
    if config.get("credentials").is_none() {
        config
            .as_object_mut()
            .ok_or_else(|| "generated config must be an object".to_owned())?
            .insert("credentials".to_owned(), Value::Array(Vec::new()));
    }
    let credentials = config
        .get_mut("credentials")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "generated config credentials must be an array".to_owned())?;
    for id in routes
        .iter()
        .filter_map(|route| route["credential"].as_str())
    {
        let trusted_row = trusted_credentials.get(id).copied().ok_or_else(|| {
            "trusted free route references a credential missing from trusted config".to_owned()
        })?;
        if let Some(current) = credentials
            .iter_mut()
            .find(|row| row["id"].as_str() == Some(id))
        {
            if current["disabled"].as_bool() == Some(true) {
                complete_disabled_credential_row(current, trusted_row);
            } else if !credential_identity_matches(current, trusted_row) {
                // A declared site rule may rewrite this credential's legs after
                // regeneration; verify_trusted_routes judges the final copy.
                warnings.push(format!(
                    "trusted free route credential {id}: regenerated identity differs from the served copy; judged after the site patch"
                ));
            }
        } else {
            ensure_agent_env_references(trusted_row, id)?;
            credentials.push(trusted_row.clone());
        }
    }
    Ok(())
}

fn allowed_keys_within(model: &Value, raw_model: &Value) -> bool {
    let Some(trusted_keys) = raw_model.get("allowed_keys") else {
        return true;
    };
    let Some(current) = model.get("allowed_keys") else {
        return false;
    };
    let current: HashSet<&str> = current
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let trusted: HashSet<&str> = trusted_keys
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    !current.is_empty() && current.is_subset(&trusted)
}

/// States the trusted key restrictions on a row that states none. A row that
/// states its own is left alone: a declared site rule may own it, so the
/// comparison belongs to [`verify_trusted_routes`].
fn state_missing_allowed_keys(model: &mut Value, raw_model: &Value) {
    let Some(trusted_keys) = raw_model.get("allowed_keys") else {
        return;
    };
    if model.get("allowed_keys").is_none() {
        model["allowed_keys"] = trusted_keys.clone();
    }
}

fn state_missing_allowed_keys_on_model(config: &mut Value, raw_model: &Value, name: &str) {
    let Some(model) = config
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .and_then(|models| {
            models
                .iter_mut()
                .find(|model| model["name"].as_str() == Some(name))
        })
    else {
        return;
    };
    state_missing_allowed_keys(model, raw_model);
}

/// Places the lanes this stage restored in the order the served slot states.
///
/// The served order is the comparison base, not the numbered positions
/// regeneration wrote. A row the site patch owns (`deferred`) is billed only
/// until a declared rule restores its class, so it competes as a free lane at the
/// priority the served copy states; its own priority is never rewritten here
/// (a declared class rule owns it), and only a `restored` row moves. The restored
/// lanes go in front of both the billed rows and the deferred lanes, so no later
/// rule can put a restored lane behind a lane the served order places after it.
fn restore_priority_order(
    deployments: &mut [Value],
    routes: &[Value],
    deferred: &HashSet<String>,
) -> Result<(), String> {
    let restored: HashSet<&str> = routes
        .iter()
        .filter_map(|route| route["id"].as_str())
        .filter(|id| !deferred.contains(*id))
        .collect();
    // A model whose every route was left to the patch has nothing to place:
    // the rows stay exactly as regeneration wrote them, so a declared rule
    // matches the class and priority the candidate states.
    if restored.is_empty() {
        return Ok(());
    }
    // The priority a lane holds once the patch had its say: a restored lane keeps
    // the number regeneration wrote for it, a deferred lane lands where the
    // declared rule and the served copy put it.
    let patched_priority = |id: &str| {
        if deferred.contains(id) {
            routes
                .iter()
                .find(|route| route["id"].as_str() == Some(id))
                .and_then(|route| route["priority"].as_i64())
        } else {
            deployments
                .iter()
                .find(|deployment| deployment["id"].as_str() == Some(id))
                .and_then(|deployment| deployment["priority"].as_i64())
        }
    };
    // The rows the patch leaves billed. A row the site patch owns is not one of
    // them: regeneration left it billed only so a declared rule can restore it,
    // and its numbered position must not pull the threshold below the lanes
    // this stage restores.
    let Some(min_billed) = deployments
        .iter()
        .filter(|deployment| {
            let id = deployment["id"].as_str().unwrap_or_default();
            !restored.contains(id)
                && !deferred.contains(id)
                && deployment["billing"].as_str() != Some("free")
        })
        .filter_map(|deployment| deployment["priority"].as_i64())
        .min()
    else {
        return Ok(());
    };
    // The free lanes the served order knows, each with the priority the slot
    // states and the priority it holds after the patch. Sorting both by the
    // served copy's lane order shows whether the copy already serves them there.
    let lanes: Vec<(&str, i64, i64)> = routes
        .iter()
        .filter_map(|route| {
            let id = route["id"].as_str()?;
            let served = route["priority"].as_i64()?;
            Some((id, served, patched_priority(id)?))
        })
        .collect();
    let mut served_order = lanes.clone();
    served_order.sort_by_key(|(_, served, _)| *served);
    let mut patched_order = lanes;
    patched_order.sort_by_key(|(_, _, patched)| *patched);
    let served_lanes: Vec<&str> = served_order.iter().map(|(id, _, _)| *id).collect();
    let patched_lanes: Vec<&str> = patched_order.iter().map(|(id, _, _)| *id).collect();
    // A restored lane that already sits ahead of the billed rows and in the
    // served order needs no rewrite: the copy serves what the trusted slot
    // states, so a declared priority rule still sees the numbers it declares.
    let restored_ahead = patched_order
        .iter()
        .filter(|(id, _, _)| restored.contains(*id))
        .all(|(_, _, patched)| *patched < min_billed);
    if served_lanes == patched_lanes && restored_ahead {
        return Ok(());
    }
    // The lanes go in front of every competitor: the rows the patch leaves
    // billed, and the deferred rows the patch makes free at the priority the
    // served slot states.
    let deferred_floor = patched_order
        .iter()
        .filter(|(id, _, _)| deferred.contains(*id))
        .map(|(_, _, patched)| *patched)
        .min();
    let floor = deferred_floor.map_or(min_billed, |floor| floor.min(min_billed));
    let mut groups: Vec<i64> = routes
        .iter()
        .filter(|route| route["id"].as_str().is_some_and(|id| restored.contains(id)))
        .filter_map(|route| route["priority"].as_i64())
        .collect();
    groups.sort_unstable();
    groups.dedup();
    let base = floor
        .checked_sub(groups.len() as i64)
        .ok_or_else(|| "could not place trusted free routes ahead of billed routes".to_owned())?;
    for route in routes {
        let id = route["id"].as_str().unwrap_or_default();
        if !restored.contains(id) {
            continue;
        }
        let Some(priority) = route["priority"].as_i64() else {
            continue;
        };
        let group = groups
            .iter()
            .position(|group| *group == priority)
            .unwrap_or_default();
        if let Some(deployment) = deployments
            .iter_mut()
            .find(|deployment| deployment["id"].as_str() == Some(id))
        {
            deployment["priority"] = (base + group as i64).into();
        }
    }
    Ok(())
}

fn ensure_header_references(route: &Value) -> Result<(), String> {
    if route["headers"].as_object().is_some_and(|headers| {
        headers.values().any(|value| {
            value
                .as_str()
                .is_some_and(|text| !text.starts_with("env:") && !text.starts_with("file:"))
        })
    }) {
        return Err(
            "trusted free route has a literal deployment header; use env:/file: references instead of copying possible credential material"
                .to_owned(),
        );
    }
    Ok(())
}

fn restore_trusted_headers(current: &mut Value, trusted: &Value, id: &str) -> Result<(), String> {
    let Some(trusted_headers) = trusted["headers"].as_object() else {
        return Ok(());
    };
    if trusted_headers.is_empty() {
        return Ok(());
    }
    if let Some(existing) = current.get("headers") {
        if !existing.is_object() {
            return Err(format!(
                "trusted free route {id} has malformed regenerated headers; refusing to replace operator input"
            ));
        }
    } else {
        current["headers"] = Value::Object(serde_json::Map::new());
    }
    let current_headers = current["headers"].as_object_mut().unwrap();
    for (name, value) in trusted_headers {
        let existing_key = current_headers
            .keys()
            .find(|current_name| current_name.eq_ignore_ascii_case(name))
            .cloned();
        match existing_key.and_then(|key| {
            current_headers
                .get(&key)
                .map(|existing| (key, existing.clone()))
        }) {
            Some((_, existing)) if existing == *value => {}
            // A declared site rule may own this header. The post-patch check
            // judges it instead of stopping the import here.
            Some(_) => {}
            None => {
                let reference = value.as_str().unwrap_or_default();
                if !(reference.starts_with("env:") || reference.starts_with("file:")) {
                    return Err(format!(
                        "trusted free route {id} requires literal deployment header {name} missing from regenerated route; use env:/file: references instead of copying possible credential material"
                    ));
                }
                current_headers.insert(name.clone(), value.clone());
            }
        }
    }
    Ok(())
}

/// Completes the served headers on the row a candidate already carries, under
/// the id that row states. Regeneration numbers ids by position, so the served
/// copy's id may name another supply on this pass; the trusted route is moved
/// to the carried row's id before it reaches the normal repair path.
fn complete_carried_headers(config: &mut Value, model: &str, route: &Value) -> Result<(), String> {
    let id = route["id"].as_str().unwrap_or_default().to_owned();
    let deployments = config
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .and_then(|models| {
            models
                .iter_mut()
                .find(|row| row["name"].as_str() == Some(model))
        })
        .and_then(|row| row["deployments"].as_array_mut());
    let Some(deployments) = deployments else {
        return Err(format!(
            "trusted free route {id}: model {model} vanished before its headers were completed"
        ));
    };
    let Some(index) = deployments
        .iter()
        .position(|deployment| deployment["id"].as_str() == Some(id.as_str()))
    else {
        return Err(format!(
            "trusted free route {id}: the carried row vanished before its headers were completed"
        ));
    };
    restore_trusted_headers(&mut deployments[index], route, &id)
}

fn verify_trusted_headers(current: &Value, trusted: &Value, id: &str) -> Result<(), String> {
    let Some(trusted_headers) = trusted["headers"].as_object() else {
        return Ok(());
    };
    if trusted_headers.is_empty() {
        return Ok(());
    }
    for (name, value) in trusted_headers {
        let current = stated_header(current, name);
        if current != Some(value) {
            return Err(format!(
                "trusted free route {id} header {name} conflicts with regenerated route; refusing to write regressed config"
            ));
        }
    }
    Ok(())
}

fn merge_routes(
    config: &mut Value,
    raw_model: &Value,
    name: &str,
    aliases: &[String],
    routes: &[Value],
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let models = config["models"]
        .as_array_mut()
        .ok_or_else(|| "generated config models must be an array".to_owned())?;
    if let Some(model) = models
        .iter_mut()
        .find(|model| model["name"].as_str() == Some(name))
    {
        merge_aliases(model, aliases);
        state_missing_allowed_keys(model, raw_model);
        let deployments = model["deployments"]
            .as_array_mut()
            .ok_or_else(|| format!("model {name} deployments must be an array"))?;
        // Rows the regenerated copy already carries with another identity are
        // left to the site patch, so they are not rows this stage restored and
        // their priority must stay where regeneration put them.
        let mut deferred: HashSet<String> = HashSet::new();
        for route in routes {
            let id = route["id"].as_str().unwrap_or_default();
            if let Some(index) = deployments
                .iter()
                .position(|current| current["id"].as_str() == Some(id))
            {
                if !deployment_identity_matches(&deployments[index], route) {
                    // A declared site rule may own this leg's class, credential
                    // or address after regeneration. Leave the regenerated row
                    // untouched so the patch sees what the importer wrote, and
                    // let verify_trusted_routes decide on the patched config.
                    deferred.insert(id.to_owned());
                    warnings.push(format!(
                        "trusted free route {id}: regenerated identity differs from the served copy; judged after the site patch"
                    ));
                }
                restore_trusted_headers(&mut deployments[index], route, id)?;
            } else {
                ensure_header_references(route)?;
                deployments.push(route.clone());
            }
        }
        return restore_priority_order(deployments, routes, &deferred);
    }
    let mut model = raw_model.clone();
    if aliases.is_empty() {
        if let Some(object) = model.as_object_mut() {
            object.remove("aliases");
        }
    } else {
        model["aliases"] = Value::Array(
            aliases
                .iter()
                .map(|alias| Value::String(alias.clone()))
                .collect(),
        );
    }
    for route in routes {
        ensure_header_references(route)?;
    }
    model["deployments"] = Value::Array(routes.to_vec());
    models.push(model);
    Ok(())
}

fn trusted_route_candidates<'a>(
    trusted: &'a TrustedConfig,
    model_index: usize,
    names: &[String],
    now: SystemTime,
) -> Result<Vec<&'a Value>, String> {
    let model = &trusted.inventory.models[model_index];
    let raw_model = &trusted.raw["models"][model_index];
    let raw_deployments = raw_model["deployments"].as_array();
    model
        .deployments
        .iter()
        .enumerate()
        .filter_map(|(index, inventory)| {
            let raw = raw_deployments?.get(index)?;
            if inventory.billing != Billing::Free
                || raw["fallback"].as_bool() == Some(true)
                || inventory.effective_expiry().is_some_and(|end| now >= end)
                || forbidden_resurrection(inventory.provider.0.as_ref(), &inventory.base_url)
                || inventory.credential.as_ref().is_some_and(|id| {
                    trusted
                        .inventory
                        .credentials
                        .get(id)
                        .is_none_or(|credential| credential.disabled)
                })
                || approved_drops::lookup(inventory.upstream_model.as_ref()).is_some()
                || !same_version(inventory.upstream_model.as_ref(), names)
            {
                return None;
            }
            Some(Ok(raw))
        })
        .collect()
}

fn final_model_has_free_route(
    config: &Value,
    name: &str,
    names: &[String],
    now: SystemTime,
) -> bool {
    config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["name"].as_str() == Some(name))
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .any(|deployment| {
            deployment["upstream_model"]
                .as_str()
                .is_some_and(|upstream| same_version(upstream, names))
                && final_free_route_eligible(config, deployment, now)
        })
}

/// Whether the model still answers to its name and aliases in the written
/// config. The identity cleanup runs after this stage and removes the legs that
/// conflict with the model's own name, then drops a model left without any and
/// its aliases with it. A model already emptied here (by the parked list) leaves
/// the same way. Ownership has to read the survivors, not the candidate this
/// stage still sees, or a claim that is about to disappear blocks a spelling
/// the export does not own.
fn survives_identity_cleanup(model: &Value) -> bool {
    let Some(deployments) = model["deployments"].as_array() else {
        return false;
    };
    let name = model["name"].as_str().unwrap_or_default();
    deployments.iter().any(|deployment| {
        let upstream = deployment["upstream_model"].as_str().unwrap_or_default();
        llmux_config::model_identity_conflict(name, upstream).is_none()
    })
}

/// Every spelling the config will still answer to once the identity cleanup has
/// run, its model name or one of its aliases, with the model that owns it. llmux
/// keeps names and aliases in one global table, so a restore that reuses another
/// model's spelling fails validation and stops the whole regeneration.
///
/// A candidate whose legs all conflict loses them in the cleanup, but the restore
/// below can give that same model a valid trusted free route, and the export's
/// aliases stay with it. A model the restore will recover that way keeps its claim
/// here, or the restore would hand one of its spellings to another model and the
/// written config would answer to it twice. Only a route the merge actually
/// appends counts: a conflicting leg that reused the route id is not replaced,
/// so the model gains no leg. A model the restore leaves out keeps nothing: its
/// claim would outlive it and block a spelling that is really free.
fn spelling_owners(
    config: &Value,
    trusted: &TrustedConfig,
    dead: &HashSet<String>,
    parked: &ParkedLegs,
    retired: &RetireCredentials,
    now: SystemTime,
) -> HashMap<String, String> {
    let mut owners = HashMap::new();
    for model in config["models"].as_array().into_iter().flatten() {
        if survives_identity_cleanup(model) {
            claim_spellings(&mut owners, model);
        }
    }
    for model in config["models"].as_array().into_iter().flatten() {
        if survives_identity_cleanup(model) {
            continue;
        }
        let Some(name) = model["name"].as_str() else {
            continue;
        };
        // The restore skips a model whose name another model already answers to,
        // so that model gains no leg and its aliases leave with it.
        if dead.contains(name) || owners.contains_key(name) {
            continue;
        }
        let Some(index) = trusted
            .inventory
            .models
            .iter()
            .position(|inventory_model| inventory_model.name.as_ref() == name)
        else {
            continue;
        };
        let mut names = vec![name.to_owned()];
        names.extend(
            trusted.inventory.models[index]
                .aliases
                .iter()
                .map(|alias| alias.to_string())
                .filter(|alias| !dead.contains(alias)),
        );
        // The ambiguity warning belongs to the restore, not to this read-only
        // ownership pass, so it is collected here and dropped.
        let mut ignored = Vec::new();
        let Ok((routes, _carried)) = restorable_routes(
            config,
            trusted,
            index,
            name,
            &names,
            parked,
            retired,
            &mut ignored,
            now,
        ) else {
            continue;
        };
        if gains_surviving_leg(model, &routes) {
            claim_spellings(&mut owners, model);
        }
    }
    owners
}

/// Whether the restore leaves this model a leg the identity cleanup keeps. The
/// merge only appends a route whose id the row does not carry yet; a conflicting
/// leg that reused the id stays, so the route that would have repaired the
/// model never arrives and the cleanup removes the model. A model claimed as
/// recovered by a route that is not appended would block a restore while
/// leaving no survivor of its own.
fn gains_surviving_leg(model: &Value, routes: &[Value]) -> bool {
    let name = model["name"].as_str().unwrap_or_default();
    let present: Vec<&str> = model["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|deployment| deployment["id"].as_str())
        .collect();
    routes
        .iter()
        .filter(|route| !present.contains(&route["id"].as_str().unwrap_or_default()))
        .any(|route| {
            llmux_config::model_identity_conflict(
                name,
                route["upstream_model"].as_str().unwrap_or_default(),
            )
            .is_none()
        })
}

fn claim_spellings(owners: &mut HashMap<String, String>, model: &Value) {
    let Some(name) = model["name"].as_str() else {
        return;
    };
    owners.insert(name.to_owned(), name.to_owned());
    for alias in model["aliases"].as_array().into_iter().flatten() {
        if let Some(alias) = alias.as_str() {
            owners.entry(alias.to_owned()).or_insert(name.to_owned());
        }
    }
}

/// The trusted free routes this stage can restore for a model: the eligible
/// candidates no dead spelling, parked supply, disabled credential or final
/// expiry keeps out, split into the routes it appends and the routes the export
/// still carries under a retired credential. The ownership pass asks the same
/// question before it judges a model discarded, so a model the restore will give
/// a leg keeps its spellings and one that gains nothing does not.
///
/// A completed retirement is an absence on purpose: the input no longer carries
/// the route under the retired credential, so nothing is appended and nothing
/// is repaired. A route the input still carries is not an absence but the site
/// keeping it, and it is repaired where it stands under the id regeneration
/// wrote: ids are positions, so the served copy's id may now name another supply.
/// Its caller returns it as carried instead of appending it, which leaves the
/// lane order the export wrote.
// The same nine inputs the restore and the ownership pass both need: the
// candidate set it is asked about and the four declarations that bound it.
#[allow(clippy::too_many_arguments)]
fn restorable_routes(
    config: &Value,
    trusted: &TrustedConfig,
    model_index: usize,
    name: &str,
    names: &[String],
    parked: &ParkedLegs,
    retired: &RetireCredentials,
    warnings: &mut Vec<String>,
    now: SystemTime,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let candidates = trusted_route_candidates(trusted, model_index, names, now)?;
    let mut routes = Vec::new();
    let mut carried_routes = Vec::new();
    for route in candidates.iter().copied() {
        let credential = route["credential"].as_str();
        let siblings = candidates
            .iter()
            .filter(|other| other["credential"].as_str() == credential)
            .count();
        if parked_route(parked, name, route, siblings)? {
            continue;
        }
        let mut route = route.clone();
        let mut carried = false;
        if credential.is_some_and(|id| retired.contains(id)) {
            let Some(current) = route_carried(config, name, &route, warnings) else {
                continue;
            };
            carried = true;
            route["id"] = current["id"].clone();
        }
        if credential_stopped(config, &route)
            || (deployment_expired_in_final(config, &route, now)
                && served_leg_holds_the_expiry(config, &route))
        {
            continue;
        }
        if carried {
            carried_routes.push(route);
            continue;
        }
        routes.push(route);
    }
    Ok((routes, carried_routes))
}

/// Refuses a spelling transfer that would widen who may use it. A name or alias
/// this stage leaves to the export answers to the model that owns it now, and
/// the request path reads that owner's `allowed_keys`. A served model that
/// restricted its keys therefore keeps them only when its new owner states a
/// subset; an absent or wider set lets gateway keys the served copy kept out
/// reach the spelling, and [`verify_trusted_routes`] cannot refuse it because
/// the served model is no longer in the patched config to compare.
fn ensure_transfer_keeps_restrictions(
    config: &Value,
    model: &str,
    kind: &str,
    spelling: &str,
    owner: &str,
    raw_model: &Value,
) -> Result<(), String> {
    let Some(owner_model) = config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|current| current["name"].as_str() == Some(owner))
    else {
        return Ok(());
    };
    if allowed_keys_within(owner_model, raw_model) {
        return Ok(());
    }
    Err(format!(
        "model {model}: trusted {kind} {spelling} now names model {owner}, whose allowed_keys are wider than the served copy; refusing to write regressed config"
    ))
}

/// Refuses a restored model whose free route is proven same-version only by an
/// alias this stage leaves out. The scheduled run reads the written output as its
/// next trusted copy, and that copy knows the model name plus the aliases that
/// stayed. A route whose only match was a spelling the export owns is invisible
/// to the next run, which then drops the free lane and only warns, so leaving it
/// out is a loss no later stage refuses. A route the model name or a kept alias
/// still matches is restored and survives the round trip, and a route the
/// candidate or the overlay already supplies as an eligible direct free route
/// needs no alias evidence because it returns on every run.
fn ensure_route_evidence_survives(
    config: &Value,
    model: &str,
    aliases: &[String],
    restorable: &[String],
    routes: &[Value],
    now: SystemTime,
) -> Result<(), String> {
    // A route the generated config already carries comes back from the export or
    // the site overlay on every run, so it does not depend on this stage's copy
    // surviving the next regeneration and needs no alias evidence. Only a
    // matching eligible direct free route counts: a fallback row shares the
    // identity tuple but is excluded from the next run's candidates, so it would
    // keep a lane the direct route's lost alias no longer proves.
    let supplied: Vec<_> = config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["name"].as_str() == Some(model))
        .flat_map(|row| row["deployments"].as_array().into_iter().flatten())
        .filter(|deployment| final_free_route_eligible(config, deployment, now))
        .map(crate::deployment_identity)
        .collect();
    let mut surviving = vec![model.to_owned()];
    surviving.extend(restorable.iter().cloned());
    for route in routes {
        if supplied.contains(&crate::deployment_identity(route)) {
            continue;
        }
        let upstream = route["upstream_model"].as_str().unwrap_or_default();
        if same_version(upstream, &surviving) {
            continue;
        }
        let leaf = normalized_leaf(upstream);
        let mut omitted: Vec<&str> = Vec::new();
        for alias in aliases {
            if restorable.iter().any(|kept| kept == alias) {
                continue;
            }
            if normalized_leaf(alias) == leaf {
                omitted.push(alias.as_str());
            }
        }
        return Err(format!(
            "model {model}: trusted alias {} is the only same-version match for free route {}; leaving it out would lose the route on the next regeneration; refusing to write regressed config",
            omitted.join(", "),
            route["id"].as_str().unwrap_or_default()
        ));
    }
    Ok(())
}

/// Restores the trusted same-version free routes regeneration lost, except a
/// route the parked list names or one that draws on a retired credential: that
/// leg is absent on purpose, so it is left out instead of restored, and its
/// absence is not a loss to report. A route the retired credential still
/// carries in the input is repaired where it stands, under the id the candidate
/// states: regeneration numbers ids by position, so the served copy's id may
/// name another supply, and the route keeps the order the export wrote.
///
/// This stage only repairs. It states the served headers, key restrictions and
/// credentials a regenerated leg lacks, and it clones a trusted free route the
/// candidate dropped. It does not judge a leg the candidate already carries:
/// declared site rules rewrite class, credential and address after this runs,
/// so [`verify_trusted_routes`] compares that leg with the served copy on the
/// config the patch produced.
///
/// A trusted alias another model already answers to is not restored, and a
/// trusted model whose name another model answers to is not cloned: the export
/// owns that spelling, and writing both would fail validation instead of
/// shipping. Both cases warn with the spelling left out, so the log names it.
/// Ownership reads the models the identity cleanup leaves plus the models this
/// stage will recover by appending an eligible free route the cleanup keeps, so
/// a claim that leaves with a discarded model does not block the restore and a
/// recovered model keeps its spellings. A served key restriction is stated on
/// every candidate row before a transfer is judged, so the verdict does not
/// depend on the served model order. A spelling that moves to another model is
/// refused when the new owner states no key restriction or a wider one, and that
/// check also covers the aliases of a model left out because its name is taken.
/// A restored model is refused when the alias left out is the only same-version
/// evidence its free route has, unless the candidate or the site overlay already
/// supplies that route as an eligible direct free route on every run.
pub(super) fn restore_free_routes(
    config: &mut Value,
    trusted: &TrustedConfig,
    dead: &HashSet<String>,
    parked: &ParkedLegs,
    retired: &RetireCredentials,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let now = SystemTime::now();
    complete_disabled_overlay_credentials(config, trusted);
    // State the trusted key restrictions on every candidate row that answers to
    // a trusted name before any transfer is judged: the loop below copies them
    // model by model, and a check that ran first would read an equal restriction
    // as an absent one and refuse a transfer the same input allows in another
    // order.
    for (index, inventory_model) in trusted.inventory.models.iter().enumerate() {
        let name = inventory_model.name.to_string();
        if !dead.contains(&name) {
            state_missing_allowed_keys_on_model(config, &trusted.raw["models"][index], &name);
        }
    }
    let mut owners = spelling_owners(config, trusted, dead, parked, retired, now);
    for (index, inventory_model) in trusted.inventory.models.iter().enumerate() {
        let name = inventory_model.name.to_string();
        if dead.contains(&name) {
            continue;
        }
        let raw_model = &trusted.raw["models"][index];
        let aliases: Vec<String> = inventory_model
            .aliases
            .iter()
            .map(|alias| alias.to_string())
            .filter(|alias| !dead.contains(alias))
            .collect();
        // The export hands the spelling the served copy restricted to a model
        // that states no restriction or a wider one, whether or not a free
        // route repairs this model and even when the model name itself is
        // taken, so the check runs on every transferred spelling.
        for alias in &aliases {
            let taken = owners
                .get(alias)
                .filter(|owner| owner.as_str() != name.as_str());
            if let Some(owner) = taken {
                ensure_transfer_keeps_restrictions(
                    config,
                    &name,
                    "alias",
                    alias,
                    owner.as_str(),
                    raw_model,
                )?;
            }
        }
        // A cloned model takes its own name, so a name another model already
        // answers to cannot be restored: dropping an alias would not settle it.
        let taken = owners
            .get(&name)
            .filter(|owner| owner.as_str() != name.as_str());
        if let Some(owner) = taken {
            ensure_transfer_keeps_restrictions(
                config,
                &name,
                "model name",
                &name,
                owner.as_str(),
                raw_model,
            )?;
            warnings.push(format!(
                "model {name}: trusted model name {name} already names model {owner}; not restored"
            ));
            continue;
        }
        let mut names = vec![name.clone()];
        names.extend(aliases.iter().cloned());
        let (routes, carried_routes) = restorable_routes(
            config, trusted, index, &name, &names, parked, retired, warnings, now,
        )?;
        if routes.is_empty() && carried_routes.is_empty() {
            state_missing_allowed_keys_on_model(config, raw_model, &name);
            continue;
        }
        // A carried route is repaired in place, but it still draws on the retired
        // credential and its quota: the rows it binds must exist in the copy,
        // exactly as the rows of a restored route must. The repair completes a
        // missing header on the row the export wrote, so the lane keeps its place.
        for route in &carried_routes {
            complete_carried_headers(config, &name, route)?;
        }
        let traveling: Vec<Value> = routes
            .iter()
            .chain(carried_routes.iter())
            .cloned()
            .collect();
        copy_missing_credentials(config, trusted, &traveling, warnings)?;
        copy_missing_shared_quotas(config, trusted, &traveling)?;
        // An alias another model answers to is the export's spelling; handing
        // it to the restored model would leave two owners and fail validation.
        let mut restorable = Vec::new();
        for alias in &aliases {
            let taken = owners
                .get(alias)
                .filter(|owner| owner.as_str() != name.as_str());
            if let Some(owner) = taken {
                warnings.push(format!(
                    "model {name}: trusted alias {alias} already names model {owner}; not restored"
                ));
                continue;
            }
            restorable.push(alias.clone());
        }
        // The aliases this stage leaves out are evidence only the next run can
        // miss, so a route that needs one is refused before it is written without
        // it.
        ensure_route_evidence_survives(config, &name, &aliases, &restorable, &routes, now)?;
        merge_routes(config, raw_model, &name, &restorable, &routes, warnings)?;
        for alias in &restorable {
            owners.insert(alias.clone(), name.clone());
        }
        // A model whose every route was carried and repaired in place keeps the
        // aliases and key restrictions the served copy states, but it restored
        // nothing, so it reports no restore.
        if routes.is_empty() {
            continue;
        }
        warnings.push(format!(
            "model {name}: restored {} trusted same-version free route(s)",
            routes.len()
        ));
    }
    Ok(())
}

fn final_route_row<'a>(config: &'a Value, id: &str) -> Option<&'a Value> {
    config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .find(|deployment| deployment["id"].as_str() == Some(id))
}

/// Judges the configuration the site patch produced. The restore stage above
/// repairs what regeneration lost, but a declared rule may rewrite a leg's
/// class, credential or key restrictions after regeneration has run, so the
/// comparison against the served copy belongs on the config that would ship:
/// a trusted free route carrying another supply, another authentication
/// identity, another header value or a narrower key set is still a regression,
/// and a model left without any free same-version route is still a regression.
/// Absence is not: a declared expiry, a parked supply or a retired credential
/// is the site's decision. A route the retired credential still carries is
/// compared under the id the candidate states, so a renumbered supply is still
/// judged by its own headers instead of by the row that took its served id.
pub(super) fn verify_trusted_routes(
    config: &Value,
    trusted: &TrustedConfig,
    dead: &HashSet<String>,
    parked: &ParkedLegs,
    retired: &RetireCredentials,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let now = SystemTime::now();
    let trusted_credentials = credential_rows(&trusted.raw);
    let mut required = Vec::new();
    for (index, inventory_model) in trusted.inventory.models.iter().enumerate() {
        let name = inventory_model.name.to_string();
        if dead.contains(&name) {
            continue;
        }
        let aliases: Vec<String> = inventory_model
            .aliases
            .iter()
            .map(|alias| alias.to_string())
            .filter(|alias| !dead.contains(alias))
            .collect();
        let mut names = vec![name.clone()];
        names.extend(aliases.iter().cloned());
        let candidates = trusted_route_candidates(trusted, index, &names, now)?;
        // A declared site rule may remove the whole model; the patch stage's
        // own proof fails the run when a present anchor loses every leg, so a
        // model the patched config no longer carries is the site's decision.
        let Some(patched_model) = config["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|model| model["name"].as_str() == Some(name.as_str()))
        else {
            warnings.push(format!(
                "model {name}: not in the patched config; free-route survival not checked"
            ));
            continue;
        };
        // Key restrictions belong to the model row, not to a restored route: a
        // served set is compared whenever the patched config carries the model,
        // even when every trusted free route is stopped, so a widened set
        // cannot ride through on an empty route list.
        if !allowed_keys_within(patched_model, &trusted.raw["models"][index]) {
            return Err(format!(
                "trusted free route model {name} key restrictions differ from regenerated model; refusing to write regressed config"
            ));
        }
        let mut routes = Vec::new();
        for route in candidates.iter().copied() {
            let credential = route["credential"].as_str();
            let siblings = candidates
                .iter()
                .filter(|other| other["credential"].as_str() == credential)
                .count();
            if parked_route(parked, &name, route, siblings)? {
                continue;
            }
            // A completed retirement: the input no longer carries this route
            // under the retired credential, so its absence is the decision, not
            // supply the regeneration lost. A route the input still carries is
            // judged under the id the candidate states: ids are positions, so
            // the served copy's id may name another supply here.
            let mut route = route.clone();
            if credential.is_some_and(|id| retired.contains(id)) {
                let Some(current) = route_carried(config, &name, &route, warnings) else {
                    continue;
                };
                route["id"] = current["id"].clone();
            }
            if credential_stopped(config, &route)
                || (deployment_expired_in_final(config, &route, now)
                    && served_leg_holds_the_expiry(config, &route))
            {
                continue;
            }
            let id = route["id"].as_str().unwrap_or_default();
            if let Some(current) = final_route_row(config, id) {
                if !deployment_identity_matches(current, &route) {
                    return Err(format!(
                        "trusted free route {id} conflicts with regenerated route identity; refusing to write regressed config"
                    ));
                }
                verify_trusted_headers(current, &route, id)?;
                if let Some(id) = route["credential"].as_str() {
                    let current_row = credential_rows(config).get(id).copied();
                    if let (Some(current_row), Some(trusted_row)) =
                        (current_row, trusted_credentials.get(id).copied())
                    {
                        if current_row["disabled"].as_bool() != Some(true)
                            && !credential_identity_matches(current_row, trusted_row)
                        {
                            return Err(format!(
                                "trusted free route credential {id} authentication identity changed; refusing to write regressed config"
                            ));
                        }
                    }
                }
            }
            routes.push(route.clone());
        }
        if routes.is_empty() {
            continue;
        }
        required.push((name.clone(), names, routes.clone()));
    }
    for (name, names, routes) in required {
        if final_model_has_free_route(config, &name, &names, now) {
            continue;
        }
        // Parked routes were left out above, so a model whose every route is
        // parked never reaches `required`: its absence is the decision, not a
        // regression to refuse. A declared expiry stamps the leg in the patched
        // config, so a route the site retired is stopped here, not lost.
        let stopped = !routes.is_empty()
            && routes.iter().all(|route| {
                credential_stopped(config, route) || deployment_expired_in_final(config, route, now)
            });
        if !stopped {
            return Err(format!(
                "trusted free route for model {name} would be lost by regeneration; refusing to write regressed config"
            ));
        }
    }
    Ok(())
}
