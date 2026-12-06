//! The class of a model as its provider's own metadata states it, where a
//! production scan has settled it. One source for the importer's discovery,
//! the config inventory, the doctor and CI: a leg whose `billing` disagrees
//! with a row here advertises or hides the wrong supply.
//!
//! These rows are exceptions a real answer from the provider proved. They
//! do not list every free model: a free verdict comes from reading the
//! provider's catalog, and a model no row names has an unknown class here,
//! which is never a contradiction.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogVerdict {
    Free,
    Billed,
    /// The model needs a plan (a subscription) this key does not have: the
    /// provider says so in its own metadata (`allowFree == false`). It
    /// leaves the free advertisement but is never parked and never ended:
    /// a key with the plan can use it.
    SubscriptionOnly,
    /// The signal is absent or the row does not carry it: never advertised.
    Unknown,
}

impl std::fmt::Display for CatalogVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Free => "free",
            Self::Billed => "billed",
            Self::SubscriptionOnly => "subscription_only",
            Self::Unknown => "unknown",
        })
    }
}

/// A model's class as the provider's own metadata states it, where that
/// is known (WO-SUPPLY-REPAIR follow-up, Chief of Staff db97cfa6). The
/// catalog signal alone mis-advertises a model whose price or plan changed
/// under it, so a row here decides the verdict after the catalog signal.
/// Account eligibility (top-ups, account count) is not a model fact and
/// never goes here: it is the ledger's account-level field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownModelTier {
    pub provider: &'static str,
    pub id: &'static str,
    pub verdict: CatalogVerdict,
}

/// One row per model whose class the provider's metadata settles. ids are
/// the provider's catalog ids, verbatim.
pub const KNOWN_MODEL_TIERS: &[KnownModelTier] = &[
    // CanTrust /api/models: `claude-fable-5.1` is paid (50% off), and the
    // superseded `claude-haiku-4.5` is not listed. Both were wired as free
    // and answered 402.
    KnownModelTier {
        provider: "cantrust",
        id: "anthropic/claude-fable-5.1",
        verdict: CatalogVerdict::Billed,
    },
    KnownModelTier {
        provider: "cantrust",
        id: "anthropic/claude-haiku-4.5",
        verdict: CatalogVerdict::Billed,
    },
    // Apinex /api/public/models: `allowFree == false` means subscription
    // only. These ten were wired as free and answered 402 (135 failures).
    KnownModelTier {
        provider: "apinex",
        id: "free/hy4-flash",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/mimo-v2.6-pro",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/hy4",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    // OpenDesign /model-credits/ §6: the Black Friday unlimited-usage
    // benefit names DeepSeek V4.1 Flash, Flash Eco, HunYuan 4 Flash and four
    // image models only. `glm-5.4` and `hy4-flash` are not in that list, and
    // the usage meter prices every one of their rows ("Not counted toward
    // Coding Plan quota", measured 2026-12-04); they are paid from prepaid
    // credit, so a `free` billing on them is a contradiction.
    KnownModelTier {
        provider: "opendesign",
        id: "deepseek-v4-1-flash",
        verdict: CatalogVerdict::Free,
    },
    KnownModelTier {
        provider: "opendesign",
        id: "glm-5.4",
        verdict: CatalogVerdict::Billed,
    },
    // HunYuan 4 Flash is the assumed counterpart of `hy4-flash` on the
    // public unlimited list; a dashboard price on it moves it to included.
    KnownModelTier {
        provider: "opendesign",
        id: "hy4-flash",
        verdict: CatalogVerdict::Free,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/claude-sonnet-4.6",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/claude-opus-4.6",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/gemini-3.1-pro",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/kimi-k2.8",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/mimo-v2.6-flash",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/minimax-m3",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    KnownModelTier {
        provider: "apinex",
        id: "free/muse-spark-1.3",
        verdict: CatalogVerdict::SubscriptionOnly,
    },
    // Kenari pricing: `hy4-flash` has `pricing.free == false`.
    KnownModelTier {
        provider: "kenari",
        id: "hy4-flash",
        verdict: CatalogVerdict::Billed,
    },
];

/// The known class of a model id at a provider, when the provider's
/// metadata settles it.
pub fn known_model_tier(provider: &str, id: &str) -> Option<CatalogVerdict> {
    KNOWN_MODEL_TIERS
        .iter()
        .find(|row| row.provider == provider && row.id == id)
        .map(|row| row.verdict)
}

/// The host a leg's `base_url` uses, for each table key whose leg host this
/// repository knows. A provider's catalog host and its leg host can differ
/// (Kenari lists at `kenari.id` and serves at `api.kenari.dev`), so the
/// catalog URL does not stand in for the leg host. A key with no row here
/// is never looked up: a leg on a host this table does not name has an
/// unknown class, which is never a contradiction.
pub const PROVIDER_LEG_HOSTS: &[(&str, &str)] = &[
    ("apinex", "apinex.bond"),
    ("kenari", "api.kenari.dev"),
    ("opendesign", "amr-link.open-design.ai"),
];

/// The table key for a `base_url`: the provider whose leg host is the
/// URL's host. `None` for a host no row names.
pub fn provider_for_base_url(base_url: &str) -> Option<&'static str> {
    let rest = base_url.rsplit("://").next().unwrap_or(base_url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    PROVIDER_LEG_HOSTS
        .iter()
        .find(|(_, catalog)| *catalog == host)
        .map(|(provider, _)| *provider)
}

/// Whether a leg's `billing` contradicts the class the provider's metadata
/// states for its model, and what the metadata says. `None` when the two
/// agree, or when no row settles the model's class.
pub fn billing_disagreement(
    base_url: &str,
    upstream_model: &str,
    billing: crate::model::Billing,
) -> Option<CatalogVerdict> {
    let provider = provider_for_base_url(base_url)?;
    let verdict = known_model_tier(provider, upstream_model)?;
    let agrees = match verdict {
        CatalogVerdict::Free => !billing.spends_money(),
        CatalogVerdict::Billed | CatalogVerdict::SubscriptionOnly => billing.spends_money(),
        CatalogVerdict::Unknown => true,
    };
    (!agrees).then_some(verdict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Billing;

    #[test]
    fn a_base_url_is_looked_up_by_its_host() {
        assert_eq!(
            provider_for_base_url("https://apinex.bond/api/public/models"),
            Some("apinex")
        );
        assert_eq!(
            provider_for_base_url("https://api.kenari.dev/v1"),
            Some("kenari")
        );
        // Kenari's catalog host is not its leg host.
        assert_eq!(
            provider_for_base_url("https://kenari.id/api/v1/models"),
            None
        );
        // CanTrust's leg host is not known here: only its catalog host is.
        assert_eq!(
            provider_for_base_url("https://api.cantrustai.xyz/api/models"),
            None
        );
        assert_eq!(provider_for_base_url("https://example.com/v1"), None);
    }

    #[test]
    fn an_unknown_class_is_never_a_disagreement() {
        assert_eq!(
            billing_disagreement("https://example.com/v1", "free/x", Billing::Free),
            None
        );
        assert_eq!(
            billing_disagreement("https://apinex.bond/api", "free/not-listed", Billing::Free),
            None
        );
    }

    #[test]
    fn the_class_decides_what_billing_must_be() {
        let url = "https://apinex.bond/api/public/models";
        assert_eq!(
            billing_disagreement(url, "free/gemini-3.1-pro", Billing::Free),
            Some(CatalogVerdict::SubscriptionOnly)
        );
        assert_eq!(
            billing_disagreement(url, "free/gemini-3.1-pro", Billing::Billed),
            None
        );
    }
}
