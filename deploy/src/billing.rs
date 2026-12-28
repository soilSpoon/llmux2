use crate::Result;
use llmux_config::ConfigInventory;
use llmux_types::Billing;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::SystemTime,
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
    /// The supply this leg is, apart from the sequence id the importer
    /// renumbers on every run: a nested leg that dies shifts the id onto
    /// another leg, so a class may only move to the same supply.
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    upstream_model: Option<String>,
    #[serde(default)]
    credential: Option<String>,
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    provider: Option<String>,
}

impl Leg {
    /// Whether two legs are one supply: the same upstream address, the same
    /// upstream model, and the same credential — or, keyless, the same
    /// provider.
    fn same_supply(&self, other: &Leg) -> bool {
        self.base_url == other.base_url
            && self.upstream_model == other.upstream_model
            && self.credential == other.credential
            && self.auth == other.auth
            && self.provider == other.provider
    }
}

/// Whether the gateway would treat this candidate leg as stating the
/// allowance a free class stands on: a token or priced spend cap on the leg,
/// on its credential, on its shared group or on the budget of the credit pool
/// it draws on, and no expiry already passed. The inventory resolves those
/// places the way the router does, so the hold can neither miss a cap the
/// gateway enforces nor count one it does not.
fn states_a_free_allowance(inventory: &ConfigInventory, id: &str, now: SystemTime) -> Result<bool> {
    let Some(leg) = inventory
        .models
        .iter()
        .flat_map(|model| model.deployments.iter())
        .find(|leg| &*leg.id == id)
    else {
        return Err(format!(
            "candidate leg {id} is not a deployment the gateway loads, so the hold cannot tell whether its free class states an allowance"
        )
        .into());
    };
    Ok(inventory.free_leg_states_an_allowance(leg)
        && leg.effective_expiry().is_none_or(|end| now < end))
}

fn legs(bytes: &[u8]) -> Result<BTreeMap<String, Leg>> {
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
            || legs.insert(leg.id.clone(), leg).is_some()
        {
            return Err("invalid or duplicate deployment ID".into());
        }
    }
    Ok(legs)
}

pub(crate) fn classes(bytes: &[u8]) -> Result<BTreeMap<String, Billing>> {
    Ok(legs(bytes)?
        .into_iter()
        .map(|(id, leg)| (id, leg.billing))
        .collect())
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

/// Whether a leg billed this way could carry a free-only request. It asks the
/// gateway's own question with a key that opted in to owned subscriptions, so
/// a class is placed by that answer rather than by a list of names: `free` and
/// `included` always can, `owned_subscription` can for a key that opted in,
/// and `billed` cannot.
///
/// It is deliberately wider than the router's `free_only_eligible`: it does
/// not ask whether the leg draws on a prepaid balance, and it assumes a key
/// could opt in. A wider answer can only leave more legs for an
/// acknowledgement; it never puts back a class the gateway would refuse for
/// free-only traffic.
fn admits_free_only(billing: Billing) -> bool {
    billing.eligible(true, true)
}

/// Why the hold left a leg at the class the importer wrote, for the
/// acknowledgement the deploy gate will demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnheldReason {
    /// The id now carries a supply the active slot's leg with that id does not
    /// have: the importer renumbered surviving legs after a nested leg was
    /// pruned, so the active class is not this leg's to inherit.
    SupplyChanged,
    /// The active class may serve a free-only request and the candidate says
    /// one more request on this leg costs money. The importer records no
    /// reason for that, so the code stays `unknown`, as it was before the two
    /// cases could be told apart.
    CostsMoney,
}

impl UnheldReason {
    /// The `reason_code` the plan and ledger rows carry, so a reader can tell
    /// a re-used id from a class that changed on the same supply.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::SupplyChanged => "supply_changed",
            Self::CostsMoney => "unknown",
        }
    }
}

/// A leg the hold left at the class the importer wrote, with the active class
/// and the candidate class, and why it was left: the deploy gate lists it and
/// demands an acknowledgement, so the change is reviewed instead of undone.
#[derive(Debug)]
pub(crate) struct Unheld {
    pub id: String,
    pub from: Billing,
    pub to: Billing,
    pub reason: UnheldReason,
}

/// A held candidate: the classes the deploy gate will compare, plus what the
/// hold changed so the plan and ledger can record it.
#[derive(Debug)]
pub(crate) struct Hold {
    /// The candidate with every changed leg the hold took back at its active
    /// class, or `None` when nothing was rewritten and the file must stay
    /// byte for byte. A leg left for an acknowledgement is not rewritten.
    pub bytes: Option<Vec<u8>>,
    /// Leg id, active class, candidate class before the hold.
    pub changes: Vec<(String, Billing, Billing)>,
    /// New free-pool legs the active slot never carried, with the class each
    /// claims. They are recorded and left in the candidate; stage A does not
    /// admit or remove them.
    pub deferred: Vec<(String, Billing)>,
    /// Legs the hold left at the class the importer wrote, so the deploy gate
    /// lists each of them and demands an acknowledgement: the active class
    /// may serve a free-only request and the candidate says one more request
    /// on the leg costs money, or the id now carries a different supply.
    pub unheld: Vec<Unheld>,
}

/// Stage A of the billing drift design: keep the active class on a leg whose
/// class differs where that class cannot send a free-only request to a leg
/// that now costs money, so `check` sees no change on those legs and a deploy
/// needs no acknowledgement for them. Only billing values move; the rewritten
/// configuration is re-read and compared with the active slot before it is
/// returned.
///
/// A class belongs to a supply, not to an id: the importer renumbers legs on
/// every run, so a matching id whose upstream, address or credential changed
/// is a different leg. The hold never hands such a leg the active class: it
/// keeps the class the importer wrote, records it as left for an
/// acknowledgement with reason `supply_changed`, and keeps holding the other
/// legs, because one re-used id must not discard the plan and ledger the
/// others still need. A free class also belongs to a leg the gateway would
/// still treat as stating an allowance — a token or priced cap on the leg, on
/// its credential, on its shared group or on the budget of its credit pool,
/// and no expiry passed — because the billed regeneration drops the leg's own
/// expiry and allowance with the class. `observed_at` is the instant the run
/// recorded, so a rerun of the same observation decides the same way.
///
/// The hold never puts a class that may serve a free-only request back on a
/// leg the importer now says spends money. The configuration records no
/// evidence, so the hold cannot tell a reclassification our own rules caused
/// from one an account that stopped being free caused, and an allowance proves
/// nothing: the importer writes a credential's daily token cap on paid
/// accounts too. Such a leg is left as the importer wrote it, recorded, and
/// the deploy gate asks for an acknowledgement for it.
pub(crate) fn hold(candidate: &[u8], live: &[u8], observed_at: SystemTime) -> Result<Hold> {
    let live_legs = legs(live).map_err(|error| format!("active slot: {error}"))?;
    let candidate_legs =
        legs(candidate).map_err(|error| format!("candidate configuration: {error}"))?;
    // The gateway's own reading of the candidate, parsed once and only when a
    // free class has to be kept on a leg whose class changed to one that
    // costs nothing per request: nothing else in the hold depends on the
    // gateway accepting the file.
    let restores_a_free_class = candidate_legs.iter().any(|(id, leg)| {
        let Some(active) = live_legs.get(id) else {
            return false;
        };
        active.billing == Billing::Free
            && active.billing != leg.billing
            && !leg.billing.spends_money()
    });
    let inventory: Option<ConfigInventory> = if restores_a_free_class {
        let text = std::str::from_utf8(candidate).map_err(|_| "candidate is not UTF-8")?;
        let parsed = ConfigInventory::parse(text).map_err(|error| {
            format!(
                "candidate is not a configuration the gateway loads, so the hold cannot read the allowances a free class would stand on: {error}"
            )
        })?;
        Some(parsed)
    } else {
        None
    };
    let mut changes: Vec<(String, Billing, Billing)> = Vec::new();
    let mut deferred: Vec<(String, Billing)> = Vec::new();
    let mut unheld: Vec<Unheld> = Vec::new();
    for (id, leg) in &candidate_legs {
        let Some(active) = live_legs.get(id) else {
            // A new leg the active slot never carried is not one of the
            // classes the gate compares. Stage A records the free claim and
            // leaves it in the candidate: dropping it would invalidate a
            // model whose only deployment it is, and the free-pool hole it
            // leaves is a later stage's problem, not this one's.
            if free_pool(leg.billing) {
                deferred.push((id.clone(), leg.billing));
            }
            continue;
        };
        if active.billing == leg.billing {
            continue;
        }
        if !active.same_supply(leg) {
            // The id now carries another supply: a nested leg was pruned and
            // the importer renumbered the survivors. The active class belongs
            // to the supply, not to the id, so this lane keeps the class the
            // importer wrote and the gate asks for an acknowledgement. It must
            // not stop the lanes that can still be held.
            unheld.push(Unheld {
                id: id.clone(),
                from: active.billing,
                to: leg.billing,
                reason: UnheldReason::SupplyChanged,
            });
            continue;
        }
        if admits_free_only(active.billing) && leg.billing.spends_money() {
            // The importer's reading of the current evidence says one more
            // request on this leg costs money, and the class the hold would
            // put back may serve a free-only request. The hold cannot see the
            // evidence, so it cannot tell a reclassification our own rules
            // caused from one an account that stopped being free caused, and
            // an allowance proves nothing: the importer writes a credential's
            // daily token cap on paid accounts too. The leg stays as the
            // importer wrote it and the gate asks for an acknowledgement.
            unheld.push(Unheld {
                id: id.clone(),
                from: active.billing,
                to: leg.billing,
                reason: UnheldReason::CostsMoney,
            });
            continue;
        }
        if active.billing == Billing::Free {
            // `restores_a_free_class` is true for this leg, so the gateway's
            // reading of the candidate was parsed above.
            let parsed = inventory
                .as_ref()
                .ok_or("no gateway reading of the candidate")?;
            if !states_a_free_allowance(parsed, id, observed_at)? {
                return Err(format!(
                    "candidate leg {id} states no allowance the gateway would enforce (no token or priced cap on the leg, on its credential, on its shared group or on the budget of its credit pool, or its expiry has passed), so its free class would have no limit: the billed regeneration dropped them and stage A does not invent a free claim"
                )
                .into());
            }
        }
        changes.push((id.clone(), active.billing, leg.billing));
    }
    if changes.is_empty() {
        return Ok(Hold {
            bytes: None,
            changes,
            deferred,
            unheld,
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
    // every leg keeps the supply it had, every leg the hold took back reads
    // its active class, and every leg the hold left — one the active slot
    // never carried, or one left for an acknowledgement because its id now
    // carries another supply or its candidate class costs money — reads the
    // class the importer wrote.
    let mut expected: BTreeMap<String, Billing> = candidate_legs
        .iter()
        .map(|(id, leg)| (id.clone(), leg.billing))
        .collect();
    for (id, before, _) in &changes {
        expected.insert(id.clone(), *before);
    }
    let held_legs =
        legs(&bytes).map_err(|error| format!("held candidate configuration: {error}"))?;
    for (id, planned) in &expected {
        let Some(held) = held_legs.get(id) else {
            return Err(format!("the held candidate dropped leg {id}").into());
        };
        if &held.billing != planned {
            return Err(format!(
                "held leg {id} reads {} instead of {}",
                name(held.billing),
                name(*planned)
            )
            .into());
        }
        if candidate_legs
            .get(id)
            .is_some_and(|original| !original.same_supply(held))
        {
            return Err(format!("the hold changed the supply of leg {id}").into());
        }
    }
    if held_legs.len() != expected.len() {
        return Err("the held candidate gained a deployment".into());
    }
    Ok(Hold {
        bytes: Some(bytes),
        changes,
        deferred,
        unheld,
    })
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
                "llmux2-billing-test-{}-{}",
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

    const CREDENTIAL: &str = "upstream-eb94287c-e3cd-4eb7-8905-850c2b2c42a2";

    /// The shape of the 2026-12-25 stop: one credential serving 70 models
    /// that the served slot carries as free and a regeneration would carry at
    /// `billing`.
    fn seventy_legs(billing: &str) -> String {
        let mut text = format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n[[credentials]]\nkind = \"api_key\"\nid = \"{CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n"
        );
        for index in 0..70 {
            text.push_str(&format!(
                "\n[[models]]\nname = \"mistral-model-{index}\"\naliases = []\n\n[[models.deployments]]\nid = \"mistral-{index}-1\"\nbase_url = \"https://api.mistral.ai/v1\"\nupstream_model = \"mistral-leg-{index}\"\ncredential = \"{CREDENTIAL}\"\nbilling = \"{billing}\"\n"
            ));
        }
        text
    }

    /// The same credential and a surviving leg, with the 70 parked legs gone:
    /// the candidate a prune writes once the list names them.
    fn candidate_without_parked_legs() -> String {
        format!(
            "[server]\nlisten = \"127.0.0.1:8090\"\n\n[[credentials]]\nkind = \"api_key\"\nid = \"{CREDENTIAL}\"\nprovider = \"openai\"\nkey = \"test\"\n\n[[models]]\nname = \"other-model\"\naliases = []\n\n[[models.deployments]]\nid = \"other-leg\"\nbase_url = \"https://api.mistral.ai/v1\"\nupstream_model = \"other\"\ncredential = \"{CREDENTIAL}\"\nbilling = \"free\"\n"
        )
    }

    #[test]
    fn seventy_legs_flipping_to_billed_demand_an_acknowledgement() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), seventy_legs("free")).unwrap();
        let error = check(&dir.0, "a", seventy_legs("billed").as_bytes(), &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("--ack-billing-change"), "{error}");
        assert_eq!(
            error.matches("--ack-billing-change=mistral-").count(),
            70,
            "every flipped leg must be named: {error}"
        );
    }

    #[test]
    fn parked_legs_absent_from_the_candidate_demand_no_acknowledgement() {
        let dir = Dir::new();
        fs::write(dir.0.join("llmux-a.toml"), seventy_legs("free")).unwrap();
        check(&dir.0, "a", candidate_without_parked_legs().as_bytes(), &[])
            .expect("a leg the candidate does not carry has no class to compare");
    }
}
