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
//! A removal is allowed only when one of three reviewed files explains it. The
//! sweep's `dead-models.json` names a model it probed dead, and the importer
//! reads the same list as `--exclude-models`. The site's
//! `bin/parked-legs.toml` names a deployment an operator took out of
//! regeneration on purpose, with its model, credential, reason and evidence
//! date, and the importer reads it as `--parked-legs`; a model whose every leg
//! is parked leaves with them. `bin/retire-credentials.toml` names a whole
//! credential the site is retiring: every leg that draws on it, the models
//! that lose their last leg with it, and its own row leave together, by one
//! reviewed declaration instead of one entry per name. Every other removal,
//! including a credential no entry retired, fails. Additions are always
//! allowed.
//!
//! A declaration names a credential the slot serves today; once the retirement
//! is done the entry is inert and reported, so later deploys, a rollback that
//! re-adds the credential and a release that clears it are never refused.
//!
//! This guard compares identity only for an id present in both files: a
//! candidate that keeps every id and flips `free` to `billed` passes here and
//! is refused by the billing gate, which owns that class of change. An absent
//! leg is explained only by the same supply under another id or model name:
//! the guard then compares the supply's own address, upstream model,
//! credential, adapter, billing class and headers, and accepts the copy only
//! while it can serve — not past its effective expiry, and not on a credential
//! the candidate starts disabled.

use crate::Result;
use llmux_config::{
    parked_legs::ParkedLegs, retire_credentials::RetireCredentials, ConfigInventory,
    DeploymentInventory, ModelUpgradeInventory,
};
use llmux_types::{Billing, ProviderKind};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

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

/// The legs the site parked in `bin/parked-legs.toml`, the file the release
/// installs with its `.sha256` beside it (and prune refuses a copy that
/// disagrees with that hash). A missing file is an empty list: a box that has
/// not installed one yet may not remove a parked leg. A file that is present
/// is read only when it matches the released hash, because the guard decides
/// what a deploy may remove from the same bytes prune proved before the run.
fn parked_legs(root: &Path) -> Result<ParkedLegs> {
    let path = root.join("bin/parked-legs.toml");
    if !path.is_file() {
        return Ok(ParkedLegs::default());
    }
    verify_released_hash(&path, "parked-legs")?;
    ParkedLegs::load(&path).map_err(Into::into)
}

/// The credential ids the site retired in `bin/retire-credentials.toml`, the
/// reviewed declaration the release installs with its `.sha256` beside it. One
/// entry explains a whole supply leaving the candidate: the legs that draw on
/// that credential, the models that lose their last leg with it, and its own
/// row, so a credential with hundreds of legs needs no per-name entries. A
/// missing file explains nothing, exactly as before the file existed; a file
/// that is present is read only when it matches the released hash, because the
/// guard decides what a deploy may remove from the bytes the release wrote.
fn retire_credentials(root: &Path) -> Result<RetireCredentials> {
    let path = root.join("bin/retire-credentials.toml");
    if !path.is_file() {
        return Ok(RetireCredentials::default());
    }
    verify_released_hash(&path, "retire-credentials")?;
    RetireCredentials::load(&path).map_err(Into::into)
}

/// Prove the list is the released file before the guard trusts what it
/// explains. The sidecar is the hash autodeploy wrote from the bytes it
/// installed, so an edit between prune and deploy cannot widen what the deploy
/// may remove.
fn verify_released_hash(path: &Path, label: &str) -> Result<()> {
    let sidecar = PathBuf::from(format!("{}.sha256", path.display()));
    if !sidecar.is_file() {
        return Err(format!(
            "no released {label} hash at {}; reinstall the release tools before deploying",
            sidecar.display()
        )
        .into());
    }
    let want = fs::read_to_string(&sidecar)?;
    let want = want.trim();
    if want.is_empty() {
        return Err(format!(
            "released {label} hash at {} is empty; reinstall the release tools",
            sidecar.display()
        )
        .into());
    }
    let actual = crate::file_sha256(path)?;
    if actual != want {
        return Err(format!(
            "{label} list {} is not the released file (sha256 {actual}, release {want}); reinstall it from a release",
            path.display()
        )
        .into());
    }
    Ok(())
}

/// Whether the site retired the credential this leg draws on. The declaration
/// covers the leg itself and, through the model rule below, a model left with
/// no leg once every one of them is retired.
fn retired_leg(deployment: &DeploymentInventory, retired: &RetireCredentials) -> bool {
    deployment
        .credential
        .as_deref()
        .is_some_and(|credential| retired.contains(credential))
}

/// Whether the site parked this leg, by the supply the list names: the model
/// it is filed under, the credential it draws on, and the upstream model that
/// credential serves. The deployment id is a per-run position, so it is not
/// what a parked entry matches.
fn parked_leg(
    parked: &ParkedLegs,
    model: &str,
    deployment: &DeploymentInventory,
    siblings: usize,
) -> Result<bool> {
    Ok(parked
        .resolve(
            model,
            deployment.credential.as_deref(),
            &deployment.upstream_model,
            siblings,
        )?
        .is_some())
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

/// The supply a leg states: what it calls, how, and who pays. Regeneration
/// assigns the model name and deployment id per run, so those two are not
/// identity; two legs with the same tuple are the same supply, and a candidate
/// that carries one under a new id or model name is a renumbering, not a
/// removal. The tuple is the importer's own supply identity
/// (`deployment_identity` plus the billing class in
/// `crates/llmux-import/src/regen_guard.rs::deployment_supply_matches`), reused
/// here so the two sides cannot drift, plus the adapter: an anonymous leg has
/// no credential to state which protocol answers, and `openai_compat` posts to
/// `/chat/completions` where `openai_responses` posts to `/responses`.
#[derive(PartialEq)]
struct Supply<'a> {
    base_url: &'a str,
    upstream_model: &'a str,
    credential: Option<&'a str>,
    provider: &'a ProviderKind,
    billing: Billing,
    /// Compared, never formatted: a value may be a secret.
    headers: &'a BTreeMap<String, String>,
}

impl<'a> Supply<'a> {
    fn of(deployment: &'a DeploymentInventory) -> Self {
        Self {
            base_url: &deployment.base_url,
            upstream_model: &deployment.upstream_model,
            credential: deployment.credential.as_deref(),
            provider: &deployment.provider,
            billing: deployment.billing,
            headers: &deployment.headers,
        }
    }
}

/// Every supply the configuration can serve, across every model: a renumbered
/// leg may also be filed under another model name. A copy that the
/// configuration cannot serve — past its effective expiry, or on a credential
/// it starts disabled — explains nothing: the row exists, but routing skips it
/// and the slot's leg is still gone.
fn supplier<'a>(
    inventory: &'a ConfigInventory,
    stopped: &BTreeSet<&str>,
    now: SystemTime,
) -> Vec<Supply<'a>> {
    inventory
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| !expired(deployment, now) && !stopped_leg(deployment, stopped))
        .map(Supply::of)
        .collect()
}

fn supply_survives(candidate: &[Supply<'_>], live: &DeploymentInventory) -> bool {
    candidate.iter().any(|carried| *carried == Supply::of(live))
}

/// Whether the active slot has stopped serving this leg: the earlier of its
/// `expires_at` and `free_until` is in the past, the instant the runtime
/// closes it at (`DeploymentInventory::effective_expiry`). An expired leg is
/// not a supply the slot serves: regeneration leaves it out of the candidate,
/// so its absence loses nothing, and counting it as a sibling would refuse a
/// parked entry that the import accepts.
fn expired(deployment: &DeploymentInventory, now: SystemTime) -> bool {
    deployment.effective_expiry().is_some_and(|end| now >= end)
}

/// Whether the live slot starts this leg's credential disabled: routing skips
/// every deployment on it, so its legs are not supply the slot serves. The
/// importer's `credential_stopped` (`crates/llmux-import/src/regen_guard.rs`)
/// makes the same judgment when it regenerates.
fn stopped_leg(deployment: &DeploymentInventory, stopped: &BTreeSet<&str>) -> bool {
    deployment
        .credential
        .as_deref()
        .is_some_and(|credential| stopped.contains(credential))
}

/// The legs each inventory carries, by deployment id. Ids are unique across a
/// configuration and an upgrade pair names its supply legs by id, so the id is
/// what the guard finds on both sides.
fn legs_by_id(inventory: &ConfigInventory) -> BTreeMap<&str, &DeploymentInventory> {
    inventory
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .map(|deployment| (deployment.id.as_ref(), deployment))
        .collect()
}

/// The two inventories an upgrade pair is judged between, with the leg sets
/// each side can serve. A pair is stated in deployment ids the slot files, so
/// the maps are by id.
struct PairView<'a> {
    live: &'a ConfigInventory,
    candidate: &'a ConfigInventory,
    live_legs: &'a BTreeMap<&'a str, &'a DeploymentInventory>,
    candidate_legs: &'a BTreeMap<&'a str, &'a DeploymentInventory>,
    /// The live legs the slot serves: filed, not expired, not on a credential
    /// it starts disabled, not on a retired credential. Regeneration leaves
    /// the rest out of the candidate, so a pair compares only these.
    live_serves: &'a BTreeSet<&'a str>,
    /// The candidate legs it can route: carried, not expired, not on a
    /// credential it starts disabled.
    candidate_serves: &'a BTreeSet<&'a str>,
}

impl<'a> PairView<'a> {
    /// The live legs filed under `name`, the supply model a pair opens. Collected
    /// because the legs borrow the inventory, not this view.
    fn live_model_legs(&self, name: &str) -> Vec<&'a DeploymentInventory> {
        self.live
            .models
            .iter()
            .filter(|model| model.name.as_ref() == name)
            .flat_map(|model| model.deployments.iter())
            .collect()
    }

    /// The candidate legs filed under `name`.
    fn candidate_model_legs(&self, name: &str) -> Vec<&'a DeploymentInventory> {
        self.candidate
            .models
            .iter()
            .filter(|model| model.name.as_ref() == name)
            .flat_map(|model| model.deployments.iter())
            .collect()
    }

    /// The supply the slot serves through `pair`: the legs it names that the
    /// slot serves, or, when it names none, every served leg of its supply
    /// model. An empty list means the pair opens nothing today, so it is not a
    /// request name's supply at all.
    fn served_legs(&self, pair: &ModelUpgradeInventory) -> Vec<&'a DeploymentInventory> {
        match pair.supply_deployments.as_deref() {
            None => self
                .live_model_legs(pair.supply.as_str())
                .into_iter()
                .filter(|leg| self.live_serves.contains(leg.id.as_ref()))
                .collect(),
            Some(line) => line
                .iter()
                .filter(|id| self.live_serves.contains(id.as_ref()))
                .filter_map(|id| self.live_legs.get(id.as_ref()).copied())
                .collect(),
        }
    }

    /// The supply the slot serves through `pair`, as the tuples the candidate
    /// must still answer the name with.
    fn served_supplies(&self, pair: &ModelUpgradeInventory) -> Vec<Supply<'a>> {
        self.served_legs(pair).into_iter().map(Supply::of).collect()
    }

    /// Whether the slot serves at least one leg this pair opens.
    fn opens_in_live(&self, pair: &ModelUpgradeInventory) -> bool {
        !self.served_supplies(pair).is_empty()
    }
}

/// Whether the candidate still serves the supply `pair` opens today, judged on
/// the legs the slot serves through it. One surviving served leg is enough: a
/// pair that named two supply legs and lost one to its expiry still answers the
/// name with the other, so its removal explains no name. `false`, including
/// when the slot serves no leg through the pair, means the pair's removal
/// removed nothing the slot serves, and the names that leave with it are
/// explained by the same removals the leg check already weighs.
fn pair_supply_served(pair: &ModelUpgradeInventory, view: &PairView<'_>) -> bool {
    let served = view.served_supplies(pair);
    match pair.supply_deployments.as_deref() {
        // A pair that names no leg opens its supply model's whole list: the
        // candidate serves it while any leg it routes there states the supply
        // tuple of one the slot serves there. Any routable leg is not enough,
        // because an address-only change answers the name with another
        // endpoint.
        None => view
            .candidate_model_legs(pair.supply.as_str())
            .into_iter()
            .filter(|leg| view.candidate_serves.contains(leg.id.as_ref()))
            .any(|leg| served.iter().any(|supply| supply == &Supply::of(leg))),
        Some(line) => line
            .iter()
            .filter(|id| view.live_serves.contains(id.as_ref()))
            .any(|id| {
                match (
                    view.live_legs.get(id.as_ref()),
                    view.candidate_legs.get(id.as_ref()),
                ) {
                    (Some(live), Some(leg)) => {
                        view.candidate_serves.contains(id.as_ref())
                            && Supply::of(leg) == Supply::of(live)
                    }
                    _ => false,
                }
            }),
    }
}

/// The pair the candidate carries between the same request and supply names,
/// however it now opens them. A pair the candidate drops is absent here even
/// when the supply it opened survives.
fn carried_pair<'a>(
    pair: &ModelUpgradeInventory,
    candidate: &'a ConfigInventory,
) -> Option<&'a ModelUpgradeInventory> {
    candidate
        .model_upgrades
        .iter()
        .find(|kept| kept.request == pair.request && kept.supply == pair.supply)
}

/// Whether the candidate keeps `pair` and opens the same supply it opens in
/// `live`. A request name an upgrade pair serves may carry no leg of its own,
/// so the pair is the only statement of what answers that name: a candidate
/// that keeps the name but drops the pair while its supply is still served, or
/// carries the pair's named leg under the same id with another address,
/// upstream, credential, adapter, billing class or headers, or cannot route it,
/// answers the name with something the slot was not serving. Only the legs the
/// slot serves are compared: one past its expiry, on a disabled credential or
/// on a retired credential is left out of the candidate, and the pair owes
/// nothing for it. A named leg the candidate does not carry at all is not this
/// judgment either: the leg check already weighs its removal, and no pair can
/// open a leg that is gone.
fn pair_still_opens(pair: &ModelUpgradeInventory, view: &PairView<'_>) -> bool {
    let Some(kept) = carried_pair(pair, view.candidate) else {
        // A pair the candidate drops only explains a name leaving when the
        // supply it opened left too.
        return !pair_supply_served(pair, view);
    };
    let served = view.served_supplies(pair);
    if served.is_empty() {
        // The slot serves nothing through this pair, so the pair is not this
        // name's supply and this rule does not judge the name by it.
        return true;
    }
    let Some(line) = pair.supply_deployments.as_deref() else {
        let opens = |leg: &DeploymentInventory| {
            kept.supply_deployments
                .as_deref()
                .is_none_or(|ids| ids.iter().any(|id| id.as_ref() == leg.id.as_ref()))
        };
        // A pair that names no leg opens its supply model's whole list, and
        // the candidate must carry at least one of the served supplies under
        // the tuple the slot serves it by: any routable leg there answers the
        // name with another endpoint.
        return view
            .candidate_model_legs(pair.supply.as_str())
            .into_iter()
            .filter(|leg| opens(leg) && view.candidate_serves.contains(leg.id.as_ref()))
            .any(|leg| served.iter().any(|supply| supply == &Supply::of(leg)));
    };
    line.iter()
        .filter(|id| view.live_serves.contains(id.as_ref()))
        .all(|id| {
            let Some(live) = view.live_legs.get(id.as_ref()) else {
                return true;
            };
            let opened = kept
                .supply_deployments
                .as_deref()
                .is_none_or(|ids| ids.iter().any(|kept_id| kept_id.as_ref() == id.as_ref()));
            match view.candidate_legs.get(id.as_ref()) {
                // Not carried: the leg check owns whether that removal is
                // explained, and the pair cannot open a leg that is gone.
                None => true,
                Some(leg) => {
                    opened
                        && Supply::of(leg) == Supply::of(live)
                        && view.candidate_serves.contains(id.as_ref())
                }
            }
        })
}

/// Whether every supply leg the slot serves through `pair` left by a
/// declaration the site reviewed: parked under the supply model, or drawing on
/// a retired credential. A pair the slot serves nothing through opens no name,
/// so it explains no name leaving, and neither does a pair whose supply moved:
/// the candidate still routes that name, to another endpoint.
fn pair_supply_declared_gone(
    pair: &ModelUpgradeInventory,
    view: &PairView<'_>,
    parked: &ParkedLegs,
    retired: &RetireCredentials,
    now: SystemTime,
) -> Result<bool> {
    let legs = view.served_legs(pair);
    if legs.is_empty() {
        return Ok(false);
    }
    let supply_legs = view.live_model_legs(pair.supply.as_str());
    for leg in legs {
        if retired_leg(leg, retired) {
            continue;
        }
        // The sibling count matches the parked rule the supply model's own
        // legs are judged by: a wide entry may take every leg of the model on
        // that credential, a narrow one only when it is the only served leg.
        let siblings = supply_legs
            .iter()
            .filter(|other| {
                !expired(other, now) && other.credential.as_deref() == leg.credential.as_deref()
            })
            .count();
        if !parked_leg(parked, pair.supply.as_str(), leg, siblings)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Fail when the candidate drops a model, deployment or credential the active
/// slot serves, except a model the sweep named dead (its legs go with it).
pub(crate) fn check(root: &Path, slot: &str, candidate: &Path) -> Result<()> {
    let live_path = root.join(format!("llmux-{slot}.toml"));
    let live = load(&live_path, &format!("active slot {slot} configuration"))?;
    let candidate = load(candidate, "candidate configuration")?;
    let allowed = dead_models(root)?;
    let list = parked_legs(root)?;
    let retired = retire_credentials(root)?;
    let now = SystemTime::now();

    // A declaration explains only removals of supply the slot serves today. A
    // credential the slot no longer serves is a completed retirement: it
    // explains nothing, it must not block any later deploy or rollback, and it
    // must not sit there waiting to authorize a removal it never reviewed.
    // Report it, then carry on.
    let served_credentials = credential_ids(&live);
    for credential in retired.credentials() {
        if !served_credentials.contains(credential) {
            eprintln!(
                "llmux2-deploy: bin/retire-credentials.toml declares a credential the active slot {slot} no longer serves: {credential}; the completed retirement is inert"
            );
        }
    }

    let candidate_models = model_names(&candidate);
    let candidate_deployments = deployment_ids(&candidate);
    let candidate_credentials = credential_ids(&candidate);

    // The legs the slot no longer serves. They leave the comparison by name
    // rather than by silence: a reader can tell an expiry from an unexplained
    // drop in the deploy log.
    let expired_ids: BTreeSet<String> = live
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| expired(deployment, now))
        .map(|deployment| deployment.id.to_string())
        .collect();
    if !expired_ids.is_empty() {
        eprintln!(
            "llmux2-deploy: inventory guard left {} expired served leg(s) out of the removal check: {}",
            expired_ids.len(),
            sample(&expired_ids)
        );
    }

    let mut lost_models = BTreeSet::new();
    let mut lost_pairs = BTreeSet::new();
    let mut lost_deployments = deployment_ids(&live);
    // A credential the slot starts disabled serves no leg: routing has already
    // stopped every one of them, so a candidate that leaves them out removes
    // nothing the slot was serving. Its row stays in `served_credentials` above
    // and below, because deleting the row is still a removal no entry retired.
    let stopped: BTreeSet<&str> = live
        .credentials
        .iter()
        .filter(|(_, credential)| credential.disabled)
        .map(|(id, _)| id.as_ref())
        .collect();
    let stopped_ids: BTreeSet<String> = live
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| stopped_leg(deployment, &stopped))
        .map(|deployment| deployment.id.to_string())
        .collect();
    if !stopped_ids.is_empty() {
        eprintln!(
            "llmux2-deploy: inventory guard left {} served leg(s) on a disabled credential out of the removal check: {}",
            stopped_ids.len(),
            sample(&stopped_ids)
        );
    }
    // The legs that draw on a retired credential leave by the declaration, not
    // by silence: the id is removed here instead of later, so a model rule can
    // count them as explained.
    let retired_leg_ids: BTreeSet<String> = live
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| retired_leg(deployment, &retired))
        .map(|deployment| deployment.id.to_string())
        .collect();
    lost_deployments.retain(|id| {
        !candidate_deployments.contains(id)
            && !expired_ids.contains(id)
            && !stopped_ids.contains(id)
            && !retired_leg_ids.contains(id)
    });
    // A leg the candidate files under a new id or model name is the same supply
    // when its fields are unchanged and the copy can serve. Only then is the
    // missing id a renumbering; a class, header, upstream, credential or
    // adapter that differs, a copy past its expiry, or a copy on a credential
    // the candidate disables is another supply and stays lost.
    let candidate_stopped: BTreeSet<&str> = candidate
        .credentials
        .iter()
        .filter(|(_, credential)| credential.disabled)
        .map(|(id, _)| id.as_ref())
        .collect();
    let candidate_supplies = supplier(&candidate, &candidate_stopped, now);
    for model in &live.models {
        for deployment in &model.deployments {
            if supply_survives(&candidate_supplies, deployment) {
                lost_deployments.remove(deployment.id.as_ref());
            }
        }
    }
    // An upgrade pair answers its request name with supply filed under the
    // supply model, so a name the slot serves only through a pair has no leg of
    // its own the guard could compare. The pair's named legs are the statement
    // of that supply, by id, and only the ones the slot serves are compared.
    let live_legs = legs_by_id(&live);
    let candidate_legs = legs_by_id(&candidate);
    let live_serves: BTreeSet<&str> = live
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| {
            !expired(deployment, now)
                && !stopped_leg(deployment, &stopped)
                && !retired_leg(deployment, &retired)
        })
        .map(|deployment| deployment.id.as_ref())
        .collect();
    let candidate_serves: BTreeSet<&str> = candidate
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .filter(|deployment| {
            !expired(deployment, now) && !stopped_leg(deployment, &candidate_stopped)
        })
        .map(|deployment| deployment.id.as_ref())
        .collect();
    let pair_view = PairView {
        live: &live,
        candidate: &candidate,
        live_legs: &live_legs,
        candidate_legs: &candidate_legs,
        live_serves: &live_serves,
        candidate_serves: &candidate_serves,
    };
    let mut lost_credentials = served_credentials;
    lost_credentials.retain(|id| !candidate_credentials.contains(id) && !retired.contains(id));

    for model in &live.models {
        // How many legs that still serve each credential under this model: a
        // parked entry without `upstream_model` may only take the one leg when
        // it is the only one that credential still serves there.
        let mut served: BTreeMap<&str, usize> = BTreeMap::new();
        for deployment in &model.deployments {
            if !expired(deployment, now) {
                *served
                    .entry(deployment.credential.as_deref().unwrap_or(""))
                    .or_default() += 1;
            }
        }
        let parked: Vec<bool> = model
            .deployments
            .iter()
            .map(|deployment| {
                // An expired leg is explained by its expiry, not by the list,
                // and must not be counted as a sibling the entry would have to
                // narrow.
                if expired(deployment, now) {
                    return Ok(false);
                }
                let siblings = served
                    .get(deployment.credential.as_deref().unwrap_or(""))
                    .copied()
                    .unwrap_or(1);
                parked_leg(&list, &model.name, deployment, siblings)
            })
            .collect::<Result<Vec<bool>>>()?;
        // The parked list names this leg, so its absence is the decision the
        // list records, not supply the deploy lost.
        for (deployment, parked) in model.deployments.iter().zip(&parked) {
            if *parked {
                lost_deployments.remove(deployment.id.as_ref());
            }
        }
        // A name the slot answers only through an upgrade pair carries no leg
        // of its own: its own legs are retired, expired or on a credential the
        // slot starts disabled, and the pair is its whole supply. The pair's
        // named supply legs are then the inventory this name stands on, and a
        // candidate that loses them answers with a route the slot no longer
        // serves -- silently, because no leg of this model would show it.
        let pairs: Vec<&ModelUpgradeInventory> = live
            .model_upgrades
            .iter()
            .filter(|pair| pair.request == model.name.as_ref())
            .collect();
        let own_legs_served = model.deployments.iter().any(|deployment| {
            !expired(deployment, now)
                && !stopped_leg(deployment, &stopped)
                && !retired_leg(deployment, &retired)
        });
        // The name is a route the slot answers only through a pair while the
        // slot serves at least one leg that pair opens. A pair left with none
        // -- every named leg expired, on a disabled credential or retired --
        // is not this name's supply, so this rule does not judge the name by
        // it.
        let pair_answers_name =
            !own_legs_served && pairs.iter().any(|pair| pair_view.opens_in_live(pair));
        // Only a pair the slot serves a leg through can testify for the name:
        // a retained pair whose only leg is past its expiry opens nothing, so
        // it must not answer for a name an active pair opens and no longer
        // serves.
        let answered: Vec<&ModelUpgradeInventory> = pairs
            .iter()
            .copied()
            .filter(|pair| pair_view.opens_in_live(pair))
            .collect();
        let pair_opens = answered
            .iter()
            .any(|pair| pair_still_opens(pair, &pair_view));
        if candidate_models.contains(model.name.as_ref()) {
            // The row alone is not the route: a candidate that keeps the name
            // but answers it with another supply -- the pair dropped while
            // that supply is still served, or the named leg's address changed
            // -- answers with something the slot was not serving.
            if pair_answers_name && !pair_opens {
                for pair in &answered {
                    lost_pairs.insert(format!("{} -> {}", pair.request, pair.supply));
                }
            }
            continue;
        }
        // The sweep named this model dead, every leg it had is parked, expired,
        // on a retired credential or carried by the candidate under another
        // id, so the importer drops it and its legs on purpose. A model with no
        // leg is never explained by the parked list.
        let every_leg_explained = !model.deployments.is_empty()
            && model
                .deployments
                .iter()
                .zip(&parked)
                .all(|(deployment, parked)| {
                    *parked
                        || expired(deployment, now)
                        || stopped_leg(deployment, &stopped)
                        || retired_leg(deployment, &retired)
                        || supply_survives(&candidate_supplies, deployment)
                });
        // The name stood on the pair, and no declaration explains the pair
        // leaving: a pair the candidate keeps without the row, a pair it drops
        // while the supply answers elsewhere, or a pair whose supply the
        // candidate moved to another endpoint. Only a supply the parked list or
        // a retired credential names lets the name leave with it, and the
        // request row's own legs -- expired or parked -- explain the row only
        // while the pair that opened it is explained too.
        let mut pair_unexplained = false;
        if pair_answers_name {
            for pair in &answered {
                let kept = carried_pair(pair, &candidate).is_some();
                let supply_dead = allowed.iter().any(|name| name.as_str() == &*pair.supply);
                if kept
                    || pair_supply_served(pair, &pair_view)
                    || !(supply_dead
                        || pair_supply_declared_gone(pair, &pair_view, &list, &retired, now)?)
                {
                    pair_unexplained = true;
                }
            }
        }
        if allowed.contains(model.name.as_ref()) {
            for deployment in &model.deployments {
                lost_deployments.remove(deployment.id.as_ref());
            }
        } else if pair_unexplained {
            lost_models.insert(model.name.to_string());
        } else if every_leg_explained {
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
    if let Some(part) = describe(
        "upgrade pairs that no longer open their request name",
        &lost_pairs,
    ) {
        parts.push(part);
    }
    if parts.is_empty() {
        return Ok(());
    }
    Err(format!(
        "candidate drops inventory the active slot serves; a deploy may only remove a model the sweep named in dead-models.json, a leg the site parked in bin/parked-legs.toml, a leg of a credential the site retired in bin/retire-credentials.toml, or a leg the candidate already carries under another id, and may not remove a credential no entry retired. An upgrade pair's request name is inventory too: while the candidate still serves the supply the pair opens, the candidate must carry the same pair opening it:\n  {}",
        parts.join("\n  ")
    )
    .into())
}

/// The real serving slot the box wrote on 2026-12-28, read from the committed
/// fixture instead of a copy so a drift in that file shows up here.
#[cfg(test)]
pub(crate) fn real_serving_slot() -> String {
    fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/real-20261228/llmux-a.toml"
    ))
    .expect("the committed real serving fixture is readable")
}

/// Drop every block a retired credential owns from a configuration's text: its
/// `[[credentials]]` row with its subtables, every `[[models.deployments]]` that
/// draws on it, and every `[[models]]` left with no leg. Everything else stays
/// byte for byte, which is what a regeneration that no longer carries the
/// supply writes. Text surgery rather than a parsed re-emit, because the
/// fixture is the box's own bytes and the test has to name exactly which block
/// left.
#[cfg(test)]
pub(crate) fn drop_credential(text: &str, credential: &str) -> String {
    let retired_row = format!("id = \"{credential}\"");
    let retired_leg = format!("credential = \"{credential}\"");
    let lines: Vec<&str> = text.split_inclusive('\n').collect();

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Credential,
        Model,
        Deployment,
        Other,
    }

    // Where each block starts. A single-bracket `[server]` or `[routing]` line
    // is a top-level block of its own, so a model block never swallows it.
    let mut starts: Vec<(usize, Kind)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let kind = if line.starts_with("[[credentials]]") {
            Kind::Credential
        } else if line.starts_with("[[models]]") {
            Kind::Model
        } else if line.starts_with("[[models.deployments]]") {
            Kind::Deployment
        } else if line.starts_with("[[")
            || line.starts_with("[server]")
            || line.starts_with("[routing]")
        {
            Kind::Other
        } else {
            continue;
        };
        starts.push((index, kind));
    }
    let end_of = |position: usize| {
        starts
            .get(position + 1)
            .map_or(lines.len(), |(index, _)| *index)
    };
    // The block a model ends at is the next block above its legs: a model
    // block holds its `[[models]]` line, its sub-tables and its leg blocks,
    // so a leg start does not end it.
    let model_end_of = |position: usize| {
        starts
            .iter()
            .skip(position + 1)
            .find(|(_, kind)| *kind != Kind::Deployment)
            .map_or(lines.len(), |(index, _)| *index)
    };
    let holds = |start: usize, end: usize, needle: &str| {
        lines[start..end].iter().any(|line| line.trim() == needle)
    };

    let mut dropped = vec![false; lines.len()];
    let mut dropped_deployment = vec![false; starts.len()];
    for (position, (start, kind)) in starts.iter().copied().enumerate() {
        if kind == Kind::Deployment && holds(start, end_of(position), &retired_leg) {
            dropped_deployment[position] = true;
            dropped[start..end_of(position)].fill(true);
        }
        if kind == Kind::Credential && holds(start, end_of(position), &retired_row) {
            dropped[start..end_of(position)].fill(true);
        }
    }
    for (position, (start, kind)) in starts.iter().copied().enumerate() {
        if kind != Kind::Model {
            continue;
        }
        let end = model_end_of(position);
        // The deployment blocks inside this model, which are its legs.
        let mut legs = starts
            .iter()
            .enumerate()
            .skip(position + 1)
            .take_while(|(_, (index, _))| *index < end)
            .filter(|(_, (_, kind))| *kind == Kind::Deployment);
        let Some(first) = legs.next() else {
            continue;
        };
        if std::iter::once(first)
            .chain(legs)
            .all(|(index, _)| dropped_deployment[index])
        {
            dropped[start..end].fill(true);
        }
    }

    let kept: String = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !dropped[*index])
        .map(|(_, line)| *line)
        .collect();
    kept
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

    /// The credential the parked legs draw on, and every config in this
    /// module carries it: a parked entry names the supply as model plus
    /// credential, so a leg without a credential could not be parked.
    const PARKED_CREDENTIAL: &str = "upstream-parked";

    fn head() -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n[[credentials]]\nkind = \"api_key\"\n\
             id = \"{PARKED_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n"
        )
    }

    fn served() -> String {
        format!(
            "{}[[models]]\nname = \"test-model\"\n\
             [[models.deployments]]\nid = \"test-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n",
            head()
        )
    }

    /// A candidate that is still a configuration the gateway loads, with the
    /// served model gone: the removal the evidence has to explain.
    fn without_served() -> String {
        format!(
            "{}[[models]]\nname = \"other-model\"\n\
             [[models.deployments]]\nid = \"other-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n",
            head()
        )
    }

    /// A second credential: a leg that moved to another credential states
    /// another supply, which the S1 controls pin.
    const OTHER_CREDENTIAL: &str = "upstream-other";

    /// Two credential rows and nothing else, so a leg can name either one.
    fn two_credentials_head() -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{PARKED_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{OTHER_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n"
        )
    }

    /// The same two credential rows with the parked credential started
    /// disabled: routing skips every leg on it, so the live slot serves none
    /// of them.
    fn head_with_disabled_credential() -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{PARKED_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\
             disabled = true\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{OTHER_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n"
        )
    }

    /// A candidate that keeps both credential rows and serves one leg on the
    /// other credential: the model that drew only on the first credential left.
    fn without_test_model() -> String {
        two_credentials_head()
            + &model_with_legs(
                "keep-model",
                &[leg_of(
                    "keep-leg",
                    "gpt-5-mini",
                    OTHER_CREDENTIAL,
                    "free",
                    "aicode-consumers",
                )],
            )
    }

    /// A candidate that kept the other credential row and one leg on it: a
    /// configuration the gateway loads, with the parked credential gone.
    fn other_credential_only() -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{OTHER_CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n"
        ) + &model_with_legs(
            "keep-model",
            &[leg_of(
                "keep-leg",
                "gpt-5-mini",
                OTHER_CREDENTIAL,
                "free",
                "aicode-consumers",
            )],
        )
    }

    /// One model carrying the legs a candidate may renumber.
    fn model_with_legs(name: &str, legs: &[String]) -> String {
        let mut text = format!("[[models]]\nname = \"{name}\"\n");
        for leg in legs {
            text.push_str(leg);
        }
        text
    }

    /// One leg stating every part of its supply: address, upstream model,
    /// credential, billing class and one custom header.
    fn leg_of(id: &str, upstream: &str, credential: &str, billing: &str, project: &str) -> String {
        format!(
            "[[models.deployments]]\nid = \"{id}\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"{upstream}\"\n\
             credential = \"{credential}\"\n\
             billing = \"{billing}\"\n\
             headers = {{ x-llmux-project = \"{project}\" }}\n"
        )
    }

    /// The one supply these tests renumber, written under `id`.
    fn supply_leg(id: &str) -> String {
        leg_of(
            id,
            "gpt-5-mini",
            PARKED_CREDENTIAL,
            "free",
            "aicode-consumers",
        )
    }

    /// The M11 shape: same model, leg and credential ids, one billing class
    /// flipped. A kept id is identity only, so the guard must pass and leave
    /// the class change to the billing gate.
    #[test]
    fn the_guard_compares_identity_and_not_a_billing_class() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            served().replace("billing = \"free\"", "billing = \"billed\""),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a billing flip keeps every id and is not an inventory drop");
    }

    /// Write the served file these S1 tests start from: two credentials and
    /// one model whose single leg is the supply a candidate may renumber.
    fn renumbered_slot(dir: &Dir) -> PathBuf {
        let live =
            two_credentials_head() + &model_with_legs("test-model", &[supply_leg("test-leg-1")]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        dir.0.join("llmux-a.toml")
    }

    /// S1: regeneration writes deployment ids as per-run positions, so a leg
    /// the candidate files under a new id is the same supply, not a loss.
    #[test]
    fn a_renumbered_supply_is_not_a_loss() {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs("test-model", &[supply_leg("test-leg-2")]),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the candidate carries the same supply under another id");
    }

    /// S1: the match is on the supply, not on the model name either. The real
    /// candidate files `alibaba-e521-glm-5-2` under `vibe/zai-glm-5-2`.
    #[test]
    fn a_supply_carried_under_another_model_name_is_not_a_loss() {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs("other-model", &[supply_leg("test-leg-2")]),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the model went but every supply it served is still in the candidate");
    }

    /// S1 explains a missing leg by supply survival, so the surviving copy has
    /// to be one the candidate can actually serve. A copy past its effective
    /// expiry is not: routing drops it, so the slot's active leg is gone.
    #[test]
    fn an_expired_replacement_does_not_explain_a_removed_leg() {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head()
                + &model_with_legs(
                    "test-model",
                    &[supply_leg("test-leg-2")
                        + "free_until = 2000-01-01T00:00:00Z\nfree_until_source = \"expiration_date\"\n"],
                ),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("test-leg-1"),
            "the served leg must be named: {error}"
        );
        assert!(
            error.contains("deployments dropped"),
            "the refusal must be a leg loss: {error}"
        );
    }

    /// The same for a credential the candidate itself starts disabled: the
    /// copy exists in the file but routing skips every leg on that credential.
    #[test]
    fn a_replacement_on_a_credential_the_candidate_disables_does_not_explain_a_removed_leg() {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            head_with_disabled_credential()
                + &model_with_legs("test-model", &[supply_leg("test-leg-2")]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("test-leg-1"),
            "the served leg must be named: {error}"
        );
        assert!(
            error.contains("deployments dropped"),
            "the refusal must be a leg loss: {error}"
        );
    }

    /// An anonymous leg states no credential, so its adapter is part of who
    /// answers: `openai_compat` posts to `/chat/completions` and
    /// `openai_responses` to `/responses`. Two such legs are not one supply.
    fn anonymous_leg(id: &str, provider: &str) -> String {
        format!(
            "[[models.deployments]]\nid = \"{id}\"\n\
             auth = \"none\"\nprovider = \"{provider}\"\n\
             base_url = \"https://api.example.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             billing = \"free\"\n\
             headers = {{ x-llmux-project = \"aicode-consumers\" }}\n"
        )
    }

    #[test]
    fn an_anonymous_replacement_on_another_adapter_is_still_a_loss() {
        let dir = Dir::new();
        let live = head()
            + &model_with_legs(
                "test-model",
                &[anonymous_leg("test-leg-1", "openai_compat")],
            );
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            head()
                + &model_with_legs(
                    "test-model",
                    &[anonymous_leg("test-leg-2", "openai_responses")],
                ),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("test-leg-1"),
            "the served leg must be named: {error}"
        );
    }

    /// The four controls: a renumbering explains a missing id only while the
    /// supply is unchanged. A class, a header, an upstream model or a
    /// credential that differs is another supply, so the served supply is gone
    /// and the guard must still refuse. Each case also proves its own
    /// baseline, so a control cannot pass because the renumbering itself is
    /// refused.
    fn assert_renumbered_candidate_lost(test: &str, changed: String) {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs("test-model", &[changed]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("test-leg-1"),
            "{test}: the lost leg must be named: {error}"
        );
        assert!(
            error.contains("deployments dropped"),
            "{test}: the refusal must be a leg loss: {error}"
        );
    }

    /// The baseline each control needs: the same renumbering with the supply
    /// unchanged passes, so the change below is what the guard refuses.
    fn assert_unchanged_renumbering_passes() {
        let dir = Dir::new();
        renumbered_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs("test-model", &[supply_leg("test-leg-2")]),
        )
        .unwrap();
        check(&dir.0, "a", &candidate).expect("the unchanged supply is carried");
    }

    #[test]
    fn a_renumbered_supply_that_changed_its_billing_is_still_a_loss() {
        assert_unchanged_renumbering_passes();
        assert_renumbered_candidate_lost(
            "billing",
            leg_of(
                "test-leg-2",
                "gpt-5-mini",
                PARKED_CREDENTIAL,
                "billed",
                "aicode-consumers",
            ),
        );
    }

    #[test]
    fn a_renumbered_supply_that_changed_its_headers_is_still_a_loss() {
        assert_unchanged_renumbering_passes();
        assert_renumbered_candidate_lost(
            "headers",
            supply_leg("test-leg-2").replace(
                "headers = { x-llmux-project = \"aicode-consumers\" }",
                "headers = { x-llmux-project = \"aicode-consumers\", x-llmux-trace = \"1\" }",
            ),
        );
    }

    #[test]
    fn a_renumbered_supply_that_changed_its_upstream_is_still_a_loss() {
        assert_unchanged_renumbering_passes();
        assert_renumbered_candidate_lost(
            "upstream",
            leg_of(
                "test-leg-2",
                "gpt-5.4-mini",
                PARKED_CREDENTIAL,
                "free",
                "aicode-consumers",
            ),
        );
    }

    #[test]
    fn a_renumbered_supply_that_changed_its_credential_is_still_a_loss() {
        assert_unchanged_renumbering_passes();
        assert_renumbered_candidate_lost(
            "credential",
            leg_of(
                "test-leg-2",
                "gpt-5-mini",
                OTHER_CREDENTIAL,
                "free",
                "aicode-consumers",
            ),
        );
    }

    /// S2: a credential the live slot starts disabled serves no leg through
    /// routing, so a candidate that leaves its leg out loses no supply. The
    /// judgment is the importer's own `credential_stopped`
    /// (`crates/llmux-import/src/regen_guard.rs`), reused rather than restated.
    #[test]
    fn a_disabled_credential_no_longer_serves_its_leg() {
        let dir = Dir::new();
        let live = head_with_disabled_credential()
            + &model_with_legs("test-model", &[supply_leg("test-leg-1")]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_test_model()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a leg on a disabled credential is not supply the slot serves");
    }

    /// The baseline the S2 rule needs: the same removal on a credential the
    /// slot serves is still a loss, so the rule cannot be passing everything.
    #[test]
    fn an_active_credential_losing_its_leg_is_still_a_loss() {
        let dir = Dir::new();
        let live =
            two_credentials_head() + &model_with_legs("test-model", &[supply_leg("test-leg-1")]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_test_model()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("test-leg-1"),
            "the lost leg must be named: {error}"
        );
        assert!(
            error.contains("deployments dropped"),
            "the refusal must be a leg loss: {error}"
        );
        assert!(
            error.contains("test-model"),
            "the model left with no leg was dropped too: {error}"
        );
    }

    /// S2 excuses only the leg. Routing may start a credential disabled, but
    /// deleting its row is a removal no entry retired, so the guard still
    /// refuses it.
    #[test]
    fn a_disabled_credential_row_still_may_not_disappear() {
        let dir = Dir::new();
        let live = head_with_disabled_credential()
            + &model_with_legs("test-model", &[supply_leg("test-leg-1")]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, other_credential_only()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("credentials dropped"),
            "the row removal must be refused: {error}"
        );
        assert!(
            error.contains(PARKED_CREDENTIAL),
            "the dropped row must be named: {error}"
        );
    }

    #[test]
    fn a_nonempty_dead_list_without_sweep_evidence_cannot_explain_a_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
        fs::write(
            dir.0.join("dead-models.json"),
            r#"{"schema_version": 1, "models": ["test-model"]}"#,
        )
        .unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_served()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("run_id"), "{error}");
    }

    #[test]
    fn a_bare_model_list_cannot_explain_a_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
        fs::write(dir.0.join("dead-models.json"), "[\"test-model\"]").unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_served()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("bare model list"), "{error}");
    }

    #[test]
    fn a_swept_model_with_run_evidence_may_be_removed() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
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
        fs::write(&candidate, without_served()).unwrap();
        check(&dir.0, "a", &candidate).expect("the sweep's own evidence explains the removal");
    }

    /// Two legs under one model, one of which the site parked.
    fn two_legs() -> String {
        format!(
            "{}[[models]]\nname = \"test-model\"\n\
             [[models.deployments]]\nid = \"test-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n\
             [[models.deployments]]\nid = \"parked-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5.4-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n",
            head()
        )
    }

    /// The same model with the parked leg gone: the candidate a prune writes.
    fn one_leg_left() -> String {
        format!(
            "{}[[models]]\nname = \"test-model\"\n\
             [[models.deployments]]\nid = \"test-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n",
            head()
        )
    }

    /// Two legs on one credential where the second has already stopped
    /// serving: the shape the released list parks first. The expired leg is
    /// still written in the served file, as the box's annex leg was, but
    /// regeneration writes no candidate for it.
    fn two_legs_one_expired() -> String {
        format!(
            "{}[[models]]\nname = \"test-model\"\n\
             [[models.deployments]]\nid = \"test-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n\
             [[models.deployments]]\nid = \"annex-leg\"\n\
             base_url = \"https://api.openai.com/v1\"\n\
             upstream_model = \"gpt-5.4-mini\"\n\
             credential = \"{PARKED_CREDENTIAL}\"\nbilling = \"free\"\n\
             expires_at = 2000-01-01T00:00:00Z\n",
            head()
        )
    }

    fn parked_doc(entries: &[(&str, &str, &str, &str)]) -> String {
        let mut text = String::from("schema_version = 1\n");
        for (deployment, model, credential, upstream) in entries {
            text.push_str(&format!(
                "\n[[parked]]\ndeployment = \"{deployment}\"\nmodel = \"{model}\"\n\
                credential = \"{credential}\"\n"
            ));
            // An empty upstream writes a wide entry: it parks every supply
            // that credential serves under the model.
            if !upstream.is_empty() {
                text.push_str(&format!("upstream_model = \"{upstream}\"\n"));
            }
            text.push_str(
                "reason = \"regeneration_flips_billing_free_to_billed\"\n\
                 evidence_date = \"2026-12-28\"\n",
            );
        }
        text
    }

    /// Write the list the way the release installs it: the bytes and the hash
    /// of those bytes beside them, which the guard proves before reading.
    fn write_parked(dir: &Dir, text: &str) -> PathBuf {
        fs::create_dir_all(dir.0.join("bin")).unwrap();
        let path = dir.0.join("bin/parked-legs.toml");
        fs::write(&path, text).unwrap();
        let hash = crate::file_sha256(&path).unwrap();
        fs::write(
            dir.0.join("bin/parked-legs.toml.sha256"),
            format!("{hash}\n"),
        )
        .unwrap();
        path
    }

    /// The one served leg a one-model export yields: model name, deployment
    /// id, credential.
    fn only_leg(path: &Path) -> (String, String, String) {
        let inventory = ConfigInventory::load(path).unwrap();
        let model = inventory
            .models
            .iter()
            .find(|model| model.name.as_ref() != "*")
            .expect("the export yields one model");
        let deployment = model
            .deployments
            .first()
            .expect("the export yields one leg");
        (
            model.name.to_string(),
            deployment.id.to_string(),
            deployment
                .credential
                .as_ref()
                .expect("the leg draws on a credential")
                .to_string(),
        )
    }

    #[test]
    fn a_parked_leg_explains_its_own_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[(
                "parked-leg",
                "test-model",
                "upstream-parked",
                "gpt-5.4-mini",
            )]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the parked list names this leg, so its removal is reviewed");
    }

    /// The 2026-12-28 blocking shape: one credential serves two legs under
    /// one model, one of them already expired. The wide entry parks the leg
    /// that still serves, and the candidate carries only that leg. The expired
    /// leg is neither a sibling the entry must narrow nor supply the deploy
    /// lost.
    #[test]
    fn an_expired_sibling_and_its_absence_do_not_block_a_wide_entry() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs_one_expired()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[("test-leg", "test-model", "upstream-parked", "")]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("an expired leg is not a sibling and its absence loses no served supply");
    }

    /// The same configuration with two legs that still serve: the wide entry
    /// would take the second one too, so the guard must still refuse. Without
    /// this case the expiry filter could quietly loosen the sibling rule.
    #[test]
    fn a_wide_entry_still_refuses_two_unexpired_legs() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[("parked-leg", "test-model", "upstream-parked", "")]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("carries 2 legs there"), "{error}");
    }

    #[test]
    fn a_model_whose_every_leg_is_parked_or_expired_may_leave() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs_one_expired()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[("test-leg", "test-model", "upstream-parked", "")]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_served()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the parked leg goes with the list and the expired one with its expiry");
    }

    #[test]
    fn a_parked_list_without_its_released_hash_stops_the_guard() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[(
                "parked-leg",
                "test-model",
                "upstream-parked",
                "gpt-5.4-mini",
            )]),
        );
        fs::remove_file(dir.0.join("bin/parked-legs.toml.sha256")).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("no released parked-legs hash"), "{error}");
    }

    #[test]
    fn a_parked_list_edited_after_the_release_stops_the_guard() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        let path = write_parked(
            &dir,
            &parked_doc(&[(
                "parked-leg",
                "test-model",
                "upstream-parked",
                "gpt-5.4-mini",
            )]),
        );
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("\n# a local edit the release never shipped\n");
        fs::write(&path, text).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("is not the released file"), "{error}");
    }

    /// The acceptance case at the gate, with the released importer writing
    /// both candidates: parking a supply and deleting its entry is one step,
    /// and the next regeneration carries the leg again. The import layer is
    /// tested separately; here the deploy guard decides whether the candidate
    /// may replace what the slot serves.
    #[test]
    fn a_deleted_entry_returns_the_leg_to_the_next_candidate() {
        const EXPORT: &str = r#"{
          "providerConnections": [
            {"id": "one", "provider": "openai", "authType": "apikey", "apiKey": "synthetic-one-key", "priority": 0}
          ],
          "combos": [
            {"name": "one-model", "strategy": "priority", "models": ["openai/gpt-one"]}
          ],
          "apiKeys": [{"id": "client", "key": "synthetic-client-key", "isActive": true}]
        }"#;
        let dir = Dir::new();
        let first = dir.0.join("llmux-next.toml");
        llmux_import::import(EXPORT, &first, None).expect("the export imports");
        fs::write(
            dir.0.join("llmux-a.toml"),
            fs::read_to_string(&first).unwrap(),
        )
        .unwrap();
        let (model, id, credential) = only_leg(&first);

        // Park the leg: the next candidate leaves it out, and the guard accepts
        // the drop because the released list names the supply.
        let list = write_parked(
            &dir,
            &parked_doc(&[(id.as_str(), model.as_str(), credential.as_str(), "")]),
        );
        let parked = dir.0.join("llmux-parked.toml");
        llmux_import::import_with_options(
            EXPORT,
            &parked,
            None,
            &llmux_import::ImportOptions {
                parked_legs: Some(&list),
                ..Default::default()
            },
        )
        .expect("the list parks the leg");
        assert!(
            !deployment_ids(&ConfigInventory::load(&parked).unwrap()).contains(&id),
            "the parked leg left the candidate"
        );
        check(&dir.0, "a", &parked).expect("the list explains the removal");

        // The parked candidate is what the slot serves next.
        fs::write(
            dir.0.join("llmux-a.toml"),
            fs::read_to_string(&parked).unwrap(),
        )
        .unwrap();

        // Unpark: delete the entry, and the next regeneration carries the leg.
        let list = write_parked(&dir, "schema_version = 1\n");
        let restored = dir.0.join("llmux-unparked.toml");
        llmux_import::import_with_options(
            EXPORT,
            &restored,
            None,
            &llmux_import::ImportOptions {
                parked_legs: Some(&list),
                ..Default::default()
            },
        )
        .expect("an empty list parks nothing");
        assert!(
            deployment_ids(&ConfigInventory::load(&restored).unwrap()).contains(&id),
            "the deleted entry puts the leg back in the next candidate"
        );
        check(&dir.0, "a", &restored).expect("an addition is always allowed");
    }

    #[test]
    fn a_model_whose_every_leg_is_parked_may_leave_with_them() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[("test-leg", "test-model", "upstream-parked", "gpt-5-mini")]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_served()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("every leg of the dropped model is parked, so the model goes with them");
    }

    #[test]
    fn a_parked_leg_still_missing_from_the_candidate_is_not_an_error() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), one_leg_left()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[(
                "parked-leg",
                "test-model",
                "upstream-parked",
                "gpt-5.4-mini",
            )]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        check(&dir.0, "a", &candidate).expect("nothing was removed");
    }

    #[test]
    fn a_parked_list_that_names_another_leg_explains_nothing() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[(
                "some-other-leg",
                "test-model",
                "upstream-parked",
                "gpt-5-other",
            )]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("parked-leg"), "{error}");
    }

    #[test]
    fn a_malformed_parked_file_stops_the_guard_instead_of_reading_empty() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_legs()).unwrap();
        write_parked(
            &dir,
            "schema_version = 1\n[[parked]]\ndeployment = \"parked-leg\"\nmodel = \"test-model\"\n",
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, one_leg_left()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("credential"), "{error}");
    }

    /// The shape of the 2026-12-25 stop: one credential whose regeneration
    /// would carry 70 legs at a class the served slot does not have. `billing`
    /// is the class this file writes; the parked list names every leg. As on
    /// the box, each of the 70 is its own model serving one upstream on that
    /// shared credential.
    fn seventy_legs(billing: &str) -> String {
        let mut text = format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"{SEVENTY_CREDENTIAL}\"\n\
             provider = \"openai\"\nkey = \"test\"\n"
        );
        for index in 0..70 {
            let id = format!("mistral-{index}-1");
            let model = format!("mistral-model-{index}");
            let upstream = format!("mistral-leg-{index}");
            text.push_str(&format!(
                "\n[[models]]\nname = \"{model}\"\naliases = []\n\
                 [[models.deployments]]\nid = \"{id}\"\n\
                 base_url = \"https://api.mistral.ai/v1\"\n\
                 upstream_model = \"{upstream}\"\n\
                 credential = \"{SEVENTY_CREDENTIAL}\"\n\
                 billing = \"{billing}\"\n"
            ));
        }
        text
    }

    const SEVENTY_CREDENTIAL: &str = "upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2";

    fn parked_seventy() -> String {
        let mut text = String::from("schema_version = 1\n");
        for index in 0..70 {
            let id = format!("mistral-{index}-1");
            let model = format!("mistral-model-{index}");
            text.push_str(&format!(
                "\n[[parked]]\ndeployment = \"{id}\"\nmodel = \"{model}\"\n\
                 credential = \"{SEVENTY_CREDENTIAL}\"\n\
                 reason = \"regeneration_flips_billing_free_to_billed\"\n\
                 evidence_date = \"2026-12-28\"\n"
            ));
        }
        text
    }

    #[test]
    fn seventy_parked_legs_pass_the_guard_together() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), seventy_legs("free")).unwrap();
        write_parked(&dir, &parked_seventy());
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
             [[credentials]]\nkind = \"api_key\"\n\
             id = \"upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2\"\n\
             provider = \"openai\"\nkey = \"test\"\n\n\
             [[models]]\nname = \"other-model\"\naliases = []\n\n\
             [[models.deployments]]\nid = \"other-leg\"\n\
             base_url = \"https://api.mistral.ai/v1\"\n\
             upstream_model = \"other\"\n\
             credential = \"upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2\"\n\
             billing = \"free\"\n",
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the parked list explains all 70 legs, so the regeneration deploys");
    }

    #[test]
    fn an_empty_list_needs_no_evidence() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), served()).unwrap();
        fs::write(dir.0.join("dead-models.json"), "[]").unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, served()).unwrap();
        check(&dir.0, "a", &candidate).expect("nothing removed, nothing to explain");
    }

    // --- The retired-credential declaration -------------------------------

    /// The credential the site retires with this release: 312 legs, 13 models
    /// that lose their last leg with it, and its own row.
    const RETIRED: &str = "omniroute-fallback";

    /// Write the declaration the way the release installs it: the bytes and
    /// the hash of those bytes beside them.
    fn write_retired(dir: &Dir, text: &str) -> PathBuf {
        fs::create_dir_all(dir.0.join("bin")).unwrap();
        let path = dir.0.join("bin/retire-credentials.toml");
        fs::write(&path, text).unwrap();
        let hash = crate::file_sha256(&path).unwrap();
        fs::write(
            dir.0.join("bin/retire-credentials.toml.sha256"),
            format!("{hash}\n"),
        )
        .unwrap();
        path
    }

    /// The declaration this release ships, the bytes the guard will read on
    /// the box.
    fn released_declaration() -> String {
        fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/retire-credentials.toml"
        ))
        .expect("the released declaration is committed")
    }

    fn retire_doc(entries: &[(&str, &str, &str)]) -> String {
        let mut text = String::from("schema_version = 1\n");
        for (credential, reason, evidence_date) in entries {
            text.push_str(&format!(
                "\n[[retire]]\ncredential = \"{credential}\"\nreason = \"{reason}\"\n\
                 evidence_date = \"{evidence_date}\"\n"
            ));
        }
        text
    }

    fn retirement(credential: &str) -> String {
        retire_doc(&[(credential, "site_retires_the_whole_supply", "2026-12-29")])
    }

    /// The serving slot and the candidate a regeneration writes once it no
    /// longer carries the retired credential. The bytes go in unchanged: the
    /// inventory guard reads them with `ConfigInventory`, which validates
    /// identity and never resolves a secret or reads an account, so the
    /// fixture needs no marker substitution here.
    fn retired_pair(dir: &Dir) -> (PathBuf, PathBuf) {
        let live = real_serving_slot();
        fs::write(dir.0.join("llmux-a.toml"), &live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, drop_credential(&live, RETIRED)).unwrap();
        (dir.0.join("llmux-a.toml"), candidate)
    }

    /// What the transform itself removed, measured on the parsed documents:
    /// the assertion that catches a drift in the fixture before a test
    /// explains a removal it never made.
    fn measured_removal(served: &Path, candidate: &Path) -> (usize, usize, usize) {
        let served = ConfigInventory::load(served).unwrap();
        let candidate = ConfigInventory::load(candidate).unwrap();
        let legs = deployment_ids(&served)
            .difference(&deployment_ids(&candidate))
            .count();
        let models = model_names(&served)
            .difference(&model_names(&candidate))
            .count();
        let credentials = credential_ids(&served)
            .difference(&credential_ids(&candidate))
            .count();
        (legs, models, credentials)
    }

    /// T1a: the candidate a regeneration writes once the credential is gone,
    /// with no released declaration installed: the guard refuses the drop and
    /// names what it lost.
    #[test]
    fn a_retired_credential_is_refused_without_a_released_declaration() {
        let dir = Dir::new();
        let (_, candidate) = retired_pair(&dir);
        let touched = measured_removal(&dir.0.join("llmux-a.toml"), &candidate);
        assert_eq!(
            touched,
            (312, 13, 1),
            "the fixture carries 312 legs, 13 models and 1 row on {RETIRED}"
        );
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        println!("T1a refusal:\n{error}");
        assert!(error.contains(RETIRED), "{error}");
        assert!(error.contains("credentials dropped"), "{error}");
        assert!(error.contains("312"), "{error}");
        assert!(error.contains("13"), "{error}");
    }

    /// T1b: the same candidate with this release's own declaration and its
    /// hash: the guard accepts it, and names no loss.
    #[test]
    fn a_released_declaration_explains_the_whole_retired_supply() {
        let dir = Dir::new();
        let (_, candidate) = retired_pair(&dir);
        let declaration = released_declaration();
        let retired = retire_credentials(&dir.0).unwrap();
        assert!(
            retired.is_empty(),
            "no declaration before the release ships"
        );
        write_retired(&dir, &declaration);
        check(&dir.0, "a", &candidate)
            .expect("the released declaration explains every leg and model it owns");
        println!("T1b: the guard accepted the dropped supply by the released declaration");
    }

    /// The removed names, read from the documents rather than from the text, so
    /// the assertion is about the fixture and not about the transform. The
    /// catch-all, the models that only this credential reached, and the ten
    /// legs the credential serves under ids without its prefix all leave.
    #[test]
    fn the_retired_supply_is_matched_on_the_credential_and_not_on_a_name_prefix() {
        let dir = Dir::new();
        let (live, candidate) = retired_pair(&dir);
        let served = ConfigInventory::load(&live).unwrap();
        let next = ConfigInventory::load(&candidate).unwrap();
        let lost_models: BTreeSet<String> = model_names(&served)
            .difference(&model_names(&next))
            .cloned()
            .collect();
        let lost_legs: BTreeSet<String> = deployment_ids(&served)
            .difference(&deployment_ids(&next))
            .cloned()
            .collect();
        assert_eq!(lost_models.len(), 13, "{lost_models:?}");
        for name in ["*", "gemini-2.5-flash", "gemini-2.5-pro", "gpt-6-astra"] {
            assert!(lost_models.contains(name), "{name} left: {lost_models:?}");
        }
        assert!(
            model_names(&next).contains("deepseek-v4.1-flash"),
            "a model that keeps another leg stays"
        );
        assert_eq!(lost_legs.len(), 312);
        let unprefixed = lost_legs
            .iter()
            .filter(|id| !id.starts_with("omniroute-fallback-"))
            .count();
        assert_eq!(
            unprefixed, 10,
            "ten legs the credential serves without its prefix"
        );
        for id in [
            "omniroute-catch-all",
            "ci-compat-omniroute-gpt-5.6-luna",
            "xgrade-fast-omniroute-fallback-deepseek-v4.1-flash-1017-ultrafast",
        ] {
            assert!(lost_legs.contains(id), "{id} left: {}", lost_legs.len());
        }
        assert_eq!(
            credential_ids(&served).len() - credential_ids(&next).len(),
            1
        );
    }

    /// Two credentials, each with one model and one leg: the hand-written pair
    /// the regression test retires one side of.
    fn two_credentials() -> String {
        "[server]\nlisten = \"127.0.0.1:8090\"\n\n\
         [[credentials]]\nkind = \"api_key\"\nid = \"retired-cred\"\nprovider = \"openai\"\nkey = \"test\"\n\n\
         [[credentials]]\nkind = \"api_key\"\nid = \"kept-cred\"\nprovider = \"openai\"\nkey = \"test\"\n\n\
         [[models]]\nname = \"kept-model\"\n\
         [[models.deployments]]\nid = \"kept-leg\"\nbase_url = \"https://api.openai.com/v1\"\n\
         upstream_model = \"gpt-5-mini\"\ncredential = \"kept-cred\"\nbilling = \"free\"\n\n\
         [[models]]\nname = \"retired-model\"\n\
         [[models.deployments]]\nid = \"retired-leg\"\nbase_url = \"https://api.openai.com/v1\"\n\
         upstream_model = \"gpt-5-mini\"\ncredential = \"retired-cred\"\nbilling = \"free\"\n"
            .to_owned()
    }

    /// T2: a declaration explains the credential it names and nothing else.
    #[test]
    fn a_declaration_explains_only_the_credential_it_names() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_credentials()).unwrap();
        write_retired(&dir, &retirement("retired-cred"));
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            drop_credential(&two_credentials(), "retired-cred"),
        )
        .unwrap();
        check(&dir.0, "a", &candidate).expect("only the declared credential left");

        // The other credential's model leaves while the declaration names this
        // one: the guard still refuses, because a declaration explains the
        // supply it names and not a removal next to it.
        fs::write(&candidate, drop_credential(&two_credentials(), "kept-cred")).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("kept-model"), "{error}");
        assert!(
            error.contains("models dropped without sweep evidence"),
            "{error}"
        );
    }

    /// T3: a declaration for a credential the slot does not serve is inert. It
    /// names no supply the slot serves today, explains nothing, and therefore
    /// refuses the removal of the first credential exactly as an absent
    /// declaration would: the typo is reported, not obeyed.
    #[test]
    fn an_unserved_declaration_is_inert_and_explains_no_removal() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), two_credentials()).unwrap();
        write_retired(&dir, &retirement("no-such-credential"));
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, two_credentials()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("nothing was removed, so the inert entry stops nothing");

        // The typo must not become permission for the removal it meant to name:
        // the declared name is what explains supply, and it names none.
        fs::write(
            &candidate,
            drop_credential(&two_credentials(), "retired-cred"),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("credentials dropped"), "{error}");
        assert!(error.contains("retired-cred"), "{error}");
        assert!(
            !error.contains("does not serve"),
            "a completed or mistyped entry must not stop the run itself: {error}"
        );
    }

    /// T4: the declaration is released data. No hash, an edit after the release
    /// and a malformed document are each refused instead of read as an empty
    /// list.
    #[test]
    fn the_declaration_is_the_released_file_or_it_is_refused() {
        let dir = Dir::new();
        let (_, candidate) = retired_pair(&dir);

        let path = dir.0.join("bin/retire-credentials.toml");
        fs::create_dir_all(dir.0.join("bin")).unwrap();
        fs::write(&path, released_declaration()).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains("no released retire-credentials hash"),
            "{error}"
        );

        write_retired(&dir, &released_declaration());
        let mut edited = fs::read_to_string(&path).unwrap();
        edited.push_str("\n# a local edit the release never shipped\n");
        fs::write(&path, edited).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(error.contains("is not the released file"), "{error}");

        let unknown_field = "schema_version = 1\n[[retire]]\ncredential = \"retired-cred\"\n\
             reason = \"x\"\nevidence_date = \"2026-12-29\"\nowner = \"ops\"\n"
            .to_owned();
        let cases = [
            // An unknown field: this build must not read a newer entry as if
            // it understood it.
            (unknown_field, "not a retire-credentials TOML document"),
            // An empty credential names no supply.
            (retire_doc(&[("", "x", "2026-12-29")]), "empty `credential`"),
            // One credential, two entries: which one owns it is unclear.
            (
                retire_doc(&[
                    ("retired-cred", "x", "2026-12-29"),
                    ("retired-cred", "y", "2026-12-30"),
                ]),
                "twice",
            ),
        ];
        for (text, expected) in cases {
            fs::write(&path, &text).unwrap();
            let hash = crate::file_sha256(&path).unwrap();
            fs::write(
                dir.0.join("bin/retire-credentials.toml.sha256"),
                format!("{hash}\n"),
            )
            .unwrap();
            let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    /// T5: a declaration whose supply the candidate still carries explains
    /// nothing and stops nothing. A declaration is a permission to explain a
    /// removal, not an instruction to make one.
    #[test]
    fn a_declaration_whose_credential_is_still_served_is_a_no_op() {
        let dir = Dir::new();
        let (live, candidate) = retired_pair(&dir);
        write_retired(&dir, &released_declaration());
        fs::write(&candidate, fs::read_to_string(&live).unwrap()).unwrap();
        check(&dir.0, "a", &candidate).expect("nothing was removed");
    }

    /// T6: the retirement already happened. The slot serves the catalog the
    /// declaration produced and the next deploy removes nothing, so the
    /// declaration must not stop it. Before this rule the guard refused every
    /// later deploy, every autodeploy and every rollback by calling the
    /// completed entry a credential the slot does not serve.
    #[test]
    fn a_completed_retirement_carries_the_next_deploy() {
        let dir = Dir::new();
        let (live, candidate) = retired_pair(&dir);
        let after = fs::read_to_string(&candidate).unwrap();
        fs::write(&live, &after).unwrap();
        write_retired(&dir, &released_declaration());
        check(&dir.0, "a", &candidate).expect("a completed retirement is inert");
    }

    /// T7: rollback re-adds the credential by installing the reviewed file
    /// without its entry. Additions are always allowed, and the declaration of
    /// a credential the slot no longer serves explains nothing.
    #[test]
    fn a_completed_retirement_carries_a_rollback_that_readds_the_credential() {
        let dir = Dir::new();
        let (live, candidate) = retired_pair(&dir);
        fs::write(&live, fs::read_to_string(&candidate).unwrap()).unwrap();
        write_retired(&dir, &released_declaration());
        fs::write(&candidate, real_serving_slot()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a rollback that re-adds the credential is an addition, not a removal");
    }

    /// T8: the release that clears the entry installs no declaration at all.
    /// The absence is no retirement, and the completed catalog deploys.
    #[test]
    fn a_release_without_the_declaration_carries_the_next_deploy() {
        let dir = Dir::new();
        let (live, candidate) = retired_pair(&dir);
        fs::write(&live, fs::read_to_string(&candidate).unwrap()).unwrap();
        check(&dir.0, "a", &candidate).expect("no declaration means no retirement");
        assert!(!dir.0.join("bin/retire-credentials.toml").exists());
    }

    /// T9: inertness must not widen what a declaration explains. A typo names
    /// a credential the slot does not serve, so the removal of the supply it
    /// meant to name is still refused with the legs and models it would drop.
    #[test]
    fn a_typo_in_the_declaration_still_refuses_the_removal() {
        let dir = Dir::new();
        let (_, candidate) = retired_pair(&dir);
        write_retired(&dir, &retirement("omniroute-fallbak"));
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        println!("T9 refusal:\n{error}");
        assert!(error.contains("312"), "{error}");
        assert!(error.contains("13"), "{error}");
        assert!(
            !error.contains("does not serve"),
            "the intended removal must still be refused, not the run stopped: {error}"
        );
    }

    /// B1: the request name an upgrade pair answers, the supply model it opens
    /// and the one supply leg the pair names. The live request row carries
    /// only an expired leg, so the pair is the name's whole supply and no leg
    /// of the request model can show a candidate that lost it.
    const PAIR_REQUEST: &str = "pair-request";
    const PAIR_SUPPLY: &str = "pair-supply";
    const PAIR_SUPPLY_LEG: &str = "pair-supply-0";

    /// One `[[model_upgrades]]` pair, naming the supply legs only when asked.
    fn pair_of(legs: &[&str]) -> String {
        pair_of_supply(PAIR_SUPPLY, legs)
    }

    /// The same pair between the request name and another supply model, for a
    /// slot that files two pairs on one request.
    fn pair_of_supply(supply: &str, legs: &[&str]) -> String {
        let named = if legs.is_empty() {
            String::new()
        } else {
            format!(
                "supply_deployments = [{}]\n",
                legs.iter()
                    .map(|leg| format!("\"{leg}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        format!("[[model_upgrades]]\nrequest = \"{PAIR_REQUEST}\"\nsupply = \"{supply}\"\n{named}")
    }

    /// A leg past its expiry: the slot files it and routing drops it, so the
    /// request model has no leg of its own left to compare.
    fn expired_leg(id: &str) -> String {
        leg_of(
            id,
            "gpt-5-mini",
            PARKED_CREDENTIAL,
            "free",
            "aicode-consumers",
        ) + "free_until = 2000-01-01T00:00:00Z\nfree_until_source = \"expiration_date\"\n"
    }

    /// The live slot the B1 tests start from: the request name with an expired
    /// leg only, the supply model with the leg the pair names.
    fn pair_slot(dir: &Dir) -> PathBuf {
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[PAIR_SUPPLY_LEG]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        dir.0.join("llmux-a.toml")
    }

    /// The candidate the B1 fix is meant to produce: the request row kept as a
    /// zero-leg shell, the pair kept, the supply leg still the same supply.
    fn preserved_pair_candidate(supply: String, pair: String) -> String {
        two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[])
            + &model_with_legs(PAIR_SUPPLY, &[supply])
            + &pair
    }

    /// B1: the recorded candidate's shape. The request name, its expired legs
    /// and the pair are all gone, while the supply leg the pair opened is
    /// carried unchanged. No leg of the request model is explained by anything
    /// but its expiry, so before this rule the guard passed at 0/0/0 and the
    /// name stopped resolving.
    #[test]
    fn an_upgrade_only_request_name_may_not_disappear() {
        let dir = Dir::new();
        pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(PAIR_REQUEST),
            "the lost name must be named: {error}"
        );
        assert!(
            error.contains("models dropped without sweep evidence"),
            "the name must be reported as the model the candidate dropped: {error}"
        );
    }

    /// B1: the fixed candidate keeps the name as the legless shell its pair
    /// allows, and the pair still opens the same supply, so nothing is lost.
    #[test]
    fn a_preserved_pair_opened_request_name_is_not_a_loss() {
        let dir = Dir::new();
        pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            preserved_pair_candidate(supply_leg(PAIR_SUPPLY_LEG), pair_of(&[PAIR_SUPPLY_LEG])),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the shell and the pair keep the name and the supply it opens");
    }

    /// B1 and review §6.1: the pair's selected leg keeps its id but changes
    /// only its address. The row survives, so no leg check notices: the pair
    /// now opens another supply, and the name must be refused with the pair
    /// named.
    #[test]
    fn a_supply_leg_that_changed_its_base_url_no_longer_opens_the_request_name() {
        let dir = Dir::new();
        pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        let moved = supply_leg(PAIR_SUPPLY_LEG)
            .replace("https://api.openai.com/v1", "https://api.example.com/v1");
        fs::write(
            &candidate,
            preserved_pair_candidate(moved, pair_of(&[PAIR_SUPPLY_LEG])),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{PAIR_REQUEST} -> {PAIR_SUPPLY}")),
            "the pair that no longer opens the name must be named: {error}"
        );
        assert!(
            error.contains("upgrade pairs that no longer open their request name"),
            "the refusal must be the pair judgment: {error}"
        );
    }

    /// Control: a request row that serves itself with a live leg is judged by
    /// the leg rules alone. Its pair is not the name's supply, so dropping the
    /// pair is not this name's loss.
    #[test]
    fn a_request_name_with_its_own_served_leg_is_not_judged_by_the_pair() {
        let dir = Dir::new();
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[supply_leg("pair-request-1")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[PAIR_SUPPLY_LEG]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head()
                + &model_with_legs(PAIR_REQUEST, &[supply_leg("pair-request-1")])
                + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)]),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the name answers with its own served leg, not with the pair");
    }

    /// B1 and review §6.1 on the renumbering path: the candidate carries each
    /// leg under a new id, and one of them states another address. The supply
    /// is the tuple, so the address it no longer states is the leg it lost.
    #[test]
    fn a_renumbered_supply_that_changed_its_base_url_is_still_a_loss() {
        assert_unchanged_renumbering_passes();
        assert_renumbered_candidate_lost(
            "base_url",
            supply_leg("test-leg-2")
                .replace("https://api.openai.com/v1", "https://api.example.com/v1"),
        );
    }

    /// The slot the pair findings start from: the request name with an expired
    /// leg only, and the supply model carrying the leg the pair serves plus a
    /// second leg the slot files past its expiry.
    fn two_leg_pair_slot(dir: &Dir) -> String {
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(
                PAIR_SUPPLY,
                &[supply_leg(PAIR_SUPPLY_LEG), expired_leg("pair-supply-1")],
            )
            + &pair_of(&[PAIR_SUPPLY_LEG, "pair-supply-1"]);
        fs::write(dir.0.join("llmux-a.toml"), &live).unwrap();
        live
    }

    /// Finding 2: the pair names two legs and the slot serves one of them: the
    /// other is past its expiry, so routing dropped it before this deploy. A
    /// candidate identical to the slot is a deploy that changes nothing, and
    /// comparing the pair against the expired leg refused it every time.
    #[test]
    fn a_pair_is_judged_only_by_the_legs_the_slot_serves() {
        let dir = Dir::new();
        let live = two_leg_pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, live).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a deploy that changes nothing is not a loss, expired leg or not");
    }

    /// Finding 2, control: the leg the slot still serves is the statement of
    /// the supply, so an address-only change in it still loses the name.
    #[test]
    fn the_served_leg_of_a_pair_still_has_to_match() {
        let dir = Dir::new();
        two_leg_pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        let moved = supply_leg(PAIR_SUPPLY_LEG)
            .replace("https://api.openai.com/v1", "https://api.example.com/v1");
        fs::write(
            &candidate,
            // What regeneration writes: the expired legs are gone, and the
            // one leg the slot served states another address.
            two_credentials_head()
                + &model_with_legs(PAIR_REQUEST, &[])
                + &model_with_legs(PAIR_SUPPLY, &[moved])
                + &pair_of(&[PAIR_SUPPLY_LEG]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{PAIR_REQUEST} -> {PAIR_SUPPLY}")),
            "the pair that no longer opens the name must be named: {error}"
        );
        assert!(
            error.contains("upgrade pairs that no longer open their request name"),
            "the refusal must be the pair judgment: {error}"
        );
    }

    /// Finding 3: the candidate drops the pair and the expired leg, but keeps
    /// the other leg the pair named, under the supply the slot serves there.
    /// One surviving served leg is supply survival, so the pair's supply is
    /// still answered elsewhere and the name may not leave silently.
    #[test]
    fn a_name_whose_pair_still_serves_one_leg_may_not_disappear() {
        let dir = Dir::new();
        two_leg_pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(PAIR_REQUEST),
            "the lost name must be named: {error}"
        );
        assert!(
            error.contains("models dropped without sweep evidence"),
            "the name must be reported as the model the candidate dropped: {error}"
        );
    }

    /// Finding 4: a pair that names no leg opens its supply model's whole list,
    /// so the name is answered by the leg stating the supply the slot serves
    /// there, not by any routable leg. An address-only change left the pair in
    /// place and answered the name with another endpoint.
    #[test]
    fn an_implicit_pair_needs_the_same_supply_and_not_just_a_leg() {
        let dir = Dir::new();
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        let moved = supply_leg(PAIR_SUPPLY_LEG)
            .replace("https://api.openai.com/v1", "https://api.example.com/v1");
        fs::write(&candidate, preserved_pair_candidate(moved, pair_of(&[]))).unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{PAIR_REQUEST} -> {PAIR_SUPPLY}")),
            "the pair that no longer opens the name must be named: {error}"
        );
        assert!(
            error.contains("upgrade pairs that no longer open their request name"),
            "the refusal must be the pair judgment: {error}"
        );
    }

    /// Finding 4, control: the implicit pair opening the same supply it served
    /// is not a loss.
    #[test]
    fn an_implicit_pair_opens_the_supply_it_served() {
        let dir = Dir::new();
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(
            &candidate,
            preserved_pair_candidate(supply_leg(PAIR_SUPPLY_LEG), pair_of(&[])),
        )
        .unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the implicit pair still opens the supply the slot served");
    }

    /// A second supply model on the same request name, filed past its expiry
    /// beside the pair that opens it: the inactive pair of the third finding.
    const EXPIRED_SUPPLY: &str = "pair-supply-expired";
    const EXPIRED_SUPPLY_LEG: &str = "pair-supply-expired-0";

    /// The slot with one active pair and one retained pair whose only leg is
    /// past its expiry.
    fn expired_pair_slot(dir: &Dir) -> String {
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &model_with_legs(EXPIRED_SUPPLY, &[expired_leg(EXPIRED_SUPPLY_LEG)])
            + &pair_of(&[PAIR_SUPPLY_LEG])
            + &pair_of_supply(EXPIRED_SUPPLY, &[EXPIRED_SUPPLY_LEG]);
        fs::write(dir.0.join("llmux-a.toml"), &live).unwrap();
        live
    }

    /// Devin finding 3: the candidate keeps both pairs, but the leg the active
    /// pair served states another address. The retained pair serves nothing in
    /// the active slot -- its only leg is past its expiry -- so it must not
    /// pass the judgment on its own and hide the active pair's changed supply.
    #[test]
    fn an_expired_pair_cannot_mask_a_changed_active_pair() {
        let dir = Dir::new();
        expired_pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        let moved = supply_leg(PAIR_SUPPLY_LEG)
            .replace("https://api.openai.com/v1", "https://api.example.com/v1");
        fs::write(
            &candidate,
            two_credentials_head()
                + &model_with_legs(PAIR_REQUEST, &[])
                + &model_with_legs(PAIR_SUPPLY, &[moved])
                + &model_with_legs(EXPIRED_SUPPLY, &[expired_leg(EXPIRED_SUPPLY_LEG)])
                + &pair_of(&[PAIR_SUPPLY_LEG])
                + &pair_of_supply(EXPIRED_SUPPLY, &[EXPIRED_SUPPLY_LEG]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{PAIR_REQUEST} -> {PAIR_SUPPLY}")),
            "the active pair that no longer opens the name must be named: {error}"
        );
        assert!(
            error.contains("upgrade pairs that no longer open their request name"),
            "the refusal must be the pair judgment: {error}"
        );
    }

    /// Finding 3, control: the same slot, a candidate that changes nothing.
    /// The retained expired pair is inert, not a reason to refuse.
    #[test]
    fn an_expired_pair_beside_a_served_one_is_not_a_refusal() {
        let dir = Dir::new();
        let live = expired_pair_slot(&dir);
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, live).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("a deploy that changes nothing is not a loss, expired pair or not");
    }

    /// Devin finding 4: the name answers only through an implicit pair, the
    /// candidate drops the pair and the request row, and the leg that answered
    /// the name keeps its id but states another address. The id check sees
    /// nothing wrong and the request row's own legs are past their expiry, so
    /// before this rule the name left silently while its supply moved.
    #[test]
    fn a_dropped_implicit_pair_whose_supply_moved_is_still_a_loss() {
        let dir = Dir::new();
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        let candidate = dir.0.join("llmux-next.toml");
        let moved = supply_leg(PAIR_SUPPLY_LEG)
            .replace("https://api.openai.com/v1", "https://api.example.com/v1");
        fs::write(
            &candidate,
            two_credentials_head() + &model_with_legs(PAIR_SUPPLY, &[moved]),
        )
        .unwrap();
        let error = check(&dir.0, "a", &candidate).unwrap_err().to_string();
        assert!(
            error.contains(PAIR_REQUEST),
            "the lost name must be named: {error}"
        );
        assert!(
            error.contains("models dropped without sweep evidence"),
            "the name must be reported as the model the candidate dropped: {error}"
        );
    }

    /// Finding 4, control: the pair's supply leaves by a declaration. The site
    /// parked the only leg the implicit pair opened, so the name may leave with
    /// it instead of reading as an unexplained loss.
    #[test]
    fn a_dropped_implicit_pair_may_leave_with_a_parked_supply() {
        let dir = Dir::new();
        let live = two_credentials_head()
            + &model_with_legs(PAIR_REQUEST, &[expired_leg("pair-request-0")])
            + &model_with_legs(PAIR_SUPPLY, &[supply_leg(PAIR_SUPPLY_LEG)])
            + &pair_of(&[]);
        fs::write(dir.0.join("llmux-a.toml"), live).unwrap();
        write_parked(
            &dir,
            &parked_doc(&[(
                PAIR_SUPPLY_LEG,
                PAIR_SUPPLY,
                PARKED_CREDENTIAL,
                "gpt-5-mini",
            )]),
        );
        let candidate = dir.0.join("llmux-next.toml");
        fs::write(&candidate, without_test_model()).unwrap();
        check(&dir.0, "a", &candidate)
            .expect("the supply the pair opened left by the parked list, and the name with it");
    }
}
