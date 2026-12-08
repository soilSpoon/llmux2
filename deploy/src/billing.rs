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

fn classes(bytes: &[u8]) -> Result<BTreeMap<String, Billing>> {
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

fn name(billing: Billing) -> &'static str {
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
