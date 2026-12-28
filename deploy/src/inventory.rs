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
//! A removal is allowed only when one of two reviewed files explains it. The
//! sweep's `dead-models.json` names a model it probed dead, and the importer
//! reads the same list as `--exclude-models`. The site's
//! `bin/parked-legs.toml` names a deployment an operator took out of
//! regeneration on purpose, with its model, credential, reason and evidence
//! date, and the importer reads it as `--parked-legs`; a model whose every leg
//! is parked leaves with them. Every other removal, including any credential,
//! fails. Additions are always allowed.
//!
//! This guard compares identity only. It never compares a billing class: a
//! candidate that keeps every id and flips `free` to `billed` passes here and
//! is refused by the billing gate, which owns that class of change.

use crate::Result;
use llmux_config::{parked_legs::ParkedLegs, ConfigInventory, DeploymentInventory};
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
    verify_released_hash(&path)?;
    ParkedLegs::load(&path).map_err(Into::into)
}

/// Prove the list is the released file before the guard trusts what it parks.
/// The sidecar is the hash autodeploy wrote from the bytes it installed, so an
/// edit between prune and deploy cannot widen what the deploy may remove.
fn verify_released_hash(path: &Path) -> Result<()> {
    let sidecar = PathBuf::from(format!("{}.sha256", path.display()));
    if !sidecar.is_file() {
        return Err(format!(
            "no released parked-legs hash at {}; reinstall the release tools before deploying",
            sidecar.display()
        )
        .into());
    }
    let want = fs::read_to_string(&sidecar)?;
    let want = want.trim();
    if want.is_empty() {
        return Err(format!(
            "released parked-legs hash at {} is empty; reinstall the release tools",
            sidecar.display()
        )
        .into());
    }
    let actual = crate::file_sha256(path)?;
    if actual != want {
        return Err(format!(
            "parked-legs list {} is not the released file (sha256 {actual}, release {want}); reinstall it from a release",
            path.display()
        )
        .into());
    }
    Ok(())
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

/// Whether the active slot has stopped serving this leg: the earlier of its
/// `expires_at` and `free_until` is in the past, the instant the runtime
/// closes it at (`DeploymentInventory::effective_expiry`). An expired leg is
/// not a supply the slot serves: regeneration leaves it out of the candidate,
/// so its absence loses nothing, and counting it as a sibling would refuse a
/// parked entry that the import accepts.
fn expired(deployment: &DeploymentInventory, now: SystemTime) -> bool {
    deployment.effective_expiry().is_some_and(|end| now >= end)
}

/// Fail when the candidate drops a model, deployment or credential the active
/// slot serves, except a model the sweep named dead (its legs go with it).
pub(crate) fn check(root: &Path, slot: &str, candidate: &Path) -> Result<()> {
    let live_path = root.join(format!("llmux-{slot}.toml"));
    let live = load(&live_path, &format!("active slot {slot} configuration"))?;
    let candidate = load(candidate, "candidate configuration")?;
    let allowed = dead_models(root)?;
    let list = parked_legs(root)?;
    let now = SystemTime::now();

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
    let mut lost_deployments = deployment_ids(&live);
    lost_deployments.retain(|id| !candidate_deployments.contains(id) && !expired_ids.contains(id));
    let mut lost_credentials = credential_ids(&live);
    lost_credentials.retain(|id| !candidate_credentials.contains(id));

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
        if candidate_models.contains(model.name.as_ref()) {
            continue;
        }
        // The sweep named this model dead, or every leg it had is parked or
        // expired; either way the importer drops it and its legs on purpose. A
        // model with no leg is never explained by the parked list.
        let every_leg_explained = !model.deployments.is_empty()
            && model
                .deployments
                .iter()
                .zip(&parked)
                .all(|(deployment, parked)| *parked || expired(deployment, now));
        if allowed.contains(model.name.as_ref()) || every_leg_explained {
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
        "candidate drops inventory the active slot serves; a deploy may only remove a model the sweep named in dead-models.json or a leg the site parked in bin/parked-legs.toml, and may not remove a credential:\n  {}",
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

    /// The M11 shape: same model, leg and credential ids, one billing class
    /// flipped. Item 3 compares identity only, so the guard must pass and
    /// leave the class change to the billing gate.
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
}
