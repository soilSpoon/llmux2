use crate::{string, upstream::ProviderIdentity, xplabs, Connection, ImportOptions};
use llmux_types::provider::DEEPAI_TEXT_MODELS;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::SystemTime,
};

/// Builtin provider identities whose legs never bill or hit a shared quota at
/// probe rates: community/free endpoints. Everything else a connection can
/// reach is billed for sweep purposes — including Workers AI, whose daily
/// account cap this traffic consumes, and subscription portals like Nous and
/// Devin's paid models.
const FREE_PROVIDERS: &[&str] = &["aihorde", "duckduckgo-web", "github-models"];

/// Whether the emitted leg can spend money or shared quota when probed.
/// Every leg bills unless the config metadata marks it free: builtin legs on
/// the community endpoints in FREE_PROVIDERS, plan-independent offers the
/// reviewed `free_conditions` table names (`:free` variants, anonymous
/// allowances), reviewed free subsets (Kilo
/// verified-free models, XPLabs free routes — billed XPLabs routes never
/// reach this point — and Devin models the free-models list names), and
/// legs --free-providers evidence names. A custom node matches by node id
/// or host. A free plan on a builtin commercial provider (for example a
/// Gemini API key on the free tier) is account state, so its evidence must
/// name the export connection id: one free key never vouches for another key
/// of the same provider or host. Workers legs bill unless the evidence names
/// the Cloudflare account id in the leg's endpoint — Workers Free stops at
/// the daily allocation instead of billing overage, and a node claiming the
/// Cloudflare prefix or another account never proves that plan.
pub(super) fn billed(connection: &Connection, model: &str, policy: &Policy) -> bool {
    if connection.policy == ModelPolicy::Workers {
        return !workers_account(&connection.base_url).is_some_and(|account| {
            evidence_free(
                policy,
                &[FreeEvidence::WorkersAccount(account.to_owned())],
                model,
            )
        });
    }
    if connection.policy == ModelPolicy::DeepAiCode {
        if let Some(state) = &policy.deepai_code {
            return !crate::deepai_code::free(state, model);
        }
        // Without discovery state the connection keeps its pre-discovery
        // policy below; in particular, explicit `--free-providers` evidence
        // for a custom DeepAI node still marks it free.
    }
    if connection.policy == ModelPolicy::KiloFree || connection.base_url == xplabs::BASE_URL {
        return false;
    }
    // Plan-independent free offers the reviewed conditions table names —
    // provider-documented `:free` variants and per-IP anonymous allowances.
    if crate::free_conditions::asserts_free(&connection.base_url, model, connection.anonymous()) {
        return false;
    }
    // Alibaba DashScope's free quota is a per-model token allowance that
    // switches to pay-as-you-go once used, and the reviewed table states no
    // cap for it yet. A leg there stays billed until its allowance is a
    // ledger entry with a cap: evidence alone once marked such legs free and
    // the account was billed past the quota.
    if host(&connection.base_url) == "dashscope-intl.aliyuncs.com" {
        return !crate::free_conditions::has_allowance(&connection.base_url, model);
    }
    match &connection.provider {
        ProviderIdentity::Custom(id) => !evidence_free(
            policy,
            &[
                FreeEvidence::Node(id.clone()),
                FreeEvidence::Node(host(&connection.base_url)),
            ],
            model,
        ),
        ProviderIdentity::Builtin(id) if id == "deepai-code" => policy
            .deepai_code
            .as_ref()
            .is_none_or(|state| !crate::deepai_code::free(state, model)),
        ProviderIdentity::Builtin(id) if id == "devin-cli-agentic" => !policy
            .devin_free
            .as_ref()
            .is_some_and(|free| free.contains(model)),
        ProviderIdentity::Builtin(id) => {
            // The Google free tier is judged per key and model by a probe,
            // never by the model list: a key judged not free on a model
            // stays billed whatever any list or evidence row says, and a
            // key judged free is free for that model alone.
            if let Some(tier) = policy
                .google_tier
                .as_ref()
                .filter(|state| state.is_fresh(SystemTime::now()))
            {
                match tier.tier(&connection.source_id, model) {
                    Some(crate::google_tier::GoogleTier::NotFree) => return true,
                    Some(crate::google_tier::GoogleTier::Free) => return false,
                    None => {}
                }
            }
            // No verdict for this key and model: the documented "Not
            // available" list decides, and only a probe's 200 overrides it.
            if crate::google_tier::documented_unavailable(model) {
                return true;
            }
            !FREE_PROVIDERS.contains(&id.as_str())
                && !evidence_free(
                    policy,
                    &[FreeEvidence::Connection(connection.source_id.clone())],
                    model,
                )
        }
    }
}

/// The identity a `--free-providers` row vouches for. Each kind is its own
/// namespace: a row only ever matches the identity type it names, so a
/// provider-node id or host never vouches for a builtin key whose connection
/// id spells the same string, and a Workers account row never marks a custom
/// node free.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum FreeEvidence {
    /// A custom provider-node id or connection host (`kind` omitted or
    /// `"provider"`).
    Node(String),
    /// The export connection id of one builtin provider key
    /// (`kind = "connection"`).
    Connection(String),
    /// A Cloudflare account id on Workers Free
    /// (`kind = "workers-account"`).
    WorkersAccount(String),
}

/// Whether `--free-providers` evidence for any of `keys` covers `model`:
/// a whole-entry row, or a model list naming it.
fn evidence_free(policy: &Policy, keys: &[FreeEvidence], model: &str) -> bool {
    policy.free_custom.as_ref().is_some_and(|free| {
        keys.iter()
            .filter_map(|key| free.get(key))
            .any(|entry| entry.as_ref().is_none_or(|models| models.contains(model)))
    })
}

const WORKERS_PREFIX: &str = "https://api.cloudflare.com/client/v4/accounts/";

/// The account id in a Workers AI endpoint
/// (`https://api.cloudflare.com/client/v4/accounts/<id>/ai/v1`). Only that
/// exact shape — the one `Policy::load` builds — names an account.
fn workers_account(base_url: &str) -> Option<&str> {
    base_url
        .strip_prefix(WORKERS_PREFIX)?
        .strip_suffix("/ai/v1")
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

fn cloudflare_account_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn host(base_url: &str) -> String {
    let authority = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or("").to_owned(),
        None => authority.split(':').next().unwrap_or("").to_owned(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelPolicy {
    Any,
    Workers,
    KiloFree,
    DeepAiText,
    MorphUltra,
    DeepAiCode,
}

pub(super) struct External {
    pub reference: String,
    pub base_url: String,
}

/// Default requests-per-minute cap for imported Workers AI deployments,
/// overridable with `--workers-ai-rpm`.
pub(super) const WORKERS_DEFAULT_RPM: u32 = 30;

/// Hard daily cap on estimated input tokens for the shared Workers AI
/// credential, bound across every deployment on the account. Sized so a day
/// of worst-case billed usage stays under the documented 10,000-neuron free
/// daily allowance even when output (including hidden reasoning tokens) is
/// 5x the admitted input: the most expensive allowed model
/// (`@cf/qwen/qwen3.8-27b`) bills 290,909 neurons/M output tokens, and
/// 6,500 * (0.040909 + 5 * 0.290909) is about 9,720 neurons.
/// Emitted as a fixed UTC-midnight window, matching Cloudflare's daily
/// reset, so a burst late in one UTC day does not block the next day's
/// fresh allowance the way a sliding 24h window would.
pub(super) const WORKERS_TPD: u32 = 6_500;

pub(super) struct Policy {
    pub workers: Option<External>,
    pub workers_rpm: u32,
    workers_models: Option<HashSet<String>>,
    pub kilo_key: Option<String>,
    pub kilo_free: Option<HashSet<String>>,
    pub openrouter_replacements: bool,
    pub morph_ultra: bool,
    pub devin_free: Option<HashSet<String>>,
    /// Identities marked free by `--free-providers`, keyed by evidence kind.
    /// A `None` model set marks the whole identity free; a `Some` set marks
    /// only the listed upstream model ids free.
    pub free_custom: Option<HashMap<FreeEvidence, Option<HashSet<String>>>>,
    /// DeepAI Code discovery state (`--deepai-code-state`): its `free` set
    /// marks catalog ids free on the deepai-code connection.
    pub deepai_code: Option<crate::deepai_code::State>,
    /// Google AI Studio free-tier verdicts (`--google-tier-state`): a
    /// Google leg is free only for the models its key's probe judged free,
    /// and never for the ones judged not free, list or no list.
    pub google_tier: Option<crate::google_tier::State>,
    /// `file:` reference to the DeepAI Code session token
    /// (`--deepai-code-token-file`), rotated per harness session.
    pub deepai_code_token: Option<String>,
    /// Free XPLabs variants the sidecar beside the emitted config adds to the
    /// reviewed floor: `(combo, upstream id)`. Empty unless
    /// `xplabs-free-variants.json` states an entry's own zero-cost evidence.
    pub xplabs_free: Vec<(String, String)>,
}

fn reference(path: &Path) -> Result<String, String> {
    let path =
        std::path::absolute(path).map_err(|_| "could not resolve external credential path")?;
    let path = path
        .to_str()
        .ok_or("external credential path must be UTF-8")?;
    if path.contains(['\n', '\r']) {
        return Err("invalid external credential path".into());
    }
    Ok(format!("file:{path}"))
}

pub(super) fn zero(value: &Value) -> bool {
    if let Some(number) = value.as_number() {
        return number.as_u64() == Some(0);
    }
    value.as_str().is_some_and(|s| {
        let mut dots = 0;
        !s.is_empty()
            && s.bytes().any(|b| b == b'0')
            && s.bytes().all(|b| match b {
                b'0' => true,
                b'.' => {
                    dots += 1;
                    dots == 1
                }
                _ => false,
            })
    })
}

impl Policy {
    pub fn load(options: &ImportOptions<'_>) -> Result<Self, String> {
        let workers = match (options.cloudflare_account_id_file, options.cloudflare_token_file) {
            (None, None) => None,
            (Some(account), Some(token)) => {
                let account = fs::read_to_string(account).map_err(|_| "could not read Cloudflare account ID file")?;
                let account = account.trim();
                if !cloudflare_account_id(account) {
                    return Err("Cloudflare account ID must contain 32 hexadecimal characters".into());
                }
                Some(External { reference: reference(token)?, base_url: format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai/v1") })
            }
            _ => return Err("Cloudflare opt-in requires both --cloudflare-account-id-file and --cloudflare-token-file".into()),
        };
        let workers_models = options
            .workers_ai_models
            .map(|path| {
                let content = fs::read_to_string(path)
                    .map_err(|_| "could not read Workers AI model snapshot")?;
                let catalog: Value = serde_json::from_str(&content)
                    .map_err(|_| "invalid Workers AI model snapshot JSON")?;
                if catalog["success"] != true {
                    return Err("Workers AI model snapshot must be a successful API response");
                }
                let rows = catalog["result"]
                    .as_array()
                    .ok_or("Workers AI model snapshot requires a result array")?;
                rows.iter()
                    .map(|row| {
                        row["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                            .ok_or("Workers AI model snapshot requires a name on every model")
                    })
                    .collect::<Result<HashSet<_>, _>>()
            })
            .transpose()?;
        let kilo_free = options
            .kilo_free_models
            .map(|path| {
                let content =
                    fs::read_to_string(path).map_err(|_| "could not read Kilo free-model file")?;
                let catalog: Value =
                    serde_json::from_str(&content).map_err(|_| "invalid Kilo free-model JSON")?;
                let rows = catalog
                    .as_array()
                    .or_else(|| catalog["data"].as_array())
                    .ok_or("Kilo free-model JSON must be an array or a /models object with data")?;
                let mut free = HashSet::new();
                let mut rejected = HashSet::new();
                for row in rows {
                    let id = string(row, "id");
                    if id.is_empty() {
                        continue;
                    }
                    if zero(&row["pricing"]["prompt"]) && zero(&row["pricing"]["completion"]) {
                        free.insert(id.to_owned());
                    } else {
                        rejected.insert(id.to_owned());
                    }
                }
                free.retain(|id| !rejected.contains(id));
                Ok::<_, String>(free)
            })
            .transpose()?;
        let free_custom = options
            .free_providers
            .map(|path| {
                let content =
                    fs::read_to_string(path).map_err(|_| "could not read free-providers file")?;
                let rows: Value =
                    serde_json::from_str(&content).map_err(|_| "invalid free-providers JSON")?;
                let rows = rows
                    .as_array()
                    .ok_or("free-providers JSON must be an array")?;
                let mut free = HashMap::<FreeEvidence, Option<HashSet<String>>>::new();
                for row in rows {
                    let provider = string(row, "provider");
                    let evidence = string(row, "evidence");
                    if provider.is_empty() {
                        return Err(
                            "free-providers entry requires a provider (node id or host)".into()
                        );
                    }
                    if evidence.is_empty() {
                        return Err(format!("free-providers entry {provider} requires evidence"));
                    }
                    let model = string(row, "model");
                    if row.get("model").is_some() && model.is_empty() {
                        return Err(format!(
                            "free-providers entry {provider} has an empty model"
                        ));
                    }
                    let provider = match row.get("kind").map(|kind| kind.as_str()) {
                        None | Some(Some("provider")) => FreeEvidence::Node(
                            provider
                                .strip_prefix('[')
                                .and_then(|p| p.strip_suffix(']'))
                                .unwrap_or(provider)
                                .to_owned(),
                        ),
                        Some(Some("connection")) => FreeEvidence::Connection(provider.to_owned()),
                        Some(Some("workers-account")) if cloudflare_account_id(provider) => {
                            FreeEvidence::WorkersAccount(provider.to_owned())
                        }
                        Some(Some("workers-account")) => {
                            return Err(format!(
                                "free-providers entry {provider} must be a 32-hex Cloudflare account id"
                            ))
                        }
                        Some(_) => {
                            return Err(format!(
                                "free-providers entry {provider} has an unknown kind \
                                 (expected provider, connection, or workers-account)"
                            ))
                        }
                    };
                    if model.is_empty() {
                        free.insert(provider, None);
                    } else {
                        free.entry(provider)
                            .and_modify(|models| {
                                if let Some(models) = models {
                                    models.insert(model.to_owned());
                                }
                            })
                            .or_insert_with(|| Some(HashSet::from([model.to_owned()])));
                    }
                }
                Ok(free)
            })
            .transpose()?;
        if options.workers_ai_rpm.is_some() && workers.is_none() {
            return Err(
                "--workers-ai-rpm requires --cloudflare-account-id-file and --cloudflare-token-file"
                    .into(),
            );
        }
        if options.deepai_code_token_file.is_some() && options.deepai_code_state.is_none() {
            return Err("--deepai-code-token-file requires --deepai-code-state".into());
        }
        Ok(Self {
            workers,
            workers_rpm: options.workers_ai_rpm.unwrap_or(WORKERS_DEFAULT_RPM),
            workers_models,
            kilo_free,
            kilo_key: options.kilo_key_file.map(reference).transpose()?,
            openrouter_replacements: options.openrouter_replacements,
            morph_ultra: options.morph_ultra,
            devin_free: options
                .devin_models
                .map(crate::devin::free_models)
                .transpose()?,
            free_custom,
            deepai_code: options
                .deepai_code_state
                .map(crate::deepai_code::State::load)
                .transpose()?,
            google_tier: options
                .google_tier_state
                .map(crate::google_tier::State::load)
                .transpose()?,
            deepai_code_token: options.deepai_code_token_file.map(reference).transpose()?,
            // Filled from the sidecar beside the emitted config by the caller.
            xplabs_free: Vec::new(),
        })
    }

    pub fn model(&self, policy: ModelPolicy, model: &str) -> Result<String, &'static str> {
        match policy {
            ModelPolicy::Any | ModelPolicy::DeepAiCode => Ok(model.to_owned()),
            ModelPolicy::DeepAiText => DEEPAI_TEXT_MODELS
                .contains(&model)
                .then(|| model.to_owned())
                .ok_or("unsupported DeepAI text model"),
            ModelPolicy::Workers => {
                let mapped = workers_model(model)
                    .ok_or("unknown or deprecated Workers AI model (or requires paid access)")?;
                if self
                    .workers_models
                    .as_ref()
                    .is_some_and(|models| !models.contains(mapped))
                {
                    return Err("mapped model not present in Workers AI model snapshot");
                }
                Ok(mapped.to_owned())
            }
            ModelPolicy::KiloFree => match &self.kilo_free {
                None => Err("keyed Kilo requires --kilo-free-models; skipped to avoid cost"),
                Some(free) if free.contains(model) => Ok(model.to_owned()),
                Some(_) => Err("Kilo model not verified free for both prompt and completion"),
            },
            ModelPolicy::MorphUltra => crate::morph::ULTRA_MODELS
                .contains(&model)
                .then(|| model.to_owned())
                .ok_or("outside the reviewed Morph Ultra scope"),
        }
    }
}

pub(super) fn cloudflare(provider: &str) -> bool {
    matches!(
        provider,
        "cloudflare-direct" | "cfpd" | "cloudflare-playground" | "cfp"
    )
}

pub(super) fn kilo(provider: &str) -> bool {
    matches!(provider, "kilo" | "kilocode")
}

pub(super) fn workers_model(raw: &str) -> Option<&'static str> {
    let mut model = raw;
    while let Some((prefix, rest)) = model.split_once('/') {
        if cloudflare(prefix) || prefix == "@cf" {
            model = rest;
        } else {
            break;
        }
    }
    if model == "meta-llama/llama-3.3-70b-instruct-fp8-fast" {
        model = "meta/llama-3.3-70b-instruct-fp8-fast";
    }
    WORKERS
        .iter()
        .find(|id| id.strip_prefix("@cf/") == Some(model))
        .copied()
}

const WORKERS: &[&str] = &[
    // https://developers.cloudflare.com/workers-ai/models/gemma-4-26b-a4b-it/
    "@cf/google/gemma-4-26b-a4b-it",
    // https://developers.cloudflare.com/workers-ai/models/gpt-oss-20b/
    "@cf/openai/gpt-oss-20b",
    // https://developers.cloudflare.com/workers-ai/models/gpt-oss-120b/
    "@cf/openai/gpt-oss-120b",
    // https://developers.cloudflare.com/workers-ai/models/mistral-small-3.1-24b-instruct/
    "@cf/mistralai/mistral-small-3.1-24b-instruct",
    // https://developers.cloudflare.com/workers-ai/models/qwen3.8-27b/
    "@cf/qwen/qwen3.8-27b",
    // https://developers.cloudflare.com/workers-ai/models/llama-3.3-70b-instruct-fp8-fast/
    "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
    // https://developers.cloudflare.com/workers-ai/models/llama-4-scout-17b-16e-instruct/
    "@cf/meta/llama-4-scout-17b-16e-instruct",
    // https://developers.cloudflare.com/workers-ai/models/qwen2.5-coder-32b-instruct/
    "@cf/qwen/qwen2.5-coder-32b-instruct",
    // https://developers.cloudflare.com/workers-ai/models/granite-4.0-h-micro/
    "@cf/ibm-granite/granite-4.0-h-micro",
    // https://developers.cloudflare.com/workers-ai/models/glm-4.7-flash/
    "@cf/zai-org/glm-4.7-flash",
];

/// Upstream model IDs that cannot serve `/v1/chat/completions`: embedding or
/// typed-endpoint models the export lists as combo legs. llmux2 serves only
/// chat-class endpoints, so these are classified out at emit rather than
/// advertised as dead routes.
// https://docs.mistral.ai/capabilities/embeddings/overview/ (mistral-embed, codestral-embed)
// respan endpoint-type rejection observed on OCI probe sweep 2026-11-22 (span-01-lite)
pub(super) const NON_CHAT_MODELS: &[&str] = &["codestral-embed", "mistral-embed", "span-01-lite"];

/// Whether an emitted upstream model id resolves to a reviewed non-chat
/// model. Gateway-routed ids keep their routing path — e.g. a leg through
/// the respan node emits `openrouter/respan/span-01-lite` — so the match is
/// on the leaf segment, with any `:variant` suffix (`:free`, `:batch`)
/// stripped. The non-chat property belongs to the model itself, so a routed
/// `…/mistral-embed` drops too, while a different leaf (e.g.
/// `openrouter/respan/span-01-lite-v2` or `openrouter/openai/gpt-4o`) is
/// unaffected.
pub(super) fn non_chat(model: &str) -> bool {
    let leaf = model.rsplit('/').next().unwrap_or(model);
    let leaf = leaf.split_once(':').map_or(leaf, |(base, _)| base);
    NON_CHAT_MODELS.contains(&leaf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::ProviderIdentity;
    use serde_json::json;
    use std::time::Duration;

    fn connection(provider: ProviderIdentity, policy: ModelPolicy) -> crate::Connection {
        crate::Connection {
            headers: json!({}),
            source_id: "test".into(),
            provider,
            credential: None,
            kind: "openai_compat".into(),
            base_url: "https://example.com/v1".into(),
            priority: 0,
            policy,
        }
    }

    fn options_policy(
        devin_free: Option<HashSet<String>>,
        free_custom: Option<HashMap<FreeEvidence, Option<HashSet<String>>>>,
    ) -> Policy {
        Policy {
            workers: None,
            workers_rpm: WORKERS_DEFAULT_RPM,
            workers_models: None,
            kilo_key: None,
            kilo_free: None,
            openrouter_replacements: false,
            morph_ultra: false,
            devin_free,
            free_custom,
            deepai_code: None,
            google_tier: None,
            deepai_code_token: None,
            xplabs_free: Vec::new(),
        }
    }

    /// Alibaba DashScope's free quota bills past the cap. The reviewed table
    /// states no cap yet, so --free-providers evidence alone must not mark a
    /// DashScope leg free: it stays billed until a reviewed allowance exists.
    #[test]
    fn dashscope_legs_stay_billed_until_their_allowance_is_reviewed() {
        let custom = ProviderIdentity::Custom("dashscope".into());
        let policy = options_policy(
            None,
            Some(HashMap::from([
                (
                    FreeEvidence::Node("dashscope-intl.aliyuncs.com".into()),
                    None,
                ),
                (FreeEvidence::Node("example.com".into()), None),
            ])),
        );
        let mut dashscope = connection(custom.clone(), ModelPolicy::Any);
        dashscope.base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into();
        assert!(
            billed(&dashscope, "kimi-k2.7-code", &policy),
            "evidence alone must not mark a DashScope leg free without a reviewed cap"
        );
        // Another host given the same kind of evidence is free as before:
        // the refusal is DashScope's, not the evidence rule's.
        let other = connection(custom, ModelPolicy::Any);
        assert!(!billed(&other, "m", &policy));
    }

    /// freemodel.in Free plan is plan-gated (F2), so a leg is free only on
    /// --free-providers evidence, and a free billing marker that names a
    /// different model than the leg's upstream model is not evidence of a
    /// free route. This pins the importer's side of the three freemodel
    /// leaks the 2026-12-04 reading named.
    #[test]
    fn freemodel_legs_are_free_only_on_evidence_and_never_by_model_name() {
        let custom = ProviderIdentity::Custom("freemodel".into());
        let policy = options_policy(None, None);
        let mut leg = connection(custom.clone(), ModelPolicy::Any);
        leg.base_url = "https://freemodel.in/v1".into();
        assert!(
            billed(&leg, "free/gpt-6-luna", &policy),
            "without evidence a freemodel leg stays billed"
        );
        let policy = options_policy(
            None,
            Some(HashMap::from([(
                FreeEvidence::Node("freemodel.in".into()),
                None,
            )])),
        );
        assert!(
            !billed(&leg, "free/gpt-6-luna", &policy),
            "evidence for the host marks the leg free at import"
        );
        // The same leg routed to a mismatched upstream model is still
        // marked free by the importer: a model-name mismatch is not an
        // importer concern, the ledger's unknown-allowance rule holds it
        // at request time. The importer's verdict is recorded so a change
        // is a conscious one.
        assert!(!billed(&leg, "orcarouter-free-hy4-preview", &policy));
    }

    /// Morph's Ultra scope (Kimi K3.1 and the DeepSeek V4.1 Flash rows,
    /// abliterated included) is a list-price billing exception, not a free
    /// offer: the 2026-12-04 reading saw the account served on the
    /// abliterated row without a 403, which suggests privileged access but
    /// does not confirm it. No Morph leg is free at import, whatever its
    /// model, until an operator says so in the config.
    #[test]
    fn no_morph_leg_is_free_by_model_scope_alone() {
        let builtin = ProviderIdentity::Builtin("morph".into());
        let policy = options_policy(None, None);
        for model in [
            "morph-kimik31",
            "morph-dsv41flash",
            "morph-dsv41flash-1017",
            "morph-dsv41flash-abliterated",
        ] {
            assert!(
                billed(
                    &connection(builtin.clone(), ModelPolicy::MorphUltra),
                    model,
                    &policy
                ),
                "{model} is inside the Ultra scope and still billed"
            );
        }
    }

    #[test]
    fn billing_exceptions_never_mark_paid_or_quota_capped_legs_free() {
        let custom = ProviderIdentity::Custom("node".into());
        let builtin = |name: &str| ProviderIdentity::Builtin(name.into());
        let policy = options_policy(
            Some(HashSet::from(["devin-free-model".to_string()])),
            Some(HashMap::from([(
                FreeEvidence::Node("free-node".into()),
                None,
            )])),
        );

        // A custom provider node claiming the Cloudflare prefix shares the
        // capped Workers account — billed wherever it appears.
        assert!(billed(
            &connection(custom.clone(), ModelPolicy::Workers),
            "m",
            &policy
        ));
        // Paid Devin legs bill; only models the free listing names are free,
        // and with no listing every Devin leg is billed.
        assert!(billed(
            &connection(builtin("devin-cli-agentic"), ModelPolicy::Any),
            "swe-2",
            &policy
        ));
        assert!(!billed(
            &connection(builtin("devin-cli-agentic"), ModelPolicy::Any),
            "devin-free-model",
            &policy
        ));
        assert!(billed(
            &connection(builtin("devin-cli-agentic"), ModelPolicy::Any),
            "devin-free-model",
            &options_policy(None, None)
        ));
        // Subscription portals and commercial providers bill.
        assert!(billed(
            &connection(builtin("nous"), ModelPolicy::Any),
            "m",
            &policy
        ));
        assert!(billed(
            &connection(builtin("anthropic"), ModelPolicy::Any),
            "m",
            &policy
        ));
        // Community endpoints, Kilo verified-free and XPLabs free routes
        // stay sweepable.
        assert!(!billed(
            &connection(builtin("github-models"), ModelPolicy::Any),
            "m",
            &policy
        ));
        // Custom nodes bill until --free-providers proves them free: the
        // default policy bills them, and a listed node id or host is free.
        assert!(billed(
            &connection(custom.clone(), ModelPolicy::Any),
            "m",
            &policy
        ));
        let free_node = ProviderIdentity::Custom("free-node".into());
        assert!(!billed(
            &connection(free_node, ModelPolicy::Any),
            "m",
            &policy
        ));
        let host_listed = options_policy(
            None,
            Some(HashMap::from([(
                FreeEvidence::Node("example.com".into()),
                None,
            )])),
        );
        assert!(!billed(
            &connection(custom, ModelPolicy::Any),
            "m",
            &host_listed
        ));
        assert!(!billed(
            &connection(builtin("anthropic"), ModelPolicy::KiloFree),
            "m",
            &policy
        ));
        let mut xplabs = connection(builtin("anthropic"), ModelPolicy::Any);
        xplabs.base_url = crate::xplabs::BASE_URL.into();
        assert!(!billed(&xplabs, "m", &policy));
    }

    /// Red before, green after: measured 2026-12-05, five Google keys on
    /// the free tier. `gemini-3.1-pro-preview` is in every model list and
    /// answers 429 at `limit: 0`; the two gemma models answer 200. Before
    /// the probe verdicts a `--free-providers` row for the key (or a
    /// provider-wide row) marked the pro model free and the gemma legs were
    /// only as free as the evidence said.
    #[test]
    fn google_legs_are_free_where_the_probe_said_so_and_nowhere_else() {
        let gemini_url = "https://generativelanguage.googleapis.com/v1beta/openai";
        let key = |source: &str| {
            let mut c = connection(ProviderIdentity::Builtin("gemini".into()), ModelPolicy::Any);
            c.source_id = source.into();
            c.base_url = gemini_url.into();
            c
        };
        // An evidence row that would mark the whole key free, as a model
        // list read without probes once did.
        let eager = options_policy(
            None,
            Some(HashMap::from([(
                FreeEvidence::Connection("google-1".into()),
                None,
            )])),
        );
        let mut policy = Policy {
            workers: None,
            workers_rpm: 0,
            workers_models: None,
            kilo_key: None,
            kilo_free: None,
            openrouter_replacements: false,
            morph_ultra: false,
            devin_free: None,
            free_custom: eager.free_custom.clone(),
            deepai_code: None,
            google_tier: Some(crate::google_tier::State {
                free: HashMap::from([(
                    "google-1".to_string(),
                    vec![
                        "gemma-4-26b-a4b-it".to_string(),
                        "gemma-4-31b-it".to_string(),
                    ],
                )]),
                not_free: HashMap::from([(
                    "google-1".to_string(),
                    vec!["gemini-3.1-pro-preview".to_string()],
                )]),
                judged_at: SystemTime::now(),
            }),
            deepai_code_token: None,
            xplabs_free: Vec::new(),
        };
        // Red: the listed pro model is not free on the free tier.
        assert!(billed(&key("google-1"), "gemini-3.1-pro-preview", &policy));
        // Green: the gemma legs are free, one per key that probed 200.
        assert!(!billed(&key("google-1"), "gemma-4-26b-a4b-it", &policy));
        assert!(!billed(&key("google-1"), "gemma-4-31b-it", &policy));
        // A key with no verdict keeps the evidence rule it had: no
        // evidence row for `google-2`, so its legs stay billed.
        assert!(billed(&key("google-2"), "gemma-4-26b-a4b-it", &policy));
        // The documented "Not available" models are never free on a key
        // with no verdict for them, whatever the evidence row says.
        for model in [
            "gemini-3.1-pro-preview",
            "gemini-4-argon",
            "gemini-4-carbon",
            "gemini-4-neon",
        ] {
            assert!(billed(&key("google-2"), model, &policy), "{model}");
        }
        // A probe's 200 on such a model still wins over the document.
        policy
            .google_tier
            .as_mut()
            .unwrap()
            .free
            .insert("google-2".to_string(), vec!["gemini-4-argon".to_string()]);
        assert!(!billed(&key("google-2"), "gemini-4-argon", &policy));
        // A stale state is not applied: a not-free verdict outside the
        // documented list lapses and the evidence row rules again. The
        // key's free list no longer names the model, so the verdict is the
        // one word on it.
        {
            let state = policy.google_tier.as_mut().unwrap();
            state
                .free
                .get_mut("google-1")
                .unwrap()
                .retain(|model| model != "gemma-4-31b-it");
            state
                .not_free
                .insert("google-1".to_string(), vec!["gemma-4-31b-it".to_string()]);
        }
        assert!(billed(&key("google-1"), "gemma-4-31b-it", &policy));
        policy.google_tier.as_mut().unwrap().judged_at =
            SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        assert!(!billed(&key("google-1"), "gemma-4-31b-it", &policy));
        // The documented seed needs no fresh state.
        assert!(billed(&key("google-1"), "gemini-4-neon", &policy));
    }

    #[test]
    fn free_plan_evidence_binds_to_one_builtin_key_or_workers_account() {
        let on = |provider: &str, source: &str, policy: ModelPolicy, base_url: &str| {
            let mut c = connection(ProviderIdentity::Builtin(provider.into()), policy);
            c.source_id = source.into();
            c.base_url = base_url.into();
            c
        };
        let gemini_url = "https://generativelanguage.googleapis.com/v1beta/openai";
        let account = "0123456789abcdef0123456789abcdef";
        let workers_url = format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai/v1");
        let other_url =
            "https://api.cloudflare.com/client/v4/accounts/ffffffffffffffffffffffffffffffff/ai/v1";
        let evidence = options_policy(
            None,
            Some(HashMap::from([
                (
                    FreeEvidence::Connection("free-key".into()),
                    Some(HashSet::from(["gemini-3.1-flash-lite".to_string()])),
                ),
                (
                    FreeEvidence::WorkersAccount(account.into()),
                    Some(HashSet::from(["@cf/openai/gpt-oss-20b".to_string()])),
                ),
                (FreeEvidence::Connection("groq-free".into()), None),
                // Provider-wide rows cannot vouch for an account's plan.
                (FreeEvidence::Node("gemini".into()), None),
                (
                    FreeEvidence::Node("generativelanguage.googleapis.com".into()),
                    None,
                ),
                (FreeEvidence::Node("api.cloudflare.com".into()), None),
            ])),
        );

        // The listed free-tier key is free only for the models it names.
        let free_key = on("gemini", "free-key", ModelPolicy::Any, gemini_url);
        assert!(!billed(&free_key, "gemini-3.1-flash-lite", &evidence));
        assert!(billed(&free_key, "gemini-3.1-pro-preview", &evidence));
        // Another key of the same provider and host stays billed even though
        // provider-id and host rows exist.
        let paid_key = on("gemini", "paid-key", ModelPolicy::Any, gemini_url);
        assert!(billed(&paid_key, "gemini-3.1-flash-lite", &evidence));
        // A connection listed without a model is free as a whole.
        let groq = on(
            "groq",
            "groq-free",
            ModelPolicy::Any,
            "https://api.groq.com/openai/v1",
        );
        assert!(!billed(&groq, "openai/gpt-oss-20b", &evidence));
        assert!(billed(
            &free_key,
            "gemini-3.1-flash-lite",
            &options_policy(None, None)
        ));

        // Workers legs are free only on the listed account and model.
        let workers = on(
            "workers-ai",
            "workers-ai-opt-in",
            ModelPolicy::Workers,
            &workers_url,
        );
        assert!(!billed(&workers, "@cf/openai/gpt-oss-20b", &evidence));
        assert!(billed(
            &workers,
            "@cf/meta/llama-3.1-8b-instruct",
            &evidence
        ));
        let other = on(
            "workers-ai",
            "workers-ai-opt-in",
            ModelPolicy::Workers,
            other_url,
        );
        assert!(billed(&other, "@cf/openai/gpt-oss-20b", &evidence));
        // A node id claiming the Cloudflare prefix never proves the plan.
        let mut claimed = connection(
            ProviderIdentity::Custom(account.into()),
            ModelPolicy::Workers,
        );
        claimed.base_url = "https://example.com/v1".into();
        assert!(billed(&claimed, "@cf/openai/gpt-oss-20b", &evidence));
        assert!(billed(
            &workers,
            "@cf/openai/gpt-oss-20b",
            &options_policy(None, None)
        ));
    }

    /// Loads `rows` as a `--free-providers` file.
    fn load_free(rows: Value) -> Result<Policy, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("free-providers.json");
        fs::write(&path, rows.to_string()).unwrap();
        Policy::load(&ImportOptions {
            free_providers: Some(&path),
            ..ImportOptions::default()
        })
    }

    #[test]
    fn free_evidence_never_crosses_identity_types() {
        const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
        let gemini_url = "https://generativelanguage.googleapis.com/v1beta/openai";
        let workers_url = format!("https://api.cloudflare.com/client/v4/accounts/{ACCOUNT}/ai/v1");
        let builtin = |source: &str, base_url: &str, policy: ModelPolicy| {
            let mut c = connection(ProviderIdentity::Builtin("gemini".into()), policy);
            c.source_id = source.into();
            c.base_url = base_url.into();
            c
        };
        let custom =
            |node: &str| connection(ProviderIdentity::Custom(node.into()), ModelPolicy::Any);
        let policy = load_free(json!([
            // Provider-node rows (the default kind): node id or host.
            {"provider": "gemini", "evidence": "e"},
            {"provider": "generativelanguage.googleapis.com", "evidence": "e"},
            {"provider": ACCOUNT, "evidence": "e"},
            // Typed rows for one builtin key and one Workers account.
            {"provider": "free-key", "kind": "connection", "evidence": "e"},
            {"provider": "node-x", "kind": "connection", "evidence": "e"},
            {"provider": "fedcba9876543210fedcba9876543210", "kind": "workers-account", "evidence": "e"},
        ]))
        .unwrap();

        // Provider-id and host rows never vouch for a builtin key whose
        // connection id happens to equal them.
        assert!(billed(
            &builtin("gemini", gemini_url, ModelPolicy::Any),
            "m",
            &policy
        ));
        assert!(billed(
            &builtin(
                "generativelanguage.googleapis.com",
                gemini_url,
                ModelPolicy::Any
            ),
            "m",
            &policy
        ));
        // A node row never proves a Workers account's plan.
        assert!(billed(
            &builtin("workers-ai-opt-in", &workers_url, ModelPolicy::Workers),
            "m",
            &policy
        ));
        // Connection and account rows never mark a custom node free.
        assert!(billed(&custom("node-x"), "m", &policy));
        assert!(billed(
            &custom("fedcba9876543210fedcba9876543210"),
            "m",
            &policy
        ));
        // Each typed row still covers its own identity.
        assert!(!billed(
            &builtin("free-key", gemini_url, ModelPolicy::Any),
            "m",
            &policy
        ));
        assert!(!billed(&custom("gemini"), "m", &policy));
        assert!(!billed(
            &builtin(
                "workers-ai-opt-in",
                "https://api.cloudflare.com/client/v4/accounts/fedcba9876543210fedcba9876543210/ai/v1",
                ModelPolicy::Workers
            ),
            "m",
            &policy
        ));
    }

    #[test]
    fn free_evidence_rejects_unknown_kinds_and_malformed_accounts() {
        for row in [
            json!({"provider": "k", "kind": "host", "evidence": "e"}),
            json!({"provider": "k", "kind": "", "evidence": "e"}),
            json!({"provider": "not-an-account", "kind": "workers-account", "evidence": "e"}),
            json!({"provider": "0123456789ABCDEF0123456789ABCDEF0", "kind": "workers-account", "evidence": "e"}),
        ] {
            assert!(
                load_free(json!([row])).is_err(),
                "{row} must abort the import"
            );
        }
    }

    #[test]
    fn workers_account_parses_only_the_workers_endpoint() {
        assert_eq!(
            workers_account("https://api.cloudflare.com/client/v4/accounts/abc/ai/v1"),
            Some("abc")
        );
        for url in [
            "https://api.cloudflare.com/client/v4/accounts/abc",
            "https://api.cloudflare.com/client/v4/accounts/abc/ai",
            "https://evil.example/client/v4/accounts/abc/ai/v1",
            "https://api.cloudflare.com/client/v4/accounts//ai/v1",
        ] {
            assert_eq!(workers_account(url), None, "{url}");
        }
    }

    #[test]
    fn glm_47_flash_emits_only_when_the_snapshot_allows_it() {
        let glm = "cfpd/zai-org/glm-4.7-flash";
        let mut policy = options_policy(None, None);
        // Without a snapshot the exact mapping is emitted.
        assert_eq!(
            policy.model(ModelPolicy::Workers, glm).as_deref(),
            Ok("@cf/zai-org/glm-4.7-flash")
        );
        // A snapshot that omits the id fails closed.
        policy.workers_models = Some(HashSet::from(["@cf/openai/gpt-oss-20b".to_string()]));
        assert_eq!(
            policy.model(ModelPolicy::Workers, glm),
            Err("mapped model not present in Workers AI model snapshot")
        );
        // A snapshot that lists it emits the exact id.
        policy.workers_models = Some(HashSet::from(["@cf/zai-org/glm-4.7-flash".to_string()]));
        assert_eq!(
            policy.model(ModelPolicy::Workers, glm).as_deref(),
            Ok("@cf/zai-org/glm-4.7-flash")
        );
    }

    #[test]
    fn host_extraction_strips_port_userinfo_and_ipv6_brackets() {
        assert_eq!(host("https://example.com:8443/v1"), "example.com");
        assert_eq!(host("http://[2001:db8::1]:8080/v1"), "2001:db8::1");
        assert_eq!(host("http://[::1]/v1"), "::1");
        assert_eq!(host("https://user:pass@example.com/v1"), "example.com");
        assert_eq!(host("example.com/v1"), "example.com");
    }

    #[test]
    fn non_chat_classification_matches_routed_leaf_and_variant() {
        for id in [
            "span-01-lite",
            "openrouter/respan/span-01-lite",
            "openrouter/respan/span-01-lite:free",
            "mistral-embed",
            "openrouter/mistralai/codestral-embed",
        ] {
            assert!(non_chat(id), "{id}");
        }
        for id in [
            "",
            "openrouter/openai/gpt-4o",
            "openrouter/respan/span-01-lite-v2",
            "span-01-lite-plus",
            "openrouter/",
            ":free",
        ] {
            assert!(!non_chat(id), "{id}");
        }
    }

    #[test]
    fn cost_metadata_is_exact_and_does_not_accept_float_underflow() {
        for price in [json!(0), json!("0"), json!("0.00000")] {
            assert!(zero(&price));
        }
        for price in [
            json!(null),
            json!(false),
            json!("free"),
            json!("1e-999"),
            json!("0.000000000000001"),
            json!(0.0),
            json!(-1),
            json!("0..0"),
        ] {
            assert!(!zero(&price));
        }
    }

    #[test]
    fn workers_allowlist_uses_exact_official_ids_and_never_revives_deprecated_models() {
        for id in WORKERS {
            assert_eq!(workers_model(id), Some(*id));
        }
        assert_eq!(
            workers_model("meta-llama/llama-3.3-70b-instruct-fp8-fast"),
            Some("@cf/meta/llama-3.3-70b-instruct-fp8-fast")
        );
        // OmniRoute's cfp/cfpd spellings of GLM-4.7 Flash, a Workers Free
        // model (no "Paid access required" notice on its model page).
        for raw in [
            "zai-org/glm-4.7-flash",
            "cfpd/zai-org/glm-4.7-flash",
            "cloudflare-playground/zai-org/glm-4.7-flash",
        ] {
            assert_eq!(
                workers_model(raw),
                Some("@cf/zai-org/glm-4.7-flash"),
                "{raw}"
            );
        }
        // Recognized Cloudflare prefixes, stacked or not, only name the same
        // Workers model, so they normalize to the exact ID.
        for raw in [
            "cfpd/@cf/zai-org/glm-4.7-flash",
            "@cf/@cf/zai-org/glm-4.7-flash",
        ] {
            assert_eq!(
                workers_model(raw),
                Some("@cf/zai-org/glm-4.7-flash"),
                "{raw}"
            );
        }
        // Exact-ID boundary: suffixed, case-variant, and truncated spellings,
        // and nesting under an unrecognized namespace (`evil/`), must not
        // reach the shared capped Workers account.
        for raw in [
            "zai-org/glm-4.7-flash-attacker",
            "cfpd/zai-org/glm-4.7-flash-attacker",
            "@cf/zai-org/glm-4.7-flash-attacker",
            "evil/zai-org/glm-4.7-flash",
            "evil/@cf/zai-org/glm-4.7-flash",
            "zai-org/GLM-4.7-Flash",
            "ZAI-ORG/glm-4.7-flash",
            "zai-org/glm-4.7",
            "zai-org/glm-4.7-fla",
            "glm-4.7-flash",
        ] {
            assert!(workers_model(raw).is_none(), "{raw}");
        }
        for model in [
            "",
            "meta/llama-3.2-1b-instruct",
            "meta/llama-3.2-3b-instruct",
            "meta/llama-3.1-8b-instruct-fp8",
            "qwen/qwen3-30b-a3b-fp8",
            "moonshotai/kimi-k2.6",
            "deepseek-ai/deepseek-v4-flash-0731",
            "zai-org/glm-5.3",
        ] {
            assert!(workers_model(model).is_none(), "{model}");
        }
    }

    /// Neurons billed per million input/output tokens for each allowlisted
    /// model, from https://developers.cloudflare.com/workers-ai/platform/pricing/.
    /// The shared credential's `WORKERS_TPD` must keep a day of worst-case
    /// billed usage — admitted input plus output (including hidden reasoning
    /// tokens) up to 5x larger — under the 10,000-neuron free daily allowance.
    /// Adding a pricier model without lowering the cap fails this test.
    const WORKERS_NEURON_RATES: &[(&str, u64, u64)] = &[
        ("@cf/google/gemma-4-26b-a4b-it", 9_091, 27_273),
        ("@cf/openai/gpt-oss-20b", 18_182, 27_273),
        ("@cf/openai/gpt-oss-120b", 31_818, 68_182),
        (
            "@cf/mistralai/mistral-small-3.1-24b-instruct",
            31_876,
            50_488,
        ),
        ("@cf/qwen/qwen3.8-27b", 40_909, 290_909),
        ("@cf/meta/llama-3.3-70b-instruct-fp8-fast", 26_668, 204_805),
        ("@cf/meta/llama-4-scout-17b-16e-instruct", 24_545, 77_273),
        ("@cf/qwen/qwen2.5-coder-32b-instruct", 60_000, 90_909),
        ("@cf/ibm-granite/granite-4.0-h-micro", 1_542, 10_158),
        ("@cf/zai-org/glm-4.7-flash", 5_500, 36_400),
    ];

    #[test]
    fn workers_daily_cap_stays_under_the_free_neuron_allowance() {
        let mut rated: Vec<_> = WORKERS_NEURON_RATES.iter().map(|(id, ..)| *id).collect();
        let mut allowed: Vec<_> = WORKERS.to_vec();
        rated.sort();
        allowed.sort();
        assert_eq!(allowed, rated, "every allowed model needs a neuron rate");
        let worst_per_million = WORKERS_NEURON_RATES
            .iter()
            .map(|(_, input, output)| input + 5 * output)
            .max()
            .unwrap();
        let neurons_per_day = u64::from(WORKERS_TPD) * worst_per_million / 1_000_000;
        assert!(
            neurons_per_day < 10_000,
            "WORKERS_TPD bills {neurons_per_day} neurons/day at the worst allowed \
             model (1,495,454 neurons/M for qwen3.8-27b); the free allowance is 10,000"
        );
    }
}
