//! Stage A of the billing drift design: keep a changed leg at the active
//! slot's class where that class cannot send a free-only request to a leg that
//! now costs money, so the deploy gate in [`crate::billing`] sees no change on
//! those legs and a prune deploy needs no `--ack-billing-change` for them, and
//! record what was held, what was left for an acknowledgement, why it was seen
//! that way, and which build inputs produced the candidate.
//!
//! Widening is never invented here. A new leg that claims free capacity (`free`
//! or `included`) and the active slot never carried is recorded with the class
//! it claims, not admitted: stage A names the claim and leaves it in the
//! candidate, because removing it would invalidate a model whose only
//! deployment it is. Closing that hole is a later stage.
//!
//! A leg whose id now carries another supply is not this id's class to
//! inherit: the hold leaves it at the class the importer wrote, records it for
//! an acknowledgement with reason `supply_changed`, and keeps holding the rest,
//! so one re-used id does not throw away the plan and ledger the others need.
//!
//! The hold also never undoes a change that would keep a class that may serve
//! a free-only request on a leg the importer now says spends money. Such a leg
//! is left as the importer wrote it, recorded as left for acknowledgement, and
//! the deploy gate asks for it: the configuration records no evidence, so a
//! hold cannot tell a reclassification our own rules caused from one an
//! account that stopped being free caused.

use crate::{billing, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Debug, PartialEq)]
pub(crate) struct Inputs {
    /// The candidate configuration the importer just wrote.
    pub config: PathBuf,
    /// Unix seconds the hold ran; supplied by the caller so a test is
    /// deterministic.
    pub observed_at: u64,
    /// Optional: a host with no supplemental importer flags has no file.
    pub import_env: Option<PathBuf>,
    pub snapshot: PathBuf,
    pub site: PathBuf,
    pub dead_models: PathBuf,
    pub importer: PathBuf,
}

/// The slot the host is serving from, as `active.json` records it.
fn active_slot(root: &Path) -> Result<String> {
    let record: Value = serde_json::from_slice(&fs::read(root.join("active.json"))?)?;
    record["slot"]
        .as_str()
        .filter(|slot| matches!(*slot, "a" | "b"))
        .map(str::to_owned)
        .ok_or_else(|| "active.json does not record slot a or b".into())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One private file, replaced atomically: a reader sees the old bytes or the
/// new, never a truncated file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    Ok(())
}

/// Replace the candidate with the held bytes, keeping the mode the importer
/// chose, through a rename so no reader ever sees a partial configuration.
fn replace_candidate(path: &Path, bytes: &[u8]) -> Result<()> {
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    let temporary = path.with_extension("toml.hold");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(mode)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn append_ledger(path: &Path, rows: &[Value]) -> Result<()> {
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row)?);
        text.push('\n');
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

/// The classes a config carries, keyed by leg, for provenance.
fn provenance(kind: &str, path: &Path, bytes: &[u8], observed_at: u64) -> Result<Value> {
    let classes = billing::classes(bytes)?;
    let mut legs = Vec::new();
    for (id, class) in &classes {
        legs.push(json!({
            "id": id,
            "class": billing::name(*class),
            // Stage A has no importer-side reason yet: the class is
            // whatever the regenerated configuration says, nothing more.
            "reason_code": "unknown",
            "reason_source": "config_only",
            "observed_at": observed_at,
        }));
    }
    Ok(json!({
        "kind": "llmux2-billing-provenance",
        "side": kind,
        "config": file_name(path),
        "config_sha256": sha256_bytes(bytes),
        "observed_at": observed_at,
        "legs": legs,
    }))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn input(path: &Path) -> Result<Value> {
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read build input {}: {error}", path.display()))?;
    Ok(json!({
        "path": path.to_string_lossy(),
        "sha256": sha256_bytes(&bytes),
    }))
}

/// Hold the drift: rewrite the candidate, record the plan, provenance and
/// build inputs, and return the summary printed for the journal.
pub(crate) fn run(root: &Path, inputs: &Inputs) -> Result<Value> {
    let state = root.join("billing-drift");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)?;
    let slot = active_slot(root)?;
    let live_path = root.join(format!("llmux-{slot}.toml"));
    let live =
        fs::read(&live_path).map_err(|error| format!("cannot read active slot {slot}: {error}"))?;
    let candidate = fs::read(&inputs.config).map_err(|error| {
        format!(
            "cannot read candidate configuration {}: {error}",
            inputs.config.display()
        )
    })?;

    let before = billing::classes(&candidate)?;
    // The hold compares expiries with the instant this run recorded, so a
    // reader who re-derives the decision from the ledger gets the same answer
    // later instead of one that moved with the wall clock.
    let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(inputs.observed_at);
    let held = billing::hold(&candidate, &live, observed)?;
    let live_classes = billing::classes(&live)?;
    let mut untouched = 0;
    for (id, class) in &before {
        if live_classes.get(id) == Some(class)
            && !held.deferred.iter().any(|(deferred, _)| deferred == id)
        {
            untouched += 1;
        }
    }

    // The bytes the candidate will hold once the hold is written, or the
    // importer's own bytes when there was nothing to hold.
    let held_bytes: &[u8] = held.bytes.as_deref().unwrap_or(&candidate);

    // Provenance reads the file both sides will be compared from, so a reader
    // can bind each recorded class to the config sha it found: on the
    // candidate that is the held class, and the class the importer claimed
    // before the hold lives in the plan and ledger rows.
    write_private(
        &root.join("billing-provenance.json"),
        serde_json::to_string_pretty(&provenance(
            "candidate",
            &inputs.config,
            held_bytes,
            inputs.observed_at,
        )?)?
        .as_bytes(),
    )?;
    write_private(
        &root.join(format!("llmux-{slot}.billing-provenance.json")),
        serde_json::to_string_pretty(&provenance(
            "active",
            &live_path,
            &live,
            inputs.observed_at,
        )?)?
        .as_bytes(),
    )?;

    // The build inputs are recorded even when nothing was held: they are what
    // produced this candidate, which the next stage reads either way.
    let mut inputs_value = serde_json::Map::new();
    inputs_value.insert("snapshot".into(), input(&inputs.snapshot)?);
    inputs_value.insert(
        "import_env".into(),
        match &inputs.import_env {
            Some(path) => input(path)?,
            None => json!({"path": Value::Null, "sha256": Value::Null}),
        },
    );
    inputs_value.insert("site".into(), input(&inputs.site)?);
    inputs_value.insert("dead_models".into(), input(&inputs.dead_models)?);
    inputs_value.insert("importer".into(), input(&inputs.importer)?);
    let inputs_text = serde_json::to_string_pretty(&json!({
        "kind": "llmux2-import-inputs",
        "observed_at": inputs.observed_at,
        "candidate_config": file_name(&inputs.config),
        "inputs": inputs_value,
    }))?;
    write_private(&root.join("import-inputs.json"), inputs_text.as_bytes())?;

    if held.changes.is_empty() && held.deferred.is_empty() && held.unheld.is_empty() {
        return Ok(json!({
            "held": 0,
            "deferred_new_leg": 0,
            "unheld_needs_ack": 0,
            "changed": 0,
            "untouched": untouched,
            "plan": Value::Null,
        }));
    }

    let mut plan_rows: Vec<Value> = Vec::new();
    for (id, from, to) in &held.changes {
        plan_rows.push(json!({
            "leg": id,
            "from": billing::name(*from),
            "to": billing::name(*to),
            "action": "hold",
            "reason_code": "unknown",
            "observed_at": inputs.observed_at,
        }));
    }
    // Recorded, not removed: stage A leaves a new free claim in the
    // candidate and only names the class it claims for the review that still
    // has to happen.
    for (id, class) in &held.deferred {
        plan_rows.push(json!({
            "leg": id,
            "from": Value::Null,
            "to": billing::name(*class),
            "action": "deferred_new_leg",
            "reason_code": "unknown",
            "observed_at": inputs.observed_at,
        }));
    }
    // Left for the gate: a leg the hold may not take back — its active class
    // could carry free-only traffic the importer now bills, or its id now
    // carries another supply — stays at the class the importer wrote and the
    // deploy gate asks for an acknowledgement for it.
    for unheld in &held.unheld {
        plan_rows.push(json!({
            "leg": unheld.id,
            "from": billing::name(unheld.from),
            "to": billing::name(unheld.to),
            "action": "unheld_needs_ack",
            "reason_code": unheld.reason.code(),
            "observed_at": inputs.observed_at,
        }));
    }
    let plan = json!({
        "kind": "llmux2-billing-drift-plan",
        "stage": "A",
        "observed_at": inputs.observed_at,
        "slot": slot,
        "live_config": file_name(&live_path),
        "live_config_sha256": sha256_bytes(&live),
        "candidate_config": file_name(&inputs.config),
        "candidate_config_sha256": sha256_bytes(&candidate),
        "counts": {
            "changed": held.changes.len() + held.unheld.len(),
            "held": held.changes.len(),
            "unheld": held.unheld.len(),
            "deferred": held.deferred.len(),
            "untouched": untouched,
        },
        "rows": plan_rows,
    });
    let plan_text = serde_json::to_string_pretty(&plan)?;
    let plan_sha256 = sha256_bytes(plan_text.as_bytes());
    let plan_name = format!("plan-{}.json", &plan_sha256[..8]);
    write_private(&state.join(&plan_name), plan_text.as_bytes())?;
    if let Some(bytes) = &held.bytes {
        replace_candidate(&inputs.config, bytes)?;
    }

    // Prove the file the gate will read next reads the active class for every
    // leg the active slot also carries, except the ones left for an
    // acknowledgement, which must read the class the importer wrote, and that
    // a recorded new free claim is still there: nothing was admitted and
    // nothing was removed. A leg the active slot never had is not this step's
    // to classify, and a leg that vanished from the candidate altogether is a
    // removal the gate handles.
    let written = billing::classes(&fs::read(&inputs.config)?)?;
    for (id, class) in &written {
        let Some(active) = live_classes.get(id) else {
            continue;
        };
        if let Some(unheld) = held
            .unheld
            .iter()
            .find(|unheld| unheld.id.as_str() == id.as_str())
        {
            let claimed = unheld.to;
            if *class != claimed {
                return Err(format!(
                    "leg {id} was left for acknowledgement and must read the importer's {}, but {} reads {}",
                    billing::name(claimed),
                    inputs.config.display(),
                    billing::name(*class)
                )
                .into());
            }
            continue;
        }
        if class != active {
            return Err(format!(
                "held candidate {} reads {} for leg {id}, active slot {slot} reads {}",
                inputs.config.display(),
                billing::name(*class),
                billing::name(*active)
            )
            .into());
        }
    }
    for (id, class) in &held.deferred {
        if written.get(id) != Some(class) {
            return Err(format!(
                "recorded new {} leg {id} is not left with the class the candidate claims",
                billing::name(*class)
            )
            .into());
        }
    }

    // The ledger is appended last: a row never claims a hold the candidate
    // did not receive.
    let held_sha256 = sha256_bytes(&fs::read(&inputs.config)?);
    let mut ledger = vec![json!({
        "action": "plan",
        "run": plan_name,
        "plan_sha256": plan_sha256,
        "observed_at": inputs.observed_at,
        "slot": slot,
        "live_config_sha256": sha256_bytes(&live),
        "candidate_config_sha256": sha256_bytes(&candidate),
        "held_config_sha256": held_sha256,
    })];
    for (id, from, to) in &held.changes {
        ledger.push(json!({
            "action": "hold",
            "run": plan_name,
            "leg": id,
            "from": billing::name(*from),
            "to": billing::name(*to),
            "reason_code": "unknown",
            "observed_at": inputs.observed_at,
            "held_config_sha256": held_sha256,
        }));
    }
    for (id, class) in &held.deferred {
        ledger.push(json!({
            "action": "deferred_new_leg",
            "run": plan_name,
            "leg": id,
            "to": billing::name(*class),
            "reason_code": "unknown",
            "observed_at": inputs.observed_at,
            "held_config_sha256": held_sha256,
        }));
    }
    for unheld in &held.unheld {
        ledger.push(json!({
            "action": "unheld_needs_ack",
            "run": plan_name,
            "leg": unheld.id,
            "from": billing::name(unheld.from),
            "to": billing::name(unheld.to),
            "reason_code": unheld.reason.code(),
            "observed_at": inputs.observed_at,
            "held_config_sha256": held_sha256,
        }));
    }
    append_ledger(&state.join("ledger.jsonl"), &ledger)?;

    Ok(json!({
        "held": held.changes.len(),
        "deferred_new_leg": held.deferred.len(),
        "unheld_needs_ack": held.unheld.len(),
        "changed": held.changes.len() + held.unheld.len(),
        "untouched": untouched,
        "plan": plan_name,
    }))
}
