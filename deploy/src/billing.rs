use crate::Result;
use llmux_types::Billing;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Deserialize)]
struct BillingConfig {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    deployments: Vec<Leg>,
}

#[derive(Deserialize)]
struct Leg {
    id: String,
    #[serde(default)]
    billing: Billing,
}

pub(crate) fn classes(bytes: &[u8]) -> Result<BTreeMap<String, Billing>> {
    let config: BillingConfig = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or("could not parse billing classes")?;
    let mut legs = BTreeMap::new();
    if config.models.is_empty()
        || config
            .models
            .iter()
            .any(|model| model.deployments.is_empty())
    {
        return Err("missing deployments".into());
    }
    for leg in config
        .models
        .into_iter()
        .flat_map(|model| model.deployments)
    {
        if leg.id.is_empty()
            || !leg
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || legs.insert(leg.id, leg.billing).is_some()
        {
            return Err("invalid or duplicate deployment ID".into());
        }
    }
    Ok(legs)
}

pub(crate) fn name(billing: Billing) -> &'static str {
    match billing {
        Billing::Free => "free",
        Billing::Billed => "billed",
        Billing::OwnedSubscription => "owned_subscription",
        Billing::Included => "included",
    }
}

pub(super) fn check(root: &Path, slot: &str, candidate: &[u8], acks: &[String]) -> Result<Vec<u8>> {
    let live = fs::read(root.join(format!("llmux-{slot}.toml")))
        .map_err(|error| format!("cannot read configuration for active slot {slot}: {error}"))?;
    let live_classes = classes(&live).map_err(|error| format!("active slot {slot}: {error}"))?;
    let candidate =
        classes(candidate).map_err(|error| format!("candidate configuration: {error}"))?;
    let changes: Vec<_> = live_classes
        .iter()
        .filter_map(|(id, &before)| {
            let &after = candidate.get(id)?;
            (before != after).then(|| (id, name(before), name(after)))
        })
        .collect();
    let mut unmatched_acks: BTreeSet<_> = acks.iter().map(String::as_str).collect();
    let all_acknowledged = changes.iter().all(|(id, before, after)| {
        unmatched_acks.remove(format!("{id}:{before}:{after}").as_str())
    });
    if all_acknowledged && unmatched_acks.is_empty() {
        return Ok(live);
    }
    if changes.is_empty() {
        return Err("remove --ack-billing-change: no billing classes changed".into());
    }
    let mut message = format!(
        "billing classes differ from active slot {slot}; acknowledge exactly these changes:"
    );
    for (id, before, after) in changes {
        message.push_str(&format!(
            "\n  {id}: {before} -> {after} (--ack-billing-change={id}:{before}:{after})"
        ));
    }
    Err(message.into())
}

/// Whether a class exposes the leg to free-only traffic: the free pool
/// `llmux_types::Billing::eligible` admits without an opted-in key.
fn free_pool(billing: Billing) -> bool {
    matches!(billing, Billing::Free | Billing::Included)
}

/// A held candidate: the classes the deploy gate will compare, plus what the
/// hold changed so the plan and ledger can record it.
#[derive(Debug)]
pub(crate) struct Hold {
    /// The candidate with every changed leg at its active class, or `None`
    /// when nothing changed and the file must stay byte for byte.
    pub bytes: Option<Vec<u8>>,
    /// Leg id, active class, candidate class before the hold.
    pub changes: Vec<(String, Billing, Billing)>,
    /// New free legs the active slot never carried. They are recorded and
    /// left in the candidate; stage A does not admit or remove them.
    pub deferred: Vec<String>,
}

/// Stage A of the billing drift design: keep the active class on every leg
/// whose class differs, so `check` sees no change and a deploy needs no
/// acknowledgement. Only billing values move; the rewritten configuration is
/// re-read and compared with the active slot before it is returned.
pub(crate) fn hold(candidate: &[u8], live: &[u8]) -> Result<Hold> {
    let live_classes = classes(live).map_err(|error| format!("active slot: {error}"))?;
    let candidate_classes =
        classes(candidate).map_err(|error| format!("candidate configuration: {error}"))?;
    let mut changes: Vec<(String, Billing, Billing)> = Vec::new();
    let mut deferred: Vec<String> = Vec::new();
    for (id, after) in &candidate_classes {
        match live_classes.get(id) {
            Some(before) if before != after => changes.push((id.clone(), *before, *after)),
            Some(_) => {}
            // A new leg the active slot never carried is not one of the
            // classes the gate compares. Stage A records the free claim and
            // leaves it in the candidate: dropping it would invalidate a
            // model whose only deployment it is, and the free-pool hole it
            // leaves is a later stage's problem, not this one's.
            None if free_pool(*after) => deferred.push(id.clone()),
            None => {}
        }
    }
    if changes.is_empty() {
        return Ok(Hold {
            bytes: None,
            changes,
            deferred,
        });
    }

    let text = std::str::from_utf8(candidate).map_err(|_| "candidate is not UTF-8")?;
    let mut value: toml::Value = toml::from_str(text)
        .map_err(|error| format!("could not parse candidate configuration: {error}"))?;
    let models = value
        .get_mut("models")
        .and_then(toml::Value::as_array_mut)
        .ok_or("candidate configuration has no models")?;
    for model in models.iter_mut() {
        let Some(legs) = model
            .get_mut("deployments")
            .and_then(toml::Value::as_array_mut)
        else {
            continue;
        };
        for leg in legs.iter_mut() {
            let Some(id) = leg
                .get("id")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(change) = changes.iter().find(|(held, _, _)| held == &id) else {
                continue;
            };
            let before = change.1;
            if let Some(table) = leg.as_table_mut() {
                table.insert(
                    "billing".to_owned(),
                    toml::Value::String(name(before).to_owned()),
                );
            }
        }
    }
    let bytes = toml::to_string_pretty(&value)
        .map_err(|_| "could not encode the held candidate configuration")?
        .into_bytes();

    // Prove the rewrite did what the plan says, and that nothing else moved:
    // every candidate leg reads its active class where the active slot has it
    // and its own class where it does not.
    let mut expected = candidate_classes;
    for (id, before, _) in &changes {
        expected.insert(id.clone(), *before);
    }
    let held_classes =
        classes(&bytes).map_err(|error| format!("held candidate configuration: {error}"))?;
    for (id, planned) in &expected {
        match held_classes.get(id) {
            Some(class) if class == planned => {}
            Some(class) => {
                return Err(format!(
                    "held leg {id} reads {} instead of {}",
                    name(*class),
                    name(*planned)
                )
                .into())
            }
            None => return Err(format!("the held candidate dropped leg {id}").into()),
        }
    }
    if held_classes.len() != expected.len() {
        return Err("the held candidate gained a deployment".into());
    }
    Ok(Hold {
        bytes: Some(bytes),
        changes,
        deferred,
    })
}
