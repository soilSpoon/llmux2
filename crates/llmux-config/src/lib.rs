//! Parse and validate an immutable MVP routing configuration.

mod gemini_supply;
mod model_identity;
pub mod parked_legs;
pub mod retire_credentials;

use model_identity::{eco_upstream_identity_exception, is_eco_upstream_model};

pub use model_identity::{
    approved_upgrade_shape_exception, exact_first_upgrade_shape_exception,
    known_variant_upstream_mismatch, model_identity_conflict, restored_response_model,
    same_serving_model, snapshot_retarget, upgrade_substitution_conflict,
    variant_substitution_pair, IdentityConflict, UpgradeSubstitutionConflict,
    ECO_UPSTREAM_IDENTITY_EXCEPTIONS, ECO_UPSTREAM_MODEL, SERVING_VARIANTS, SKU_TOKENS,
};

use http::{HeaderName, Uri};
use llmux_types::{
    provider, AcpAgentSpec, AcpSessionMode, AutoClawState, Billing, CanonicalModel, Capabilities,
    CatalogVerdict, ChatRequestField, ContextOverflow, Deployment, DeploymentIdx, ErrorKind,
    FixedUnit, FixedWindowSpec, NousState, ProviderKind, QuotaSpec, SubscriptionGuard,
    TrafficClass, DEFAULT_TRIP_429S,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use thiserror::Error;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Default period between balance re-checks of one parked credential.
const DEFAULT_LEDGER_RECHECK_SECS: u64 = 6 * 3600;
const DEFAULT_LEG_STATE_POLL_INTERVAL_SECS: u64 = 60;
const MAX_TIMEOUT_MS: u64 = 86_400_000;
const DEFAULT_MAX_REQUEST_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_REQUEST_BODY_MEMORY_BYTES: u64 = 1024 * 1024;
const DEFAULT_REQUEST_BODY_SPOOL_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not read configuration: {0}")]
    Read(#[source] std::io::Error),
    #[error("invalid configuration syntax or field type at byte {offset}")]
    Parse { offset: usize },
    #[error("{0}")]
    Invalid(String),
}

/// Whether a free deployment targets OpenCode's client-restricted hosted
/// inference API. The public host is blocked regardless of adapter; the
/// `opencode` adapter's default and compatibility paths are also blocked on
/// alternate hosts.
pub fn is_restricted_opencode_free_route(
    provider: &ProviderKind,
    billing: Billing,
    base_url: &Uri,
) -> bool {
    if billing != Billing::Free {
        return false;
    }
    let hosted = base_url.host().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("opencode.ai")
    });
    hosted
        || (provider.0.as_ref() == provider::OPENCODE && base_url.path().starts_with("/inference/"))
}

pub struct ServerConfig {
    pub listen: SocketAddr,
    pub client_keys: Box<[Arc<str>]>,
    /// Model-name policy per `client_keys` entry; `None` leaves the key unrestricted.
    pub key_policies: Box<[Option<KeyPolicy>]>,
    /// Glob patterns matching requested model names no key may use.
    pub deny: Box<[String]>,
    pub request_timeout: Duration,
    /// Maximum accepted inbound request body size in bytes.
    pub max_request_bytes: usize,
    /// Inbound bytes buffered in memory before the body rolls over to disk.
    pub request_body_memory_bytes: usize,
    /// Directory holding immutable request-body spool files.
    pub request_body_spool_dir: PathBuf,
    /// Total bytes of in-flight spooled request bodies admitted at once.
    pub request_body_spool_budget_bytes: u64,
    pub shutdown_timeout: Duration,
    pub drain_grace: Duration,
    pub expose_routing_headers: bool,
    pub dashboard_key: Option<Arc<str>>,
    /// Append-only JSONL file for per-request routing records.
    pub request_log: Option<PathBuf>,
    /// Inbound header whose value is hashed into the end-user id. `None` disables the feature.
    pub end_user_header: Option<HeaderName>,
    /// Secret mixed into the end-user hash. Present only when `end_user_header` is set.
    pub end_user_salt: Option<Arc<str>>,
    /// When the header is absent, hash the OpenAI `user` body field. Default true if the header is set.
    pub end_user_from_body: bool,
    pub remote_images: RemoteImages,
    /// Decoded byte cap for inline `data:` and Anthropic base64 images. `None` is unlimited.
    pub max_image_bytes: Option<u64>,
    /// Where the runtime leg state file lives. `None` means
    /// `llmux-leg-state.toml` next to the active config file.
    pub leg_state_path: Option<PathBuf>,
    /// Where client-version trackers keep their state, one file per tracked
    /// provider (`deepai_code.json`). Set, the gateway tracks the lane value
    /// DeepAI Code insists on (`X-DeepAI-Code-Theos`) instead of sending the
    /// deployment header's configured value, and a 426 re-reads it once.
    /// `None` sends the configured header, as before.
    pub client_version_state_dir: Option<PathBuf>,
    /// How often a credential parked by a balance 402 is re-checked by the
    /// free-limit ledger: the park lasts this long and then releases the
    /// legs for one attempt.
    pub ledger_recheck: Duration,
    /// How often the runtime leg state file is re-read while running, so a
    /// park, a recovery or a billing correction written by discovery applies
    /// without a reload or a redeploy. `None` turns the re-read off: the
    /// file is then read at start and on `/admin/reload` only.
    pub leg_state_poll_interval: Option<Duration>,
    /// Character filters that strip CJK ideographs, kana and Cyrillic from
    /// ordinary prose of a streamed or completed response. Empty (the
    /// default) keeps every response byte-identical to the unfiltered path.
    pub char_filters: Box<[CharFilterRule]>,
}

/// One `[[server.char_filters]]` entry: which requests it applies to and
/// which unmarked proper nouns survive it.
#[derive(Debug, PartialEq, Eq)]
pub struct CharFilterRule {
    /// Glob patterns on the requested model name. Empty matches every model.
    pub models: Box<[String]>,
    /// Indices into `server.client_keys`. Empty matches every key.
    pub keys: Box<[usize]>,
    /// Names, up to [`CHAR_FILTER_NAME_MAX_CHARS`] characters each, kept
    /// verbatim when they appear without quotes or code marks.
    pub names: Box<[String]>,
}

/// Longest name the look-ahead compares, in characters.
pub const CHAR_FILTER_NAME_MAX_CHARS: usize = 8;

/// Whether chat requests may carry an http(s) image URL.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RemoteImages {
    #[default]
    Allow,
    Reject,
}

/// Glob allowlist/blocklist restricting which requested model names one
/// gateway client key may use. An empty `models` allows every name;
/// `blocked` matches are then subtracted.
pub struct KeyPolicy {
    pub models: Box<[String]>,
    pub blocked: Box<[String]>,
    /// Free-only key: billed legs are ineligible unless explicitly allowed.
    pub free_only: bool,
    /// Exact requested model IDs that may use billed legs on a free-only key.
    pub billed_allow: Box<[String]>,
    /// Opt-in that widens a free-only key to `owned_subscription` legs. Only
    /// valid together with `free_only`; probes and other keys never get it.
    pub owned_subscription: bool,
    /// Server-assigned accounting class for requests authenticated by this key.
    pub traffic_class: Option<TrafficClass>,
}

pub struct RoutingConfig {
    pub max_attempts: usize,
    pub fallback_on: Box<[ErrorKind]>,
}

pub struct CooldownConfig {
    pub default: Duration,
    pub max: Duration,
    /// Cap for authoritative quota resets. Provider-reported resets (daily,
    /// monthly) can outlast `max` by days; estimates never do.
    pub quota_max: Duration,
}

pub struct ApiKey {
    pub provider: ProviderKind,
    pub key: Arc<str>,
}

#[derive(Debug)]
pub struct CredentialMeta {
    pub provider: ProviderKind,
    pub oauth: bool,
}

/// USD list price per one million tokens for one usage row.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    /// Uncached input tokens.
    pub input: f64,
    /// Cache-read input tokens (reported as a subset of input tokens).
    pub cached_input: f64,
    pub output: f64,
}

/// Account-level response body format of a budget guard's usage endpoint.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageFormat {
    /// `GET <usage_url>?start=YYYY-MM-DD&end=YYYY-MM-DD` returning
    /// `days[].models[]` token counts (Morph account usage).
    #[default]
    Morph,
    /// `GET <usage_url>` returning the account's plan allowance for today
    /// as `ultraDailyAllowance {date, limit, spent, resetsAt}` (Morph Ultra,
    /// <https://docs.morphllm.com/api-reference/endpoint/account-usage-get>).
    /// The guard parks its legs once `limit - spent` is at or below the
    /// guard's `internal_budget_usd`, read as the reserve to keep. `spent`
    /// covers the whole account, so no per-model prices are needed and no
    /// `external_models` split applies; a `null` allowance (the key is not
    /// on the plan) parks the legs until the source reports one again.
    MorphUltraAllowance,
}

/// Daily internal-spend guard on one account credential. The account's daily
/// allowance is shared with traffic that never passes through this gateway;
/// usage rows named in `external_models` are attributed to that outside
/// traffic, every other row is internal. When the internal list-price spend for
/// the current UTC day reaches `internal_budget_usd`, every deployment on
/// `credential` plus the extra `deployments` is parked until the next 00:00 UTC.
#[derive(Clone, Debug)]
pub struct BudgetGuard {
    pub id: Arc<str>,
    pub credential: Arc<str>,
    /// Extra exact deployment ids parked with the credential's deployments
    /// (for example fallback legs that reach the same account indirectly).
    pub deployments: Box<[Arc<str>]>,
    pub usage_url: Uri,
    pub usage_format: UsageFormat,
    pub internal_budget_usd: f64,
    pub external_models: Box<[String]>,
    pub prices: HashMap<String, ModelPrice>,
    pub poll_interval: Duration,
}

/// Synthetic trusted budget input for one named shared-credit pool. The
/// optional fields are intentionally not filled in by the gateway: when an
/// operator leaves one absent the pool is incomplete and admission must fail
/// closed rather than infer a provider ledger shape.
#[derive(Clone, Debug, PartialEq)]
pub struct CreditPool {
    pub name: Arc<str>,
    pub budget_micros: Option<u64>,
    pub reserve_micros_per_request: u64,
    pub reset_at: Option<SystemTime>,
    pub valid_until: Option<SystemTime>,
}

/// A provider whose machine-readable catalog marks its free models, read by
/// the server's discovery loop. The kind fixes the catalog's default URL,
/// the deployment adapter and the answer shape the parser reads; adding a
/// provider means adding a kind here and its parser in llmux-server.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum FreeCatalogKind {
    /// Accepted for backward-compatible config parsing only. OpenCode's free
    /// chat access is restricted to its own client, so the gateway never polls
    /// this kind or overlays its cached entries.
    #[serde(rename = "opencode_zen")]
    OpenCodeZen,
    /// <https://ai-gateway.kilo.ai/api/v1/models>: free on an explicit
    /// `isFree == true`, minus entries whose `expiration_date` has passed.
    #[serde(rename = "kilo")]
    Kilo,
    /// <https://api.orcarouter.ai/api/free-package/public>: the anonymous
    /// free package; an entry is free only on an explicit `is_free_tier ==
    /// true` with a non-empty `free_alias` under a `success == true`, active
    /// package. The aggregator's own rotating `orcarouter/free` alias is
    /// never registered.
    #[serde(rename = "orcarouter_free")]
    OrcaRouterFree,
}

impl FreeCatalogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenCodeZen => "opencode_zen",
            Self::Kilo => "kilo",
            Self::OrcaRouterFree => "orcarouter_free",
        }
    }

    pub fn default_catalog_url(self) -> &'static str {
        match self {
            Self::OpenCodeZen => "https://opencode.ai/inference/v1/models",
            Self::Kilo => "https://ai-gateway.kilo.ai/api/v1/models",
            Self::OrcaRouterFree => "https://api.orcarouter.ai/api/free-package/public",
        }
    }

    pub fn default_prefix(self) -> &'static str {
        match self {
            Self::OpenCodeZen => "opencode",
            Self::Kilo => "kilo",
            Self::OrcaRouterFree => "orcarouter",
        }
    }

    pub fn default_provider(self) -> &'static str {
        match self {
            Self::OpenCodeZen => provider::OPENCODE,
            Self::Kilo => provider::OPENAI_COMPAT,
            Self::OrcaRouterFree => provider::OPENAI_COMPAT,
        }
    }

    /// The discovered deployments' upstream base URL when the spec does not
    /// override it. Explicit even where the provider adapter carries the same
    /// default: a credentialed catalog's deployments take their provider from
    /// the credential, which has no such default.
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::OpenCodeZen => Some(provider::OPENCODE_BASE_URL),
            Self::Kilo => Some("https://ai-gateway.kilo.ai/api/v1"),
            Self::OrcaRouterFree => Some("https://api.orcarouter.ai/v1"),
        }
    }
}

/// One `[[free_catalogs]]` entry, resolved: the catalog the server polls and
/// the shape every discovered free model is registered with.
#[derive(Clone)]
pub struct FreeCatalogSpec {
    pub id: Arc<str>,
    pub kind: FreeCatalogKind,
    pub catalog_url: String,
    /// First part of every generated model and deployment name.
    pub prefix: Arc<str>,
    pub provider: ProviderKind,
    pub base_url: Option<String>,
    /// Anonymous when absent: the deployment is generated with `auth = "none"`.
    /// An `orcarouter_free` entry aimed at the default gateway must name one:
    /// the package read is anonymous, its inference is not.
    pub credential: Option<Arc<str>>,
    pub shared_quota: Option<Arc<str>>,
    pub priority: i32,
    pub timeout_ms: Option<u64>,
    pub poll_interval: Duration,
}

/// The discovery loop's last known good result, persisted as JSON beside the
/// config file (`llmux-free-catalogs.json`). The config loader registers
/// these models without any network access; the server's discovery loop is
/// the only writer, and only a successful fetch whose answer parses
/// fail-closed ever replaces it.
#[derive(Clone, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct FreeCatalogCache {
    #[serde(default)]
    pub catalogs: BTreeMap<String, CachedCatalog>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct CachedCatalog {
    pub fetched_at: String,
    /// `<kind>:<catalog_url>` of the source these models came from. A spec
    /// whose source differs never inherits them: a catalog id the operator
    /// repoints starts empty until its own first verified fetch.
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub models: Vec<CachedFreeModel>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct CachedFreeModel {
    pub upstream_id: String,
    pub max_context: Option<u32>,
    /// RFC 3339 instant the free offer ends, when the catalog states one.
    pub expires_at: Option<String>,
    /// Requests per minute the catalog states for this free alias; absent
    /// when the catalog states none, so a zero reads as unstated, not as a
    /// zero allowance.
    #[serde(default)]
    pub minute_limit: Option<u32>,
    /// Requests per day the catalog states for this free alias, likewise.
    #[serde(default)]
    pub daily_limit: Option<u32>,
}

impl FreeCatalogCache {
    /// The cache file's one location: beside the config file, so the loader,
    /// the discovery loop and a restarted process never read different sets.
    pub fn path_for(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("llmux-free-catalogs.json")
    }

    /// Read the cache; a missing or malformed file is an empty cache. A
    /// malformed cache only withholds discovered free lanes, which is the
    /// safe direction: it never registers anything.
    pub fn read(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Replace the cache file atomically, so a loader never reads a half
    /// written one.
    pub fn write(&self, path: &Path) -> Result<(), std::io::Error> {
        let staging = path.with_extension("json.tmp");
        fs::write(
            &staging,
            serde_json::to_vec(self).expect("cache serializes"),
        )?;
        fs::rename(staging, path)
    }
}

/// Letters a generated model name keeps; everything else becomes a dash, so
/// `z-ai/glm-5.3:free` reads `z-ai-glm-5.3-free`.
fn sanitize_discovered_id(upstream_id: &str) -> String {
    upstream_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub struct RuntimeConfig {
    pub server: ServerConfig,
    pub routing: RoutingConfig,
    pub cooldown: CooldownConfig,
    pub api_keys: HashMap<Arc<str>, ApiKey>,
    pub oauth: HashMap<Arc<str>, OAuthCredential>,
    pub nous: HashMap<Arc<str>, NousPortalCredential>,
    pub dahl: HashMap<Arc<str>, DahlCredential>,
    /// AutoClaw signed-in accounts keyed by credential id; the `autoclaw`
    /// adapter's `autoclaw_portal` source reads and rotates their state files.
    pub autoclaw: HashMap<Arc<str>, AutoClawPortalCredential>,
    /// Agent-CLI process specs keyed by credential id; the `acp_agent` adapter
    /// spawns the declared child per credential.
    pub acp_agents: HashMap<Arc<str>, AcpAgentSpec>,
    /// Quotas shared by every deployment that uses the credential.
    pub credential_quotas: HashMap<Arc<str>, QuotaSpec>,
    /// Named account-wide quota groups: deployments that name a group draw on
    /// one set of windows shared within its scope (credential, or provider
    /// plus base URL for anonymous legs).
    pub shared_quotas: HashMap<Arc<str>, QuotaSpec>,
    /// Named synthetic shared-credit pools, bound by the same `shared_quota`
    /// deployment field and scoped like a shared quota family.
    pub credit_pools: HashMap<Arc<str>, CreditPool>,
    /// Account-wide guards for owned subscriptions, keyed by credential id.
    /// Every `owned_subscription` deployment's credential has one.
    pub subscription_guards: HashMap<Arc<str>, SubscriptionGuard>,
    /// Credentials that start disabled on every load; the admin API can still
    /// toggle the live flag, but the config value re-applies on each reload.
    pub credential_disabled: HashSet<Arc<str>>,
    pub credential_meta: HashMap<Arc<str>, CredentialMeta>,
    pub model_names: HashMap<Arc<str>, usize>,
    pub catch_all: Option<usize>,
    pub catch_all_exclude: Vec<String>,
    pub model_allowed_keys: HashMap<usize, Box<[Arc<str>]>>,
    pub models: Box<[CanonicalModel]>,
    pub deployments: Box<[Deployment]>,
    /// Deployment ids the free-catalog overlay appended, in catalog order.
    /// Their registered `upstream_model` is a catalog alias: the name the
    /// upstream actually answers under is evidence only from the leg's own
    /// successful answers, so the runtime learns and remembers it instead of
    /// judging the first one as drift.
    pub discovered_legs: Box<[Arc<str>]>,
    /// Exact-model candidates first, then these explicitly approved upgrade
    /// supply deployments, keyed by the requested canonical model index.
    pub model_upgrade_deployments: std::collections::HashMap<usize, Box<[DeploymentIdx]>>,
    /// Requested canonical models whose explicitly configured approved-shape
    /// exception keeps every eligible same-version candidate ahead of upgrade
    /// supply.
    pub exact_first_upgrade_requests: std::collections::HashSet<usize>,
    /// Direct deployments whose upstream IDs are not known to be another
    /// version, snapshot, family or serving variant, keyed by exact-first
    /// request model. Opaque upstream IDs stay in this exact class because
    /// the operator's direct-deployment choice is the only evidence.
    pub exact_first_matching_deployments: std::collections::HashMap<usize, Box<[DeploymentIdx]>>,
    /// `[[budget_guards]]`: daily internal-spend guards, in config order.
    pub budget_guards: Box<[BudgetGuard]>,
    /// Free legs whose allowance the config does not state. Free-only
    /// traffic ranks them below stated free legs; the server logs the list
    /// at load and reload.
    pub free_allowance_unknown: Box<[Arc<str>]>,
    /// `[[free_catalogs]]`: provider catalogs the server's discovery loop
    /// polls for free models, in config order.
    pub free_catalogs: Box<[FreeCatalogSpec]>,
}

pub struct ConfigInventory {
    pub request_log: Option<PathBuf>,
    pub credentials: HashMap<Arc<str>, CredentialInventory>,
    pub shared_quotas: HashMap<Arc<str>, QuotaSpec>,
    /// The credit pools that state a budget, by name. A free leg bound to
    /// one of them states an allowance.
    pub budgeted_credit_pools: HashSet<Arc<str>>,
    pub models: Vec<ModelInventory>,
    /// The `models`/`blocked` glob lists of every free-only key policy.
    /// The catalog offers a free-only key exactly the allowed names that
    /// are not blocked and have a free leg; tools that read only the
    /// inventory (the doctor) need the lists to recompute that offer.
    pub free_only_policies: Vec<FreeOnlyListPolicy>,
    /// The global `server.deny` list: a name it matches is not in the
    /// catalog, whatever a key's list says.
    pub deny: Vec<String>,
    /// The `[[model_upgrades]]` pairs, request name to supply name and the
    /// supply deployments each pair opens. Supply a pair routes a request to
    /// counts as supply for the request's name, as in the server's catalog;
    /// `supply_deployments` is `None` only when the pair opens every
    /// deployment of its supply model, as the runtime loader resolves an
    /// omitted list.
    pub model_upgrades: Vec<ModelUpgradeInventory>,
}

/// One `[[model_upgrades]]` pair as the inventory reads it.
pub struct ModelUpgradeInventory {
    /// The exact request model name.
    pub request: String,
    /// The exact supply model name.
    pub supply: String,
    /// The supply deployments the pair opens, by id. `None` opens every
    /// deployment of the supply model.
    pub supply_deployments: Option<Vec<Arc<str>>>,
}

/// A leg whose `billing` contradicts the class its provider's own metadata
/// states for its model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingDisagreement {
    pub deployment: Arc<str>,
    /// The provider key of the metadata table (`apinex`, `kenari`, ...).
    pub provider: &'static str,
    pub upstream_model: Arc<str>,
    /// What the provider's metadata says the model is.
    pub verdict: CatalogVerdict,
    /// What the config registers the leg as.
    pub billing: Billing,
}

/// A model name a free-only key's list advertises that has no leg the key
/// could use without the list naming it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdvertisedWithoutFreeLeg {
    pub name: Arc<str>,
    pub deployments: Vec<Arc<str>>,
}

impl ConfigInventory {
    /// Every leg whose `billing` contradicts the class
    /// [`llmux_types::known_tiers`] settles for its provider and upstream
    /// id: free capacity that is not free, which free-only routing chooses
    /// and skips, or free capacity registered billed, which it never
    /// chooses. A model no row settles is never named: an unknown class is
    /// not a contradiction.
    pub fn billing_disagreements(&self) -> Vec<BillingDisagreement> {
        self.models
            .iter()
            .flat_map(|model| model.deployments.iter())
            .filter_map(|dep| {
                let verdict = llmux_types::known_tiers::billing_disagreement(
                    &dep.base_url,
                    &dep.upstream_model,
                    dep.billing,
                )
                // A leg the operator marked as drawing on a balance is not
                // free supply, whatever list its model is on.
                .or_else(|| {
                    (dep.balance_consuming && !dep.billing.spends_money())
                        .then_some(CatalogVerdict::Billed)
                })?;
                Some(BillingDisagreement {
                    deployment: Arc::clone(&dep.id),
                    provider: llmux_types::known_tiers::provider_for_base_url(&dep.base_url)
                        .unwrap_or("-"),
                    upstream_model: Arc::clone(&dep.upstream_model),
                    verdict,
                    billing: dep.billing,
                })
            })
            .collect()
    }

    /// Whether a leg is supply a free-only request could use, as far as
    /// the config can tell: eligible for the key, not fallback, not a
    /// catch-all, on a credential the config does not disable, not expired,
    /// and — when marked `free` — stating an allowance (free-only traffic
    /// skips a free leg whose allowance is unknown). Included and owned
    /// subscription capacity has its own plan or guard ceiling. A runtime
    /// park or cooldown is not visible here; the server's catalog applies it.
    fn is_free_leg(
        &self,
        dep: &DeploymentInventory,
        now: SystemTime,
        owned_subscription: bool,
    ) -> bool {
        dep.base_url.parse::<Uri>().is_ok_and(|base_url| {
            !is_restricted_opencode_free_route(&dep.provider, dep.billing, &base_url)
        }) && llmux_types::free_only_eligible(
            dep.billing,
            dep.balance_consuming,
            owned_subscription,
        ) && !dep.fallback
            && dep.upstream_model.as_ref() != "*"
            && self
                .credentials
                .get(dep.credential.as_deref().unwrap_or_default())
                .is_none_or(|credential| !credential.disabled)
            && dep.effective_expiry().is_none_or(|end| now < end)
            && (dep.billing != Billing::Free || self.free_leg_states_an_allowance(dep))
    }

    /// Every model name a free-only key's list advertises that has no leg
    /// the key could use, as the server's `/v1/models` decides it. It omits
    /// models the runtime hides because their only routes are restricted
    /// OpenCode free legs or billed fallbacks. It follows the server's
    /// `/v1/models`: a name the global `server.deny`
    /// list matches is not offered, whatever the key's list says; an empty
    /// `models` list offers only the names that have a free leg, so it
    /// advertises nothing without one; a `models` entry (exact or glob)
    /// offers the name. Free supply is a free or included leg, or the one an
    /// approved `[[model_upgrades]]` pair routes the name to. A name in
    /// `billed_allow` is supply the key may use on purpose, so it is not
    /// reported while an allowed billed leg is unexpired; once every one has
    /// expired it is, like any other name with no usable leg.
    pub fn advertised_without_free_leg(&self) -> Vec<AdvertisedWithoutFreeLeg> {
        self.advertised_without_free_leg_at(SystemTime::now())
    }

    /// [`Self::advertised_without_free_leg`] at `now`, for a report that
    /// names its reference time.
    pub fn advertised_without_free_leg_at(&self, now: SystemTime) -> Vec<AdvertisedWithoutFreeLeg> {
        self.models
            .iter()
            .filter(|model| {
                if self.denied(&model.name) {
                    return false;
                }
                if self.has_only_restricted_opencode_free_routes(model) {
                    return false;
                }
                self.free_only_policies.iter().any(|policy| {
                    policy.allows(&model.name)
                        && !policy.models.is_empty()
                        && !self.has_free_supply(&model.name, now, policy.owned_subscription)
                        && !(policy
                            .billed_allow
                            .iter()
                            .any(|id| id.as_str() == &*model.name)
                            && self.has_usable_billed_supply(&model.name, now))
                })
            })
            .map(|model| AdvertisedWithoutFreeLeg {
                name: Arc::clone(&model.name),
                deployments: model
                    .deployments
                    .iter()
                    .map(|dep| Arc::clone(&dep.id))
                    .collect(),
            })
            .collect()
    }

    fn has_only_restricted_opencode_free_routes(&self, model: &ModelInventory) -> bool {
        let mut candidates: Vec<&DeploymentInventory> = model.deployments.iter().collect();
        for upgrade in self
            .model_upgrades
            .iter()
            .filter(|upgrade| upgrade.request == model.name.as_ref())
        {
            candidates.extend(
                self.upgrade_supply_legs(&upgrade.supply, upgrade.supply_deployments.as_deref()),
            );
        }

        let mut has_restricted_route = false;
        for dep in candidates {
            if dep.base_url.parse::<Uri>().is_ok_and(|base_url| {
                is_restricted_opencode_free_route(&dep.provider, dep.billing, &base_url)
            }) {
                has_restricted_route = true;
                continue;
            }
            if dep.fallback && dep.billing == Billing::Billed {
                continue;
            }
            return false;
        }
        has_restricted_route
    }

    /// Whether the global `server.deny` list hides `name`.
    fn denied(&self, name: &str) -> bool {
        self.deny.iter().any(|pattern| glob_match(pattern, name))
    }

    /// The deployments of `supply` that `selected` opens: every deployment
    /// when the pair names none, otherwise only the ones it names.
    fn upgrade_supply_legs<'a>(
        &'a self,
        supply: &'a str,
        selected: Option<&'a [Arc<str>]>,
    ) -> impl Iterator<Item = &'a DeploymentInventory> + 'a {
        self.models
            .iter()
            .find(|model| model.name.as_ref() == supply)
            .into_iter()
            .flat_map(|model| model.deployments.iter())
            .filter(move |dep| {
                selected.is_none_or(|ids| ids.iter().any(|id| id.as_ref() == dep.id.as_ref()))
            })
    }

    /// Whether a free-only request for `name` has free supply at `now`: a
    /// free leg of the name, or of a name an approved upgrade pair routes
    /// it to, that is usable as far as the config can tell. Owned
    /// subscription legs count only for a key that opted into them.
    fn has_free_supply(&self, name: &str, now: SystemTime, owned_subscription: bool) -> bool {
        let free_leg = self
            .models
            .iter()
            .find(|model| model.name.as_ref() == name)
            .is_some_and(|model| {
                model
                    .deployments
                    .iter()
                    .any(|dep| self.is_free_leg(dep, now, owned_subscription))
            });
        free_leg
            || self
                .model_upgrades
                .iter()
                .filter(|upgrade| upgrade.request == name)
                // One hop, as the server routes it: only the supply legs the
                // pair opens, never every deployment of the supply model.
                .any(|upgrade| {
                    self.upgrade_supply_legs(&upgrade.supply, upgrade.supply_deployments.as_deref())
                        .any(|dep| self.is_free_leg(dep, now, owned_subscription))
                })
    }

    /// Whether `name` or the one-hop upgrade supply it routes to has an
    /// unexpired billed leg, matching the server's candidate set for a
    /// `billed_allow` exception.
    fn has_usable_billed_supply(&self, name: &str, now: SystemTime) -> bool {
        let usable = |dep: &DeploymentInventory| {
            dep.billing == Billing::Billed && dep.effective_expiry().is_none_or(|end| now < end)
        };
        self.models
            .iter()
            .find(|model| model.name.as_ref() == name)
            .is_some_and(|model| model.deployments.iter().any(usable))
            || self
                .model_upgrades
                .iter()
                .filter(|upgrade| upgrade.request == name)
                .any(|upgrade| {
                    self.upgrade_supply_legs(&upgrade.supply, upgrade.supply_deployments.as_deref())
                        .any(usable)
                })
    }
}

/// The part of a free-only key's policy that decides which model names
/// its catalog offers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FreeOnlyListPolicy {
    pub models: Vec<String>,
    pub blocked: Vec<String>,
    /// Exact names the key may serve on a billed leg (`billed_allow`): the
    /// one way a free-only key uses a billed leg on purpose.
    pub billed_allow: Vec<String>,
    /// Whether this free-only key opted into `owned_subscription` legs.
    pub owned_subscription: bool,
}

impl KeyPolicy {
    /// Whether the policy's lists admit `model`: an empty `models` list
    /// allows every name; a `blocked` match always wins. Glob syntax is
    /// the server's (`*` spans any run, `?` one character).
    pub fn allows(&self, model: &str) -> bool {
        (self.models.is_empty() || self.models.iter().any(|p| glob_match(p, model)))
            && !self.blocked.iter().any(|p| glob_match(p, model))
    }
}

impl FreeOnlyListPolicy {
    pub fn allows(&self, model: &str) -> bool {
        (self.models.is_empty() || self.models.iter().any(|p| glob_match(p, model)))
            && !self.blocked.iter().any(|p| glob_match(p, model))
    }
}

/// Glob: `*` spans any run (including `/`), `?` one character, other
/// characters literal. Case-sensitive: model ids keep their case end to end.
/// The `*` arm must run before literal equality so a `*` in the text does
/// not consume the pattern's star without recording a backtrack point.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let (mut star, mut star_t) = (usize::MAX, 0);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = p;
            star_t = t;
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if star != usize::MAX {
            p = star + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

pub struct CredentialInventory {
    pub provider: ProviderKind,
    pub quota: QuotaSpec,
    pub disabled: bool,
}

pub struct ModelInventory {
    pub name: Arc<str>,
    pub aliases: Vec<Arc<str>>,
    pub deployments: Vec<DeploymentInventory>,
}

pub struct DeploymentInventory {
    pub id: Arc<str>,
    pub credential: Option<Arc<str>>,
    pub provider: ProviderKind,
    /// Validated and URI-normalised, an omitted URL resolved to the
    /// provider default as the runtime loader does.
    pub base_url: String,
    pub upstream_model: Arc<str>,
    pub priority: i32,
    pub quota: QuotaSpec,
    pub shared_quota: Option<Arc<str>>,
    pub expires_at: Option<SystemTime>,
    pub priority_boost: Option<i32>,
    pub priority_boost_until: Option<SystemTime>,
    pub free_until: Option<SystemTime>,
    pub free_until_source: Option<Arc<str>>,
    pub billing: Billing,
    /// The provider's meter prices this leg's rows although it is marked
    /// `free`: a prepaid balance, not an unlimited benefit, pays for it.
    pub balance_consuming: bool,
    /// A fallback leg serves only when no regular leg can; it is hidden
    /// supply for a plain lookup.
    pub fallback: bool,
    /// The custom headers this leg declares, the set the runtime
    /// `Deployment.headers` is built from: names lowercased as `HeaderName`
    /// normalises them, values as the configuration states them. A `env:`/`file:`
    /// reference is kept as its reference text, so classifying a configuration
    /// never reads a secret. The inventory guard compares this to recognise the
    /// same supply under a new id, so a value is compared and never put in a
    /// message.
    pub headers: BTreeMap<String, String>,
}

impl DeploymentInventory {
    /// The instant a leg stops serving: the earlier of `expires_at` and
    /// `free_until`, matching [`llmux_types::effective_expiry`] for the
    /// runtime deployment.
    pub fn effective_expiry(&self) -> Option<SystemTime> {
        match (self.expires_at, self.free_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }
}

impl ConfigInventory {
    /// Whether a free leg states an allowance, read from the same places
    /// the router reads: the leg's quota, its credential's, its shared
    /// group's, or the budget of the credit pool it draws on. A doctor row
    /// says a free leg is reachable by free-only traffic only when this
    /// holds and the leg has not expired.
    pub fn free_leg_states_an_allowance(&self, dep: &DeploymentInventory) -> bool {
        llmux_types::leg_states_an_allowance(llmux_types::AllowanceSources {
            leg: &dep.quota,
            credential: dep
                .credential
                .as_ref()
                .and_then(|credential| self.credentials.get(credential))
                .map(|credential| &credential.quota),
            shared: dep
                .shared_quota
                .as_ref()
                .and_then(|group| self.shared_quotas.get(group)),
            pool_budget: dep
                .shared_quota
                .as_ref()
                .map(|group| self.budgeted_credit_pools.contains(group)),
        })
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        load_raw(path)?.into_inventory()
    }

    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        parse_raw(content)?.into_inventory()
    }
}

pub struct OAuthCredential {
    pub token_url: String,
    pub client_id: String,
    pub refresh_token: Arc<str>,
    pub client_secret: Option<Arc<str>>,
    pub scopes: Option<Vec<String>>,
    pub resource: Option<String>,
    /// Token response field used as the bearer credential; defaults to `access_token`.
    pub token_field: Option<String>,
    pub refresh_token_path: Option<PathBuf>,
    pub refresh_skew: Duration,
    pub request_timeout: Duration,
}

pub struct NousPortalCredential {
    pub state_path: PathBuf,
    pub refresh_skew: Duration,
    pub request_timeout: Duration,
}

pub struct DahlCredential {
    pub base_url: String,
    pub fingerprint: Arc<str>,
    pub state_path: PathBuf,
    pub allocation_tokens: Option<u64>,
    pub allocate_entire_pool: bool,
    pub request_timeout: Duration,
}

/// A signed-in AutoClaw desktop account.
pub struct AutoClawPortalCredential {
    pub state_path: PathBuf,
    /// Client identifier and key the desktop app signs requests with, from
    /// `env:`/`file:` references.
    pub app_id: Arc<str>,
    pub app_key: Arc<str>,
    pub refresh_skew: Duration,
    pub request_timeout: Duration,
}

impl RuntimeConfig {
    /// Whether this deployment was appended by the free-catalog overlay
    /// rather than written in the config. A discovered leg's upstream
    /// identity is what its answers report, so the drift check learns it
    /// first (see `llmux_core`'s observed-model pins).
    pub fn is_discovered_leg(&self, id: &str) -> bool {
        self.discovered_legs.iter().any(|leg| leg.as_ref() == id)
    }

    /// Where the runtime leg state file lives: `server.leg_state_path`, else
    /// `llmux-leg-state.toml` next to the active config file, else that name
    /// in the working directory. One rule for the server, `/admin/reload`
    /// and the `--verify-free` doctor, so they never read different files.
    pub fn leg_state_path(&self, config_path: Option<&std::path::Path>) -> std::path::PathBuf {
        self.server
            .leg_state_path
            .clone()
            .or_else(|| config_path.map(llmux_types::LegStateFile::default_path))
            .unwrap_or_else(|| std::path::PathBuf::from("llmux-leg-state.toml"))
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        load_raw(path)?.into_runtime()
    }

    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        parse_raw(content)?.into_runtime()
    }

    /// Whether the requested `name` (canonical or alias; never the
    /// catch-all) has a free, non-fallback leg that has not expired at `now`
    /// and whose credential is not disabled in config — unless
    /// `live_enabled` reports an override re-enabling it until the next
    /// reload. Runtime parking (cooldown, quota, not-provisioned, a credential
    /// disabled at runtime) does not change the answer, so a parked model
    /// stays offered and recovers without a config change.
    pub fn has_structural_free_leg(
        &self,
        name: &str,
        now: SystemTime,
        live_enabled: impl Fn(&str) -> bool,
    ) -> bool {
        self.has_structural_leg(name, now, live_enabled, false, |_| true)
    }

    /// Exact deployments plus explicitly configured upgrade supply. The
    /// exact class is always first in iteration order.
    pub fn deployment_candidates(&self, index: usize) -> impl Iterator<Item = DeploymentIdx> + '_ {
        self.models[index].deployments.iter().copied().chain(
            self.model_upgrade_deployments
                .get(&index)
                .map(|deployments| &deployments[..])
                .unwrap_or(&[])
                .iter()
                .copied(),
        )
    }

    /// Whether every route is restricted OpenCode free supply or a billed
    /// fallback behind it. Such a model is not offered: a paid fallback must
    /// not silently replace the restricted free route.
    pub fn has_only_restricted_opencode_free_routes(&self, index: usize) -> bool {
        let mut has_restricted_route = false;
        for idx in self.deployment_candidates(index) {
            let dep = &self.deployments[idx.0 as usize];
            if is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url) {
                has_restricted_route = true;
                continue;
            }
            if dep.fallback && dep.billing == Billing::Billed {
                continue;
            }
            return false;
        }
        has_restricted_route
    }

    /// Whether the request may be offered `name` at all: the same config-level
    /// leg test `/v1/models` and routing apply, with `owned_subscription` legs
    /// counting when the request's key opted into them. Keeps an owned-only
    /// model reachable for an opted-in free-only key while an unoffered name
    /// stays unknown instead of a retryable 429.
    /// Whether a free leg states the allowance free-only traffic relies on:
    /// a token or priced spend cap on the leg, its credential, its shared
    /// group, or the budget of the credit pool it draws on, and no expiry
    /// already passed.
    pub fn free_allowance_stated(&self, dep: &Deployment, now: SystemTime) -> bool {
        llmux_types::effective_expiry(dep).is_none_or(|end| now < end)
            && llmux_types::leg_states_an_allowance(self.allowance_sources(dep))
    }

    /// The places a leg's allowance can be stated, resolved against this
    /// config's credential quotas, shared quotas and credit pools.
    fn allowance_sources<'a>(&'a self, dep: &'a Deployment) -> llmux_types::AllowanceSources<'a> {
        llmux_types::AllowanceSources {
            leg: &dep.quota,
            credential: self.credential_quotas.get(dep.credential.as_ref()),
            shared: dep
                .shared_quota
                .as_ref()
                .and_then(|group| self.shared_quotas.get(group)),
            pool_budget: dep
                .shared_quota
                .as_ref()
                .and_then(|group| self.credit_pools.get(group))
                .map(|pool| pool.budget_micros.is_some()),
        }
    }

    pub fn has_structural_offered_leg(
        &self,
        name: &str,
        now: SystemTime,
        live_enabled: impl Fn(&str) -> bool,
        owned_subscription: bool,
    ) -> bool {
        self.has_structural_leg(name, now, live_enabled, owned_subscription, |_| true)
    }

    /// Whether `name` is offered to this request and at least one offering
    /// leg's account meets the offer's terms. A free leg a ledger meters
    /// lends free-only traffic an allowance only while the account qualifies,
    /// so a model whose only free legs are unconfirmed is unknown (404), not
    /// a retryable 429 that a later request could succeed on. Runtime parking
    /// is not part of this test: a parked but otherwise offered model stays
    /// offered and the executor answers it.
    pub fn has_offered_leg_with_account(
        &self,
        name: &str,
        now: SystemTime,
        live_enabled: impl Fn(&str) -> bool,
        owned_subscription: bool,
        account_qualifies: impl Fn(DeploymentIdx) -> bool,
    ) -> bool {
        self.has_structural_leg(
            name,
            now,
            live_enabled,
            owned_subscription,
            account_qualifies,
        )
    }

    fn has_structural_leg(
        &self,
        name: &str,
        now: SystemTime,
        live_enabled: impl Fn(&str) -> bool,
        owned_subscription: bool,
        account_qualifies: impl Fn(DeploymentIdx) -> bool,
    ) -> bool {
        // The catch-all is never a lookup name, so it can never count.
        self.model_names.get(name).is_some_and(|&index| {
            self.deployment_candidates(index).any(|idx| {
                let dep = &self.deployments[idx.0 as usize];
                !dep.fallback
                    && !is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url)
                    && llmux_types::free_only_eligible(
                        dep.billing,
                        dep.balance_consuming,
                        owned_subscription,
                    )
                    && (!self.credential_disabled.contains(&dep.credential)
                        || live_enabled(&dep.credential))
                    && llmux_types::effective_expiry(dep).is_none_or(|end| now < end)
                    && account_qualifies(idx)
            })
        })
    }
}

fn parse_raw(content: &str) -> Result<RawConfig, ConfigError> {
    toml::from_str(content).map_err(|err| ConfigError::Parse {
        offset: err.span().map_or(0, |span| span.start),
    })
}

/// Parse a config file and fold in the discovery cache: every free model
/// the server's discovery loop last verified becomes an ordinary
/// `[[models]]` entry here, so validation, indexing and the billing checks
/// treat a discovered lane exactly like a written one. No network access:
/// the cache is the last known good set, and a missing or malformed one
/// simply registers nothing.
fn load_raw(path: impl AsRef<Path>) -> Result<RawConfig, ConfigError> {
    let content = fs::read_to_string(path.as_ref()).map_err(ConfigError::Read)?;
    let mut raw = parse_raw(&content)?;
    if !raw.free_catalogs.is_empty() {
        let cache = FreeCatalogCache::read(&FreeCatalogCache::path_for(path.as_ref()));
        raw.apply_free_catalog_overlay(&cache, SystemTime::now());
    }
    Ok(raw)
}

/// The quota a discovered entry states: the catalog's minute cap as the leg's
/// sliding `rpm` window and its daily cap as one fixed `requests` window whose
/// boundaries are whole days from the epoch, so every reset falls on UTC
/// midnight. An entry that states neither keeps the default quota, exactly as
/// every discovered lane did before the catalog carried caps; a stated 0 is
/// still "no cap stated" and never becomes a zero budget.
fn discovered_quota(entry: &CachedFreeModel) -> QuotaSpec {
    let mut quota = QuotaSpec::default();
    if let Some(rpm) = entry.minute_limit.filter(|rpm| *rpm > 0) {
        quota.rpm = Some(rpm);
    }
    if let Some(max) = entry.daily_limit.filter(|max| *max > 0) {
        quota.fixed.push(FixedWindowSpec {
            unit: FixedUnit::Requests,
            max,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        });
    }
    quota
}

impl RawConfig {
    /// Append one canonical model with one free deployment per cached
    /// catalog entry. A name the static config (or an earlier catalog)
    /// already carries is skipped: the written config always wins, and a
    /// model is never registered twice.
    fn apply_free_catalog_overlay(&mut self, cache: &FreeCatalogCache, now: SystemTime) {
        if !self.free_catalogs.iter().any(|catalog| {
            catalog
                .catalog_kind()
                .is_some_and(|kind| kind != FreeCatalogKind::OpenCodeZen)
        }) {
            return;
        }
        let mut model_names: HashSet<String> = self
            .models
            .iter()
            .flat_map(|model| {
                model
                    .aliases
                    .iter()
                    .cloned()
                    .chain(std::iter::once(model.name.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut deployment_ids: HashSet<String> = self
            .models
            .iter()
            .flat_map(|model| model.deployments.iter().map(|dep| dep.id.clone()))
            .collect();
        for catalog in &self.free_catalogs {
            let (Some(cached), Some(kind)) =
                (cache.catalogs.get(&catalog.id), catalog.catalog_kind())
            else {
                continue;
            };
            if kind == FreeCatalogKind::OpenCodeZen {
                continue;
            }
            // A cache written for a different source under the same id is
            // not this catalog's last known good set.
            let source = format!(
                "{}:{}",
                kind.as_str(),
                catalog
                    .catalog_url
                    .as_deref()
                    .unwrap_or_else(|| kind.default_catalog_url())
            );
            if cached
                .source
                .as_deref()
                .is_some_and(|cached| cached != source)
            {
                continue;
            }
            let prefix = catalog
                .prefix
                .clone()
                .unwrap_or_else(|| kind.default_prefix().to_owned());
            for entry in &cached.models {
                // An expiry at or before now — or one that does not parse,
                // which a cache only the fetcher writes should never carry —
                // keeps the lane out.
                if entry.expires_at.as_deref().is_some_and(
                    |stamp| match time::OffsetDateTime::parse(
                        stamp,
                        &time::format_description::well_known::Rfc3339,
                    ) {
                        Ok(end) => SystemTime::from(end) <= now,
                        Err(_) => true,
                    },
                ) {
                    continue;
                }
                let name = format!("{}-{}", prefix, sanitize_discovered_id(&entry.upstream_id));
                if model_names.contains(&name) || deployment_ids.contains(&name) {
                    continue;
                }
                model_names.insert(name.clone());
                deployment_ids.insert(name.clone());
                // The leg's upstream id is the catalog alias, not the name
                // its answers report: the runtime learns that from its first
                // success (see `llmux_types::observed_models`).
                self.discovered_legs.push(name.clone());
                self.models.push(RawModel {
                    name: name.clone(),
                    exclude: None,
                    allowed_keys: None,
                    aliases: Vec::new(),
                    capabilities: Capabilities {
                        stream: true,
                        max_context: entry.max_context,
                    },
                    context_overflow: ContextOverflow::default(),
                    deployments: vec![RawDeployment {
                        headers: HashMap::new(),
                        fallback: false,
                        id: name,
                        credential: catalog.credential.clone(),
                        auth: if catalog.credential.is_some() {
                            None
                        } else {
                            Some(DeploymentAuth::None)
                        },
                        // A credentialed deployment takes its provider from
                        // the credential; naming both is a config error.
                        provider: if catalog.credential.is_some() {
                            None
                        } else {
                            Some(
                                catalog
                                    .provider
                                    .clone()
                                    .unwrap_or_else(|| kind.default_provider().to_owned()),
                            )
                        },
                        base_url: catalog
                            .base_url
                            .clone()
                            .or_else(|| kind.default_base_url().map(str::to_owned)),
                        upstream_model: entry.upstream_id.clone(),
                        strip_request_fields: Box::default(),
                        priority: catalog.priority.unwrap_or(0),
                        // The catalog's stated caps ride on the leg, so a
                        // catalog edit that caps or narrows an offer takes
                        // effect on the next rebuild with no code edit.
                        quota: discovered_quota(entry),
                        shared_quota: catalog.shared_quota.clone(),
                        timeout_ms: catalog.timeout_ms,
                        max_context: entry.max_context,
                        nonstream_max_output_tokens: None,
                        // The offer's own end rides on the leg, so an
                        // expired free offer goes ineligible at its instant
                        // even before the next successful poll.
                        expires_at: entry
                            .expires_at
                            .as_deref()
                            .and_then(|stamp| stamp.parse().ok()),
                        priority_boost: None,
                        priority_boost_until: None,
                        free_until: None,
                        free_until_source: None,
                        billing: Billing::Free,
                        balance_consuming: false,
                    }],
                });
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    server: RawServer,
    #[serde(default)]
    routing: RawRouting,
    #[serde(default)]
    cooldown: RawCooldown,
    #[serde(default)]
    credentials: Vec<RawCredential>,
    /// `[[shared_quotas]]` — a named, account-wide quota family deployments
    /// bind to with `shared_quota`.
    #[serde(default)]
    shared_quotas: Vec<RawSharedQuota>,
    /// `[[credit_pools]]` — synthetic trusted inputs for shared-credit pools.
    #[serde(default)]
    credit_pools: Vec<RawCreditPool>,
    /// `[[subscription_guards]]` — the conservative account ceiling every
    /// `owned_subscription` leg's credential must declare.
    #[serde(default)]
    subscription_guards: Vec<RawSubscriptionGuard>,
    models: Vec<RawModel>,
    #[serde(default)]
    model_upgrades: Vec<RawModelUpgrade>,
    #[serde(default)]
    budget_guards: Vec<RawBudgetGuard>,
    /// `[[free_catalogs]]` — provider catalogs whose free models register
    /// themselves at runtime, fed by the discovery cache.
    #[serde(default)]
    free_catalogs: Vec<RawFreeCatalog>,
    /// Deployment ids the overlay below appended. Not config input:
    /// `skip` keeps the written config's surface unchanged, so an author
    /// cannot mark a hand-written leg as discovered.
    #[serde(skip)]
    discovered_legs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFreeCatalog {
    id: String,
    kind: String,
    catalog_url: Option<String>,
    prefix: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
    credential: Option<String>,
    shared_quota: Option<String>,
    priority: Option<i32>,
    timeout_ms: Option<u64>,
    poll_interval_secs: Option<u64>,
}

impl RawFreeCatalog {
    /// The parsed kind, when it names a supported catalog. An unknown kind
    /// is a validation error caught in `resolve_free_catalogs`; overlay
    /// generation simply skips the entry until then.
    fn catalog_kind(&self) -> Option<FreeCatalogKind> {
        match self.kind.as_str() {
            "opencode_zen" => Some(FreeCatalogKind::OpenCodeZen),
            "kilo" => Some(FreeCatalogKind::Kilo),
            "orcarouter_free" => Some(FreeCatalogKind::OrcaRouterFree),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelUpgrade {
    request: String,
    supply: String,
    supply_deployments: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBudgetGuard {
    id: String,
    credential: String,
    #[serde(default)]
    deployments: Vec<String>,
    usage_url: String,
    #[serde(default)]
    usage_format: UsageFormat,
    internal_budget_usd: f64,
    #[serde(default)]
    external_models: Vec<String>,
    #[serde(default)]
    prices: HashMap<String, ModelPrice>,
    #[serde(default = "default_budget_poll_secs")]
    poll_interval_secs: u64,
}

const MIN_BUDGET_POLL_SECS: u64 = 60;

fn default_budget_poll_secs() -> u64 {
    600
}

/// Every field is required: an owned subscription runs only under an explicit
/// concurrency, per-minute, per-hour and per-day ceiling.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSubscriptionGuard {
    credential: String,
    concurrent: Option<u32>,
    rpm: Option<u32>,
    rph: Option<u32>,
    rpd: Option<u32>,
    trip_429s: Option<u32>,
    trip_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSharedQuota {
    name: String,
    #[serde(flatten)]
    quota: QuotaSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCreditPool {
    name: String,
    budget_micros: Option<u64>,
    reserve_micros_per_request: u64,
    reset_at: Option<toml::value::Datetime>,
    valid_until: Option<toml::value::Datetime>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawServer {
    listen: SocketAddr,
    client_keys: Vec<String>,
    request_timeout_ms: u64,
    max_request_bytes: u64,
    request_body_memory_bytes: u64,
    request_body_spool_dir: PathBuf,
    request_body_spool_budget_bytes: u64,
    shutdown_timeout_ms: u64,
    drain_grace_ms: u64,
    expose_routing_headers: bool,
    dashboard_key: Option<String>,
    request_log: Option<PathBuf>,
    end_user_header: Option<String>,
    end_user_salt: Option<String>,
    end_user_from_body: Option<bool>,
    remote_images: RemoteImages,
    max_image_bytes: Option<u64>,
    leg_state_path: Option<PathBuf>,
    client_version_state_dir: Option<PathBuf>,
    ledger_recheck_secs: Option<u64>,
    leg_state_poll_interval_secs: Option<u64>,
    key_policies: Vec<RawKeyPolicy>,
    deny: Vec<String>,
    char_filters: Vec<RawCharFilter>,
}

fn default_request_body_spool_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::temp_dir().join("llmux2-request-bodies")
    } else {
        PathBuf::from("/var/tmp/llmux2-request-bodies")
    }
}

impl Default for RawServer {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8080)),
            client_keys: Vec::new(),
            request_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            request_body_memory_bytes: DEFAULT_REQUEST_BODY_MEMORY_BYTES,
            request_body_spool_dir: default_request_body_spool_dir(),
            request_body_spool_budget_bytes: DEFAULT_REQUEST_BODY_SPOOL_BUDGET_BYTES,
            shutdown_timeout_ms: 60_000,
            drain_grace_ms: 2_000,
            expose_routing_headers: true,
            dashboard_key: None,
            request_log: None,
            end_user_header: None,
            end_user_salt: None,
            end_user_from_body: None,
            remote_images: RemoteImages::Allow,
            max_image_bytes: None,
            leg_state_path: None,
            client_version_state_dir: None,
            ledger_recheck_secs: None,
            leg_state_poll_interval_secs: None,
            key_policies: Vec::new(),
            deny: Vec::new(),
            char_filters: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCharFilter {
    models: Option<Vec<String>>,
    key: Option<String>,
    names: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKeyPolicy {
    key: String,
    models: Option<Vec<String>>,
    blocked: Option<Vec<String>>,
    free_only: Option<bool>,
    billed_allow: Option<Vec<String>>,
    owned_subscription: Option<bool>,
    traffic_class: Option<TrafficClass>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawRouting {
    max_attempts: usize,
    fallback_on: Vec<ErrorKind>,
}

impl Default for RawRouting {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            fallback_on: vec![ErrorKind::RateLimited, ErrorKind::QuotaExhausted],
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawCooldown {
    default_ms: u64,
    max_ms: u64,
    quota_max_ms: u64,
}

impl Default for RawCooldown {
    fn default() -> Self {
        Self {
            default_ms: 30_000,
            max_ms: 3_600_000,
            // 32 days — beyond any plausible daily or monthly reset horizon.
            quota_max_ms: 2_764_800_000,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "snake_case")]
enum RawCredential {
    ApiKey {
        id: String,
        provider: String,
        key: String,
        /// Exact upstream model ids this credential's plan covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
    Oauth {
        id: String,
        provider: String,
        token_url: Option<String>,
        client_id: Option<String>,
        refresh_token: Option<String>,
        client_secret: Option<String>,
        scopes: Option<Vec<String>>,
        resource: Option<String>,
        token_field: Option<String>,
        refresh_skew_ms: Option<u64>,
        request_timeout_ms: Option<u64>,
        /// Exact upstream model ids this credential's plan covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
    NousPortal {
        id: String,
        provider: String,
        state_file: String,
        refresh_skew_ms: Option<u64>,
        request_timeout_ms: Option<u64>,
        /// Exact upstream model ids this credential's plan covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
    Dahl {
        id: String,
        provider: String,
        fingerprint: String,
        state_file: String,
        base_url: Option<String>,
        allocation_tokens: Option<u64>,
        allocate_entire_pool: Option<bool>,
        request_timeout_ms: Option<u64>,
        /// Exact upstream model ids this credential's plan covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
    /// A signed-in AutoClaw desktop account. The state file holds the tokens
    /// and device id; the client `app_id`/`app_key` the app signs with are
    /// secret references. `provider` must be `autoclaw`.
    #[serde(rename = "autoclaw_portal")]
    AutoClawPortal {
        id: String,
        provider: String,
        state_file: String,
        app_id: String,
        app_key: String,
        refresh_skew_ms: Option<u64>,
        request_timeout_ms: Option<u64>,
        /// Exact upstream model ids this credential's account covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
    /// A locally spawned agent CLI the gateway manages as a child and speaks
    /// ACP JSON-RPC to. `provider` must be `acp_agent`.
    AcpAgent {
        id: String,
        provider: String,
        /// The CLI executable: an absolute path (the child's environment is
        /// scrubbed, so there is no PATH to search).
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Extra environment variables; `env:`/`file:` references resolve like
        /// deployment header values, everything else is literal.
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// Working directory for the child and the ACP session; defaults to `home`.
        cwd: Option<String>,
        /// Sandbox home: the child's HOME and XDG dirs point here so the CLI
        /// reads its own config and credentials from this directory.
        home: String,
        turn_timeout_ms: Option<u64>,
        session_mode: Option<RawAcpSessionMode>,
        /// ACP `authenticate` method id called after `initialize`, for agents
        /// that require authentication before `session/new` (Antigravity's
        /// `agy acp` uses `oauth-personal`).
        auth_method: Option<String>,
        model_selection: Option<String>,
        /// Exact upstream model ids this credential's plan covers. When set,
        /// every deployment referencing the credential must name one of them.
        allowed_upstream_models: Option<Vec<String>>,
        #[serde(default)]
        quota: QuotaSpec,
        /// Start disabled: routing skips every deployment on this credential
        /// until the admin API re-enables it or the config changes.
        #[serde(default)]
        disabled: bool,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawAcpSessionMode {
    PerRequest,
    Persistent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    name: String,
    exclude: Option<Vec<String>>,
    allowed_keys: Option<Vec<String>>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    capabilities: Capabilities,
    #[serde(default)]
    context_overflow: ContextOverflow,
    /// Omitted only for a canonical model whose supply is an explicit
    /// `[[model_upgrades]]` pair; the post-loop check enforces that.
    #[serde(default)]
    deployments: Vec<RawDeployment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDeployment {
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    fallback: bool,
    id: String,
    credential: Option<String>,
    auth: Option<DeploymentAuth>,
    provider: Option<String>,
    base_url: Option<String>,
    upstream_model: String,
    #[serde(default)]
    strip_request_fields: Box<[ChatRequestField]>,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    quota: QuotaSpec,
    /// Name of a `[[shared_quotas]]` family this leg draws on, scoped to its
    /// credential (or provider plus base URL when anonymous).
    shared_quota: Option<String>,
    timeout_ms: Option<u64>,
    max_context: Option<u32>,
    nonstream_max_output_tokens: Option<u32>,
    expires_at: Option<toml::value::Datetime>,
    priority_boost: Option<i32>,
    priority_boost_until: Option<toml::value::Datetime>,
    free_until: Option<toml::value::Datetime>,
    free_until_source: Option<String>,
    #[serde(default)]
    billing: Billing,
    /// Set when the provider's usage meter shows a price on this leg's
    /// rows: a prepaid balance pays for it. A marker only; routing still
    /// goes by `billing`.
    #[serde(default)]
    balance_consuming: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeploymentAuth {
    None,
}

impl RawConfig {
    fn into_inventory(self) -> Result<ConfigInventory, ConfigError> {
        let RawConfig {
            server,
            credentials,
            shared_quotas: raw_shared_quotas,
            credit_pools: raw_credit_pools,
            models,
            model_upgrades,
            ..
        } = self;
        let mut credential_inventories = HashMap::new();
        let mut provider_by_id = HashMap::new();
        for credential in credentials {
            let (id, provider, quota, disabled) = match credential {
                RawCredential::ApiKey {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                }
                | RawCredential::Oauth {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                }
                | RawCredential::NousPortal {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                }
                // Secret references, state files and token material are never
                // read here; only non-secret identity and limits are kept.
                | RawCredential::Dahl {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                }
                | RawCredential::AutoClawPortal {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                }
                | RawCredential::AcpAgent {
                    id,
                    provider,
                    quota,
                    disabled,
                    ..
                } => (id, provider, quota, disabled),
            };
            let id: Arc<str> = id.as_str().into();
            let provider = ProviderKind(provider.as_str().into());
            provider_by_id.insert(id.clone(), provider.clone());
            credential_inventories.insert(
                id,
                CredentialInventory {
                    provider,
                    quota,
                    disabled,
                },
            );
        }
        let shared_quotas: HashMap<Arc<str>, QuotaSpec> = raw_shared_quotas
            .into_iter()
            .map(|group| (Arc::from(group.name.as_str()), group.quota))
            .collect();
        // A credit pool binds through the same `shared_quota` field, so the
        // inventory accepts its names too; its windows are not request-limit
        // windows and are not exported. Only which pools state a budget is
        // kept, the one fact the doctor's allowance check needs from a pool.
        let credit_pool_names: HashSet<Arc<str>> = raw_credit_pools
            .iter()
            .map(|pool| Arc::from(pool.name.as_str()))
            .collect();
        let budgeted_credit_pools: HashSet<Arc<str>> = raw_credit_pools
            .iter()
            .filter(|pool| pool.budget_micros.is_some())
            .map(|pool| Arc::from(pool.name.as_str()))
            .collect();
        let mut inventory_models = Vec::new();
        for model in models {
            let mut inventory_deployments = Vec::new();
            for deployment in model.deployments {
                let credential: Option<Arc<str>> = deployment.credential.as_deref().map(Arc::from);
                let provider = match (&credential, deployment.provider.as_deref()) {
                    (Some(id), None) => provider_by_id
                        .get(id.as_ref())
                        .cloned()
                        .ok_or_else(|| invalid("deployment references an unknown credential"))?,
                    (None, Some(provider)) => ProviderKind(provider.into()),
                    _ => {
                        return Err(invalid(
                            "deployment requires a credential, or auth = 'none' with a provider; do not combine them",
                        ))
                    }
                };
                let id: Arc<str> = deployment.id.as_str().into();
                // Resolved and validated as the runtime does: an omitted URL
                // and its explicit default are one route, and a URL with
                // userinfo, a query or a fragment could carry a secret into
                // the exported host and anonymous shared-quota scope ids.
                let base_url = deployment
                    .base_url
                    .as_deref()
                    .or_else(|| default_base_url(&provider))
                    .ok_or_else(|| invalid("deployment requires base_url"))
                    .and_then(upstream_uri)?
                    .to_string();
                // The headers this leg declares, with names lowercased as the
                // runtime `HeaderName` normalises them. They are read where the
                // runtime `Deployment` is built, so the inventory guard sees
                // the same set the serving loader does. A reference
                // (`env:`/`file:`) stays the reference text: resolving it here
                // would make every tool that only classifies a configuration
                // need the site's secrets, and the deploy's own inventory
                // check must not depend on the gateway's environment. Two legs
                // whose headers are written the same declare the same headers.
                let headers = deployment
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value))
                    .collect();
                if deployment.shared_quota.as_deref().is_some_and(|name| {
                    !shared_quotas.contains_key(name) && !credit_pool_names.contains(name)
                }) {
                    return Err(invalid("deployment references an unknown shared_quota"));
                }
                let expires_at = deployment
                    .expires_at
                    .map(|stamp| expiry(&id, stamp))
                    .transpose()?;
                let priority_boost_until = deployment
                    .priority_boost_until
                    .map(|stamp| boost_until(&id, stamp))
                    .transpose()?;
                let (free_until, free_until_source) = free_until_pair(
                    &id,
                    deployment.free_until,
                    deployment.free_until_source.clone(),
                )?;
                inventory_deployments.push(DeploymentInventory {
                    id,
                    credential,
                    provider,
                    base_url,
                    upstream_model: deployment.upstream_model.into(),
                    priority: deployment.priority,
                    quota: deployment.quota,
                    shared_quota: deployment.shared_quota.as_deref().map(Arc::from),
                    expires_at,
                    priority_boost: deployment.priority_boost,
                    priority_boost_until,
                    free_until,
                    free_until_source,
                    billing: deployment.billing,
                    balance_consuming: deployment.balance_consuming,
                    fallback: deployment.fallback,
                    headers,
                });
            }
            inventory_models.push(ModelInventory {
                name: model.name.into(),
                aliases: model.aliases.into_iter().map(Arc::from).collect(),
                deployments: inventory_deployments,
            });
        }
        Ok(ConfigInventory {
            request_log: server.request_log,
            deny: server.deny,
            model_upgrades: model_upgrades
                .into_iter()
                .map(|upgrade| ModelUpgradeInventory {
                    request: upgrade.request,
                    supply: upgrade.supply,
                    supply_deployments: upgrade
                        .supply_deployments
                        .map(|ids| ids.into_iter().map(Arc::from).collect()),
                })
                .collect(),
            credentials: credential_inventories,
            shared_quotas,
            budgeted_credit_pools,
            models: inventory_models,
            free_only_policies: server
                .key_policies
                .iter()
                .filter(|policy| policy.free_only.unwrap_or(false))
                .map(|policy| FreeOnlyListPolicy {
                    models: policy.models.clone().unwrap_or_default(),
                    blocked: policy.blocked.clone().unwrap_or_default(),
                    billed_allow: policy.billed_allow.clone().unwrap_or_default(),
                    owned_subscription: policy.owned_subscription.unwrap_or(false),
                })
                .collect(),
        })
    }
}

impl RawConfig {
    fn into_runtime(self) -> Result<RuntimeConfig, ConfigError> {
        let RawConfig {
            server,
            routing,
            cooldown,
            credentials,
            shared_quotas: raw_shared_quotas,
            credit_pools: raw_credit_pools,
            subscription_guards: raw_subscription_guards,
            models,
            model_upgrades: raw_model_upgrades,
            budget_guards: raw_budget_guards,
            free_catalogs: raw_free_catalogs,
            discovered_legs,
        } = self;
        let request_timeout = timeout(server.request_timeout_ms)?;
        if server.max_request_bytes == 0 {
            return Err(invalid("max_request_bytes must be positive"));
        }
        let max_request_bytes = usize::try_from(server.max_request_bytes)
            .map_err(|_| invalid("max_request_bytes exceeds this platform"))?;
        if server.request_body_memory_bytes == 0 {
            return Err(invalid("request_body_memory_bytes must be positive"));
        }
        let request_body_memory_bytes = usize::try_from(server.request_body_memory_bytes)
            .map_err(|_| invalid("request_body_memory_bytes exceeds this platform"))?;
        if server.request_body_spool_dir.as_os_str().is_empty() {
            return Err(invalid("request_body_spool_dir must not be empty"));
        }
        if server.request_body_spool_budget_bytes == 0 {
            return Err(invalid("request_body_spool_budget_bytes must be positive"));
        }
        if server.drain_grace_ms > 10_000 {
            return Err(invalid("server.drain_grace_ms must be between 0 and 10000"));
        }
        if server.client_keys.is_empty() {
            return Err(invalid(
                "server.client_keys must contain at least one secret reference",
            ));
        }
        let client_keys = server
            .client_keys
            .iter()
            .map(|key| resolve_secret(key))
            .collect::<Result<Box<[_]>, _>>()?;
        let dashboard_key = server
            .dashboard_key
            .as_deref()
            .map(resolve_secret)
            .transpose()?;
        if dashboard_key
            .as_ref()
            .is_some_and(|key| client_keys.contains(key))
        {
            return Err(invalid(
                "server.dashboard_key must differ from server.client_keys",
            ));
        }
        let end_user = end_user_settings(&server)?;
        let key_policies = resolve_key_policies(server.key_policies, &client_keys)?;
        let char_filters = resolve_char_filters(server.char_filters, &client_keys)?;
        if server.deny.iter().any(|pattern| pattern.is_empty()) {
            return Err(invalid("server.deny patterns must be nonempty"));
        }
        let deny = server.deny;
        let max_image_bytes = match server.max_image_bytes {
            Some(0) => return Err(invalid("max_image_bytes must be positive")),
            other => other,
        };
        if routing.max_attempts == 0 {
            return Err(invalid("routing.max_attempts must be positive"));
        }
        if routing
            .fallback_on
            .iter()
            .any(|kind| !matches!(kind, ErrorKind::RateLimited | ErrorKind::QuotaExhausted))
        {
            return Err(invalid(
                "routing.fallback_on supports rate_limited and quota_exhausted only",
            ));
        }
        if cooldown.default_ms == 0
            || cooldown.max_ms < cooldown.default_ms
            || cooldown.max_ms > MAX_TIMEOUT_MS
            || cooldown.quota_max_ms < cooldown.max_ms
        {
            return Err(invalid(
                "cooldown must satisfy 0 < default_ms <= max_ms <= 86400000 and quota_max_ms >= max_ms",
            ));
        }

        let mut provider_kinds = HashMap::new();
        let mut credential_meta = HashMap::new();
        let mut api_keys = HashMap::new();
        let mut oauth = HashMap::new();
        let mut nous = HashMap::new();
        let mut dahl = HashMap::new();
        let mut autoclaw = HashMap::new();
        let mut acp_agents = HashMap::new();
        let mut shared_quotas = HashMap::new();
        for group in raw_shared_quotas {
            if group.quota.concurrent.is_some()
                || [
                    group.quota.rpm,
                    group.quota.rpd,
                    group.quota.tpm,
                    group.quota.tpd,
                ]
                .contains(&Some(0))
                || invalid_fixed_windows(&group.quota)
                || unpriced_spend_window(&group.quota)
            {
                return Err(invalid(
                    "shared quota supports positive rpm, rpd, tpm, tpd and fixed windows only; a usd_cents window needs a price",
                ));
            }
            let name: Arc<str> = group.name.as_str().into();
            if name.is_empty() || shared_quotas.insert(name.clone(), group.quota).is_some() {
                return Err(invalid("shared quota names must be nonempty and unique"));
            }
        }
        let mut credit_pools = HashMap::new();
        for pool in raw_credit_pools {
            let name: Arc<str> = pool.name.as_str().into();
            if name.is_empty()
                || credit_pools.contains_key(&name)
                || shared_quotas.contains_key(&name)
            {
                return Err(invalid(
                    "credit pool names must be nonempty, unique, and distinct from shared quotas",
                ));
            }
            if pool.reserve_micros_per_request == 0 {
                return Err(invalid(
                    "credit pool reserve_micros_per_request must be positive",
                ));
            }
            let reset_at = pool
                .reset_at
                .map(|stamp| rfc3339(&name, "reset_at", stamp))
                .transpose()?;
            let valid_until = pool
                .valid_until
                .map(|stamp| rfc3339(&name, "valid_until", stamp))
                .transpose()?;
            credit_pools.insert(
                name.clone(),
                CreditPool {
                    name,
                    budget_micros: pool.budget_micros,
                    reserve_micros_per_request: pool.reserve_micros_per_request,
                    reset_at,
                    valid_until,
                },
            );
        }
        let mut credential_quotas = HashMap::new();
        let mut credential_disabled = HashSet::new();
        let mut credential_upstream_models: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
        for credential in credentials {
            let (id, provider, quota, disabled, allowed_upstream_models) = match &credential {
                RawCredential::ApiKey {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                }
                | RawCredential::Oauth {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                }
                | RawCredential::NousPortal {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                }
                | RawCredential::Dahl {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                }
                | RawCredential::AutoClawPortal {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                }
                | RawCredential::AcpAgent {
                    id,
                    provider,
                    quota,
                    disabled,
                    allowed_upstream_models,
                    ..
                } => (
                    id,
                    provider,
                    quota.clone(),
                    *disabled,
                    allowed_upstream_models,
                ),
            };
            if [quota.rpm, quota.rpd, quota.tpm, quota.tpd, quota.concurrent].contains(&Some(0))
                || invalid_fixed_windows(&quota)
                || unpriced_spend_window(&quota)
            {
                return Err(invalid(
                    "credential quota supports positive rpm, rpd, tpm, tpd, concurrent and fixed windows only; a usd_cents window needs a price",
                ));
            }
            if id.is_empty() || provider.is_empty() || provider_kinds.contains_key(id.as_str()) {
                return Err(invalid(
                    "credential IDs must be unique and IDs and providers must be nonempty",
                ));
            }
            if let Some(models) = allowed_upstream_models {
                if models.is_empty() {
                    return Err(invalid(
                        "credential allowed_upstream_models must be nonempty when present",
                    ));
                }
                let mut allowed = HashSet::new();
                for model in models {
                    if model.is_empty() || model == "*" {
                        return Err(invalid(
                            "credential allowed_upstream_models entries must be nonempty exact upstream model ids",
                        ));
                    }
                    let model: Arc<str> = model.as_str().into();
                    if !allowed.insert(model) {
                        return Err(invalid(
                            "credential allowed_upstream_models entries must be unique",
                        ));
                    }
                }
                credential_upstream_models.insert(id.as_str().into(), allowed);
            }
            let id: Arc<str> = id.as_str().into();
            let provider = ProviderKind(provider.as_str().into());
            provider_kinds.insert(id.clone(), provider.clone());
            credential_meta.insert(
                id.clone(),
                CredentialMeta {
                    provider: provider.clone(),
                    oauth: matches!(
                        credential,
                        RawCredential::Oauth { .. }
                            | RawCredential::NousPortal { .. }
                            | RawCredential::AutoClawPortal { .. }
                    ),
                },
            );
            if disabled {
                credential_disabled.insert(id.clone());
            }
            if quota != QuotaSpec::default() {
                credential_quotas.insert(id.clone(), quota);
            }
            match credential {
                RawCredential::ApiKey { key, .. } => {
                    api_keys.insert(
                        id,
                        ApiKey {
                            provider,
                            key: resolve_secret(&key)?,
                        },
                    );
                }
                RawCredential::AcpAgent {
                    command,
                    args,
                    env,
                    cwd,
                    home,
                    turn_timeout_ms,
                    session_mode,
                    auth_method,
                    model_selection,
                    ..
                } => {
                    if provider.0.as_ref() != provider::ACP_AGENT {
                        return Err(invalid(
                            "acp_agent credentials must set provider = \"acp_agent\"",
                        ));
                    }
                    let absolute = |value: &str, field: &str| -> Result<PathBuf, ConfigError> {
                        let path = PathBuf::from(value);
                        if value.is_empty() || !path.is_absolute() {
                            return Err(invalid(&format!(
                                "acp_agent {field} must be an absolute path"
                            )));
                        }
                        Ok(path)
                    };
                    let command = absolute(&command, "command")?;
                    let home = absolute(&home, "home")?;
                    let cwd = cwd.as_deref().map(|cwd| absolute(cwd, "cwd")).transpose()?;
                    let env = env
                        .iter()
                        .map(|(name, value)| {
                            if name.is_empty() || name.bytes().any(|b| b == b'=' || b == 0) {
                                return Err(invalid(
                                    "acp_agent env names must be nonempty and must not contain '='",
                                ));
                            }
                            if name == "HOME" || name.starts_with("XDG_") {
                                return Err(invalid(
                                    "acp_agent env may not override the sandbox HOME or XDG_* dirs",
                                ));
                            }
                            let value = if value.starts_with("env:") || value.starts_with("file:") {
                                resolve_reference(value)?
                            } else {
                                value.clone()
                            };
                            if value.bytes().any(|b| b == 0) {
                                return Err(invalid("acp_agent env values must not contain NUL"));
                            }
                            Ok((name.clone(), value))
                        })
                        .collect::<Result<BTreeMap<_, _>, ConfigError>>()?;
                    let auth_method = auth_method
                        .map(|m| {
                            if m.is_empty() {
                                Err(invalid("acp_agent auth_method must be nonempty"))
                            } else {
                                Ok(m)
                            }
                        })
                        .transpose()?;
                    let model_selection =
                        match model_selection.as_deref().unwrap_or("top_level") {
                            "top_level" => llmux_types::AcpModelSelection::TopLevel,
                            "kiro_v3" => llmux_types::AcpModelSelection::KiroV3,
                            _ => return Err(invalid(
                                "acp_agent model_selection must be \"top_level\" or \"kiro_v3\"",
                            )),
                        };
                    acp_agents.insert(
                        id,
                        AcpAgentSpec {
                            command,
                            args,
                            env,
                            cwd,
                            home,
                            turn_timeout: timeout(turn_timeout_ms.unwrap_or(120_000))?,
                            mode: match session_mode.unwrap_or(RawAcpSessionMode::PerRequest) {
                                RawAcpSessionMode::PerRequest => AcpSessionMode::PerRequest,
                                RawAcpSessionMode::Persistent => AcpSessionMode::Persistent,
                            },
                            auth_method,
                            model_selection,
                        },
                    );
                }
                RawCredential::Dahl {
                    fingerprint,
                    state_file,
                    base_url,
                    allocation_tokens,
                    allocate_entire_pool,
                    request_timeout_ms,
                    ..
                } => {
                    let base_url =
                        base_url.unwrap_or_else(|| "https://inference.dahl.global".into());
                    upstream_uri(&base_url).map_err(|_| invalid("dahl base_url must be HTTPS (HTTP only for loopback), without credentials, query or fragment"))?;
                    let state_path = PathBuf::from(&state_file);
                    if state_file.is_empty() || !state_path.is_absolute() {
                        return Err(invalid("dahl state_file must be an absolute path"));
                    }
                    let allocate_entire_pool = allocate_entire_pool.unwrap_or(false);
                    match (allocation_tokens, allocate_entire_pool) {
                        (Some(0), _) => {
                            return Err(invalid("dahl allocation_tokens must be positive"));
                        }
                        (None, false) => {
                            return Err(invalid(
                                "dahl requires allocation_tokens or allocate_entire_pool = true",
                            ));
                        }
                        _ => {}
                    }
                    dahl.insert(
                        id,
                        DahlCredential {
                            base_url,
                            fingerprint: resolve_secret(&fingerprint)?,
                            state_path,
                            allocation_tokens,
                            allocate_entire_pool,
                            request_timeout: timeout(request_timeout_ms.unwrap_or(30_000))?,
                        },
                    );
                }
                RawCredential::NousPortal {
                    state_file,
                    refresh_skew_ms,
                    request_timeout_ms,
                    ..
                } => {
                    let state_path = PathBuf::from(&state_file);
                    if state_file.is_empty() || !state_path.is_absolute() {
                        return Err(invalid("nous_portal state_file must be an absolute path"));
                    }
                    if NousState::load(&state_path).is_err() {
                        return Err(invalid("nous_portal state_file is missing or unreadable; run `llmux-login nous` to sign in and create it"));
                    }
                    let refresh_skew_ms = refresh_skew_ms.unwrap_or(120_000);
                    if refresh_skew_ms > MAX_TIMEOUT_MS {
                        return Err(invalid(
                            "nous_portal refresh_skew_ms must be at most 86400000",
                        ));
                    }
                    nous.insert(
                        id,
                        NousPortalCredential {
                            state_path,
                            refresh_skew: Duration::from_millis(refresh_skew_ms),
                            request_timeout: timeout(request_timeout_ms.unwrap_or(30_000))?,
                        },
                    );
                }
                RawCredential::AutoClawPortal {
                    state_file,
                    app_id,
                    app_key,
                    refresh_skew_ms,
                    request_timeout_ms,
                    ..
                } => {
                    let state_path = PathBuf::from(&state_file);
                    if state_file.is_empty() || !state_path.is_absolute() {
                        return Err(invalid(
                            "autoclaw_portal state_file must be an absolute path",
                        ));
                    }
                    if AutoClawState::load(&state_path).is_err() {
                        return Err(invalid("autoclaw_portal state_file is missing or unreadable; it holds the signed-in account's tokens"));
                    }
                    let refresh_skew_ms = refresh_skew_ms.unwrap_or(300_000);
                    if refresh_skew_ms > MAX_TIMEOUT_MS {
                        return Err(invalid(
                            "autoclaw_portal refresh_skew_ms must be at most 86400000",
                        ));
                    }
                    let app_id = resolve_secret(&app_id)?;
                    let app_key = resolve_secret(&app_key)?;
                    autoclaw.insert(
                        id,
                        AutoClawPortalCredential {
                            state_path,
                            app_id,
                            app_key,
                            refresh_skew: Duration::from_millis(refresh_skew_ms),
                            request_timeout: timeout(request_timeout_ms.unwrap_or(30_000))?,
                        },
                    );
                }
                RawCredential::Oauth {
                    token_url,
                    client_id,
                    refresh_token,
                    client_secret,
                    scopes,
                    resource,
                    token_field,
                    refresh_skew_ms,
                    request_timeout_ms,
                    ..
                } => {
                    let token_url = required_oauth(token_url, "token_url")?;
                    upstream_uri(&token_url).map_err(|_| invalid("oauth token_url must be HTTPS (HTTP only for loopback), without credentials, query or fragment"))?;
                    let client_id = required_oauth(client_id, "client_id")?;
                    let reference = required_oauth(refresh_token, "refresh_token")?;
                    let refresh_token = resolve_secret(&reference)?;
                    let refresh_token_path = reference.strip_prefix("file:").map(PathBuf::from);
                    if let Some(resource) = &resource {
                        let valid = resource.parse::<Uri>().is_ok_and(|uri| {
                            uri.scheme_str() == Some("https")
                                && uri.authority().is_some_and(|a| {
                                    !a.host().is_empty() && !a.as_str().contains('@')
                                })
                                && !resource.contains('#')
                        });
                        if !valid {
                            return Err(invalid("oauth resource must be an absolute HTTPS URL without credentials or fragment"));
                        }
                    }
                    let client_secret = client_secret.as_deref().map(resolve_secret).transpose()?;
                    let scopes = scopes.filter(|scopes| !scopes.is_empty());
                    if scopes.as_ref().is_some_and(|scopes| {
                        scopes.iter().any(|scope| {
                            scope.is_empty()
                                || !scope.bytes().all(|b| {
                                    b == 0x21
                                        || (0x23..=0x5b).contains(&b)
                                        || (0x5d..=0x7e).contains(&b)
                                })
                        })
                    }) {
                        return Err(invalid(
                            "oauth scopes must contain nonempty OAuth scope tokens",
                        ));
                    }
                    let refresh_skew_ms = refresh_skew_ms.unwrap_or(60_000);
                    if refresh_skew_ms > MAX_TIMEOUT_MS {
                        return Err(invalid("oauth refresh_skew_ms must be at most 86400000"));
                    }
                    if token_field.as_deref().is_some_and(str::is_empty) {
                        return Err(invalid("oauth token_field must be nonempty"));
                    }
                    oauth.insert(
                        id,
                        OAuthCredential {
                            token_url,
                            client_id,
                            refresh_token,
                            client_secret,
                            scopes,
                            resource,
                            token_field,
                            refresh_token_path,
                            refresh_skew: Duration::from_millis(refresh_skew_ms),
                            request_timeout: timeout(request_timeout_ms.unwrap_or(30_000))?,
                        },
                    );
                }
            }
        }

        if models.is_empty() {
            return Err(invalid("at least one model is required"));
        }
        let mut model_names = HashMap::new();
        let mut catch_all = None;
        let mut catch_all_exclude = Vec::new();
        let mut model_allowed_keys = HashMap::new();
        let mut canonical_models = Vec::new();
        let mut canonical_indices: HashMap<Arc<str>, usize> = HashMap::new();
        let mut deployment_ids = HashSet::new();
        let mut deployments = Vec::new();
        for model in models {
            let is_catch_all = model.name == "*";
            if is_catch_all {
                if catch_all.replace(canonical_models.len()).is_some()
                    || !model.aliases.is_empty()
                    || model.allowed_keys.is_some()
                {
                    return Err(invalid(
                        "only one catch-all is allowed, without aliases or allowed_keys",
                    ));
                }
                for pattern in model.exclude.unwrap_or_default() {
                    if pattern.is_empty()
                        || pattern.strip_suffix('*').unwrap_or(&pattern).contains('*')
                    {
                        return Err(invalid("exclude entries must be nonempty exact ids or prefixes with one trailing *"));
                    }
                    catch_all_exclude.push(pattern.to_ascii_lowercase());
                }
            } else if model.exclude.is_some() {
                return Err(invalid("exclude is only valid on the catch-all model"));
            }
            let allowed_keys = model
                .allowed_keys
                .as_ref()
                .map(|refs| {
                    let keys = refs
                        .iter()
                        .map(|key| resolve_secret(key))
                        .collect::<Result<Box<[_]>, _>>()?;
                    if keys.is_empty() || keys.iter().any(|key| !client_keys.contains(key)) {
                        return Err(invalid(
                            "allowed_keys must be a nonempty subset of server.client_keys",
                        ));
                    }
                    Ok(keys)
                })
                .transpose()?;
            if let Some(keys) = allowed_keys {
                model_allowed_keys.insert(canonical_models.len(), keys);
            }
            let name: Arc<str> = model.name.into();
            canonical_indices.insert(name.clone(), canonical_models.len());
            for alias in std::iter::once(name.clone())
                .chain(model.aliases.into_iter().map(Arc::from))
                .filter(|_| !is_catch_all)
            {
                if alias.is_empty()
                    || alias.as_ref() == "*"
                    || model_names.insert(alias, canonical_models.len()).is_some()
                {
                    return Err(invalid(
                        "model names and aliases must be nonempty and globally unique",
                    ));
                }
            }
            if model.capabilities.max_context == Some(0) {
                return Err(invalid("max_context must be positive"));
            }
            let mut candidates = Vec::new();
            for dep in model.deployments {
                let id: Arc<str> = dep.id.into();
                if !valid_identifier(&id) || !deployment_ids.insert(id.clone()) {
                    return Err(invalid("deployment IDs must be unique and use ASCII letters, digits, '.', '_' or '-'"));
                }
                let provider = match (&dep.auth, &dep.credential, &dep.provider) {
                    (Some(DeploymentAuth::None), None, Some(provider))
                        if matches!(
                            provider.as_str(),
                            provider::OPENAI
                                | provider::OPENAI_COMPAT
                                | provider::OPENCODE
                                | provider::DEVIN_ACP
                                | provider::AWS_QUICK
                        ) =>
                    {
                        ProviderKind(provider.as_str().into())
                    }
                    (None, Some(credential), None) => provider_kinds
                        .get(credential.as_str())
                        .cloned()
                        .ok_or_else(|| invalid("deployment references an unknown credential"))?,
                    _ => return Err(invalid("deployment requires a credential, or auth = 'none' with an OpenAI-compatible provider; do not combine them")),
                };
                if provider.0.as_ref() == provider::OPENAI_RESPONSES
                    && dep
                        .credential
                        .as_deref()
                        .is_some_and(|id| oauth.contains_key(id))
                    && !model_allowed_keys.contains_key(&canonical_models.len())
                {
                    return Err(invalid("OAuth openai_responses models require allowed_keys for the owner's gateway keys"));
                }
                if !dep.strip_request_fields.is_empty() {
                    match provider.0.as_ref() {
                        provider::OPENAI | provider::OPENAI_COMPAT | provider::DEEPAI_CODE => {}
                        provider::ANTHROPIC
                            if dep.strip_request_fields.iter().all(|field| {
                                matches!(
                                    field,
                                    ChatRequestField::Temperature
                                        | ChatRequestField::TopP
                                        | ChatRequestField::TopK
                                )
                            }) => {}
                        provider::ANTHROPIC => {
                            return Err(invalid(
                                "strip_request_fields on anthropic accepts only temperature, top_p and top_k",
                            ))
                        }
                        _ => {
                            return Err(invalid(
                                "strip_request_fields requires openai, openai_compat, deepai_code or anthropic",
                            ))
                        }
                    }
                }
                // FreeCode2API is excluded from free routing (docs/free-providers.md,
                // 2026-12-27): its terms forbid rotating devices or accounts to
                // multiply free allowances. The adapter stays for an owner's own
                // opt-in route, so no billing class the free-only gate could route
                // is configurable: only `billed` passes. This asks the gate's own
                // class question with the owned-subscription opt-in a free-only key
                // may grant, so a class added to the gate is refused here too.
                if provider.0.as_ref() == provider::FREECODE && dep.billing.eligible(true, true) {
                    return Err(invalid(&format!(
                        "deployment {id} uses the freecode provider, which docs/free-providers.md excludes from free routing; register it with billing = \"billed\" or drop the deployment"
                    )));
                }
                let base_url = dep
                    .base_url
                    .as_deref()
                    .or_else(|| default_base_url(&provider))
                    .ok_or_else(|| invalid("deployment requires base_url"))?;
                if dep.upstream_model.is_empty() {
                    return Err(invalid("upstream_model must not be empty"));
                }
                if (dep.upstream_model == "*") != is_catch_all {
                    return Err(invalid(
                        "upstream_model must be * exactly for catch-all deployments",
                    ));
                }
                if !is_catch_all {
                    if let Some(conflict) = model_identity_conflict(&name, &dep.upstream_model) {
                        return Err(invalid(&format!(
                            "deployment {id} model identity mismatch: canonical model '{name}' conflicts with upstream_model '{}' ({})",
                            dep.upstream_model,
                            conflict.reason()
                        )));
                    }
                }
                if let Some(credential) = dep.credential.as_deref() {
                    if let Some(allowed) = credential_upstream_models.get(credential) {
                        if !allowed.contains(dep.upstream_model.as_str()) {
                            return Err(invalid(&format!(
                                "deployment {id} upstream_model is outside credential {credential}'s allowed_upstream_models"
                            )));
                        }
                    }
                }
                if dep.max_context == Some(0) {
                    return Err(invalid("max_context must be positive"));
                }
                if dep.nonstream_max_output_tokens == Some(0) {
                    return Err(invalid("nonstream_max_output_tokens must be positive"));
                }
                // An omitted base URL is the provider default; the marker
                // is judged only against the URL as written.
                let free_marked = dep
                    .base_url
                    .as_deref()
                    .is_some_and(|base_url| free_marked(base_url, &dep.upstream_model));
                // A free-marked upstream model is free for everyone, so a
                // plan marker on it would hide the cheaper classification.
                if dep.billing != Billing::Free && free_marked {
                    return Err(invalid(&format!(
                        "deployment {id} upstream_model '{}' is a free-marked upstream model; register it with billing = \"free\" or drop the marker",
                        dep.upstream_model
                    )));
                }
                let quota = &dep.quota;
                if [quota.rpm, quota.rpd, quota.tpm, quota.tpd, quota.concurrent].contains(&Some(0))
                    || invalid_fixed_windows(quota)
                    || unpriced_spend_window(quota)
                {
                    return Err(invalid(
                        "configured limits must be positive; a usd_cents window needs a price",
                    ));
                }
                let shared_quota = dep
                    .shared_quota
                    .map(|name| {
                        let name: Arc<str> = name.as_str().into();
                        (shared_quotas.contains_key(&name) || credit_pools.contains_key(&name))
                            .then_some(name)
                            .ok_or_else(|| invalid("deployment references an unknown shared_quota"))
                    })
                    .transpose()?;
                let idx = DeploymentIdx(
                    u32::try_from(deployments.len())
                        .map_err(|_| invalid("too many deployments"))?,
                );
                candidates.push(idx);
                let expires_at = dep.expires_at.map(|stamp| expiry(&id, stamp)).transpose()?;
                let priority_boost_until = dep
                    .priority_boost_until
                    .map(|stamp| boost_until(&id, stamp))
                    .transpose()?;
                let (free_until, free_until_source) =
                    free_until_pair(&id, dep.free_until, dep.free_until_source.clone())?;
                if dep.priority_boost.is_some() && priority_boost_until.is_none() {
                    return Err(invalid(&format!(
                        "deployment {id} priority_boost requires priority_boost_until"
                    )));
                }
                let base_url = upstream_uri(base_url)?;
                if let Some(message) = gemini_supply::target_error(provider.0.as_ref(), &base_url) {
                    return Err(invalid(message));
                }
                let headers = deployment_headers(
                    dep.headers,
                    dep.auth.is_some(),
                    provider.0.as_ref(),
                    &base_url,
                )?;
                deployments.push(Deployment {
                    headers,
                    fallback: dep.fallback || is_catch_all,
                    idx,
                    id,
                    provider,
                    credential: dep.credential.unwrap_or_default().into(),
                    base_url,
                    upstream_model: dep.upstream_model.into(),
                    strip_request_fields: dep.strip_request_fields,
                    priority: dep.priority,
                    quota: dep.quota,
                    shared_quota,
                    timeout: timeout(dep.timeout_ms.unwrap_or(server.request_timeout_ms))?,
                    max_context: dep.max_context.or(model.capabilities.max_context),
                    nonstream_max_output_tokens: dep.nonstream_max_output_tokens,
                    expires_at,
                    free_until,
                    free_until_source,
                    priority_boost: dep.priority_boost,
                    priority_boost_until,
                    billing: dep.billing,
                    balance_consuming: dep.balance_consuming,
                });
            }

            candidates.sort_by_key(|idx| deployments[idx.0 as usize].priority);
            canonical_models.push(CanonicalModel {
                name,
                capabilities: model.capabilities,
                context_overflow: model.context_overflow,
                deployments: candidates.into_boxed_slice(),
            });
        }

        consistent_free_billing(&deployments)?;
        let mut model_upgrade_deployments: HashMap<usize, Vec<DeploymentIdx>> = HashMap::new();
        let mut exact_first_upgrade_requests = HashSet::new();
        let mut upgrade_pairs = HashSet::new();
        for upgrade in raw_model_upgrades {
            if upgrade.request.is_empty() || upgrade.supply.is_empty() {
                return Err(invalid(
                    "model upgrade request and supply must be nonempty exact canonical model names",
                ));
            }
            let (Some(&request_idx), Some(&supply_idx)) = (
                canonical_indices.get(upgrade.request.as_str()),
                canonical_indices.get(upgrade.supply.as_str()),
            ) else {
                return Err(invalid(&format!(
                    "model upgrade {} -> {} must name existing canonical models, not aliases",
                    upgrade.request, upgrade.supply
                )));
            };
            if !upgrade_pairs.insert((upgrade.request.clone(), upgrade.supply.clone())) {
                return Err(invalid(&format!(
                    "model upgrade {} -> {} must be unique",
                    upgrade.request, upgrade.supply
                )));
            }
            if let Some(conflict) = upgrade_substitution_conflict(&upgrade.request, &upgrade.supply)
            {
                return Err(invalid(&format!(
                    "model upgrade {} -> {} rejected: {}",
                    upgrade.request,
                    upgrade.supply,
                    conflict.reason()
                )));
            }
            // An exception or variant pair opens only the supply legs the
            // operator names; it never falls back to every supply deployment.
            let named_legs_required =
                approved_upgrade_shape_exception(&upgrade.request, &upgrade.supply)
                    || variant_substitution_pair(&upgrade.request, &upgrade.supply);
            if named_legs_required
                && upgrade
                    .supply_deployments
                    .as_ref()
                    .is_none_or(Vec::is_empty)
            {
                return Err(invalid(&format!(
                    "model upgrade {} -> {} requires explicit supply_deployments",
                    upgrade.request, upgrade.supply
                )));
            }
            match (
                model_allowed_keys.get(&request_idx),
                model_allowed_keys.get(&supply_idx),
            ) {
                (_, None) => {}
                (None, Some(_)) => {
                    return Err(invalid(&format!(
                        "model upgrade {} -> {} rejected: the request model is unrestricted but the supply model restricts allowed_keys",
                        upgrade.request, upgrade.supply
                    )));
                }
                (Some(request_keys), Some(supply_keys)) => {
                    if !request_keys
                        .iter()
                        .all(|key| supply_keys.iter().any(|supply_key| supply_key == key))
                    {
                        return Err(invalid(&format!(
                            "model upgrade {} -> {} rejected: request allowed_keys must be a subset of the supply model's allowed_keys",
                            upgrade.request, upgrade.supply
                        )));
                    }
                }
            }
            if canonical_models[request_idx].capabilities.stream
                && !canonical_models[supply_idx].capabilities.stream
            {
                return Err(invalid(&format!(
                    "model upgrade {} -> {} rejected: supply does not support streaming",
                    upgrade.request, upgrade.supply
                )));
            }
            let supply_deployments = match &upgrade.supply_deployments {
                None => canonical_models[supply_idx].deployments.to_vec(),
                Some(ids) if ids.is_empty() => {
                    return Err(invalid(&format!(
                        "model upgrade {} -> {} supply_deployments must be omitted or name at least one deployment",
                        upgrade.request, upgrade.supply
                    )));
                }
                Some(ids) => {
                    let mut seen = HashSet::new();
                    let mut selected = Vec::with_capacity(ids.len());
                    for id in ids {
                        if id.is_empty() || !seen.insert(id.clone()) {
                            return Err(invalid(&format!(
                                "model upgrade {} -> {} supply_deployments must be nonempty and unique",
                                upgrade.request, upgrade.supply
                            )));
                        }
                        let Some(&idx) = canonical_models[supply_idx]
                            .deployments
                            .iter()
                            .find(|idx| deployments[idx.0 as usize].id.as_ref() == id.as_str())
                        else {
                            return Err(invalid(&format!(
                                "model upgrade {} -> {} supply_deployments must name deployments of the supply model",
                                upgrade.request, upgrade.supply
                            )));
                        };
                        selected.push(idx);
                    }
                    selected
                }
            };
            for &idx in &supply_deployments {
                let deployment = &deployments[idx.0 as usize];
                if is_eco_upstream_model(deployment.upstream_model.as_ref())
                    && !eco_upstream_identity_exception(
                        upgrade.request.as_str(),
                        deployment.upstream_model.as_ref(),
                    )
                {
                    return Err(invalid(&format!(
                        "model upgrade {} -> {} supply deployment {} uses eco upstream {} but the request model is not an approved eco exception",
                        upgrade.request,
                        upgrade.supply,
                        deployment.id.as_ref(),
                        deployment.upstream_model.as_ref(),
                    )));
                }
            }
            if exact_first_upgrade_shape_exception(&upgrade.request, &upgrade.supply)
                || variant_substitution_pair(&upgrade.request, &upgrade.supply)
            {
                exact_first_upgrade_requests.insert(request_idx);
            }
            model_upgrade_deployments
                .entry(request_idx)
                .or_default()
                .extend(supply_deployments);
        }
        let model_upgrade_deployments: HashMap<usize, Box<[DeploymentIdx]>> =
            model_upgrade_deployments
                .into_iter()
                .map(|(idx, deployments)| (idx, deployments.into_boxed_slice()))
                .collect();
        for (index, model) in canonical_models.iter().enumerate() {
            // An upgrade pair only counts as supply when it resolves to at
            // least one deployment. With the one-hop rule a pair onto an
            // upgrade-only supply yields zero candidates, so the model would
            // be accepted yet statically unservable.
            let has_upgrade_supply = model_upgrade_deployments
                .get(&index)
                .is_some_and(|deployments| !deployments.is_empty());
            if model.deployments.is_empty() && !has_upgrade_supply {
                return Err(invalid(
                    "each model needs at least one deployment or an explicit model upgrade",
                ));
            }
        }

        let subscription_guards =
            resolve_subscription_guards(raw_subscription_guards, &provider_kinds, &deployments)?;
        let budget_guards = budget_guards(raw_budget_guards, &api_keys, &deployments)?;
        let exact_first_matching_deployments = exact_first_upgrade_requests
            .iter()
            .map(|&request_idx| {
                let request_name = canonical_models[request_idx].name.as_ref();
                let matching = canonical_models[request_idx]
                    .deployments
                    .iter()
                    .copied()
                    .filter(|idx| {
                        !known_variant_upstream_mismatch(
                            request_name,
                            deployments[idx.0 as usize].upstream_model.as_ref(),
                        )
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                (request_idx, matching)
            })
            .collect();

        let free_catalogs = resolve_free_catalogs(
            raw_free_catalogs,
            &shared_quotas,
            &credit_pools,
            &api_keys,
            &oauth,
            &nous,
            &dahl,
            &autoclaw,
            &acp_agents,
        )?;

        let mut config = RuntimeConfig {
            budget_guards,
            free_catalogs,
            discovered_legs: discovered_legs.into_iter().map(Arc::from).collect(),
            free_allowance_unknown: Box::new([]),
            shared_quotas,
            credit_pools,
            subscription_guards,
            credential_quotas,
            credential_disabled,
            server: ServerConfig {
                listen: server.listen,
                client_keys,
                key_policies,
                deny: deny.into_boxed_slice(),
                request_timeout,
                max_request_bytes,
                request_body_memory_bytes,
                request_body_spool_dir: server.request_body_spool_dir,
                leg_state_path: server.leg_state_path,
                client_version_state_dir: server.client_version_state_dir,
                char_filters,
                ledger_recheck: Duration::from_secs(
                    server
                        .ledger_recheck_secs
                        .unwrap_or(DEFAULT_LEDGER_RECHECK_SECS),
                ),
                leg_state_poll_interval: match server.leg_state_poll_interval_secs {
                    Some(0) => None,
                    Some(secs) => Some(Duration::from_secs(secs)),
                    None => Some(Duration::from_secs(DEFAULT_LEG_STATE_POLL_INTERVAL_SECS)),
                },
                request_body_spool_budget_bytes: server.request_body_spool_budget_bytes,
                shutdown_timeout: timeout(server.shutdown_timeout_ms)?,
                drain_grace: Duration::from_millis(server.drain_grace_ms),
                expose_routing_headers: server.expose_routing_headers,
                dashboard_key,
                request_log: server.request_log,
                end_user_header: end_user.header,
                end_user_salt: end_user.salt,
                end_user_from_body: end_user.from_body,
                remote_images: server.remote_images,
                max_image_bytes,
            },
            routing: RoutingConfig {
                max_attempts: routing.max_attempts,
                fallback_on: routing.fallback_on.into_boxed_slice(),
            },
            cooldown: CooldownConfig {
                default: Duration::from_millis(cooldown.default_ms),
                max: Duration::from_millis(cooldown.max_ms),
                quota_max: Duration::from_millis(cooldown.quota_max_ms),
            },
            api_keys,
            oauth,
            nous,
            dahl,
            autoclaw,
            acp_agents,
            credential_meta,
            model_names,
            catch_all,
            catch_all_exclude,
            model_allowed_keys,
            models: canonical_models.into_boxed_slice(),
            deployments: deployments.into_boxed_slice(),
            model_upgrade_deployments,
            exact_first_upgrade_requests,
            exact_first_matching_deployments,
        };
        config.free_allowance_unknown = unknown_free_allowance(&config);
        Ok(config)
    }
}

fn budget_guards(
    raw: Vec<RawBudgetGuard>,
    api_keys: &HashMap<Arc<str>, ApiKey>,
    deployments: &[Deployment],
) -> Result<Box<[BudgetGuard]>, ConfigError> {
    let mut ids = HashSet::new();
    raw.into_iter()
        .map(|guard| {
            if guard.id.is_empty() || !ids.insert(guard.id.clone()) {
                return Err(invalid("budget guard ids must be nonempty and unique"));
            }
            let id = &guard.id;
            if !api_keys.contains_key(guard.credential.as_str()) {
                return Err(invalid(&format!(
                    "budget guard {id} credential must name an api_key credential"
                )));
            }
            let mut extra = HashSet::new();
            for dep in &guard.deployments {
                if !deployments.iter().any(|known| known.id.as_ref() == dep) || !extra.insert(dep)
                {
                    return Err(invalid(&format!(
                        "budget guard {id} deployments must be unique known deployment ids"
                    )));
                }
            }
            if !guard.internal_budget_usd.is_finite() || guard.internal_budget_usd <= 0.0 {
                return Err(invalid(&format!(
                    "budget guard {id} internal_budget_usd must be positive and finite"
                )));
            }
            if guard.external_models.iter().any(String::is_empty) {
                return Err(invalid(&format!(
                    "budget guard {id} external_models entries must be nonempty"
                )));
            }
            if guard.prices.iter().any(|(model, price)| {
                model.is_empty()
                    || [price.input, price.cached_input, price.output]
                        .iter()
                        .any(|usd| !usd.is_finite() || *usd < 0.0)
            }) {
                return Err(invalid(&format!(
                    "budget guard {id} prices must name a model and be finite and non-negative"
                )));
            }
            if guard.poll_interval_secs < MIN_BUDGET_POLL_SECS
                || guard.poll_interval_secs > MAX_TIMEOUT_MS / 1000
            {
                return Err(invalid(&format!(
                    "budget guard {id} poll_interval_secs must be between 60 and 86400"
                )));
            }
            let usage_url = upstream_uri(&guard.usage_url).map_err(|_| {
                invalid(&format!(
                    "budget guard {id} usage_url must be HTTPS (HTTP only for loopback) with no credentials, query or fragment"
                ))
            })?;
            Ok(BudgetGuard {
                id: guard.id.as_str().into(),
                credential: guard.credential.as_str().into(),
                deployments: guard
                    .deployments
                    .iter()
                    .map(|dep| Arc::from(dep.as_str()))
                    .collect(),
                usage_url,
                usage_format: guard.usage_format,
                internal_budget_usd: guard.internal_budget_usd,
                external_models: guard.external_models.into_boxed_slice(),
                prices: guard.prices,
                poll_interval: Duration::from_secs(guard.poll_interval_secs),
            })
        })
        .collect()
}

fn invalid(message: &str) -> ConfigError {
    ConfigError::Invalid(message.to_owned())
}

/// Resolve `[[subscription_guards]]` and require one for every credential an
/// `owned_subscription` deployment draws on. An owned subscription is a
/// person's account: it is only served under an explicit, complete ceiling.
fn resolve_subscription_guards(
    raw: Vec<RawSubscriptionGuard>,
    credentials: &HashMap<Arc<str>, ProviderKind>,
    deployments: &[Deployment],
) -> Result<HashMap<Arc<str>, SubscriptionGuard>, ConfigError> {
    let mut guards = HashMap::new();
    for entry in raw {
        let positive = |value: Option<u32>| value.filter(|value| *value > 0);
        let (Some(concurrent), Some(rpm), Some(rph), Some(rpd)) = (
            positive(entry.concurrent),
            positive(entry.rpm),
            positive(entry.rph),
            positive(entry.rpd),
        ) else {
            return Err(invalid(
                "subscription_guards entries need positive concurrent, rpm, rph and rpd",
            ));
        };
        let Some((credential, _)) = credentials.get_key_value(entry.credential.as_str()) else {
            return Err(invalid(
                "subscription_guards entries must name a configured credential",
            ));
        };
        let trip_429s = entry.trip_429s.unwrap_or(DEFAULT_TRIP_429S);
        if trip_429s == 0 {
            return Err(invalid(
                "subscription_guards trip_429s must be positive: a zero would park the account on no signal",
            ));
        }
        let trip_file = match entry.trip_file {
            Some(path) if path.trim().is_empty() => {
                return Err(invalid(
                    "subscription_guards trip_file must be a nonempty path",
                ));
            }
            path => path.map(Arc::from),
        };
        let guard = SubscriptionGuard {
            concurrent,
            rpm,
            rph,
            rpd,
            trip_429s,
            trip_file,
        };
        if guards.insert(credential.clone(), guard).is_some() {
            return Err(invalid("subscription_guards must not repeat a credential"));
        }
    }
    for dep in deployments {
        if dep.billing != Billing::OwnedSubscription {
            continue;
        }
        if dep.credential.is_empty() {
            return Err(invalid(
                "owned_subscription deployments need a credential: an anonymous leg has no account to guard",
            ));
        }
        if !guards.contains_key(&dep.credential) {
            return Err(invalid(
                "owned_subscription deployments need a subscription_guards entry for their credential",
            ));
        }
    }
    Ok(guards)
}

/// Resolve `[[server.key_policies]]` entries into a `client_keys`-aligned
/// vector. Each entry must name one configured key; an entry that neither
/// allows nor blocks anything is meaningless and rejected.
fn resolve_key_policies(
    raw: Vec<RawKeyPolicy>,
    client_keys: &[Arc<str>],
) -> Result<Box<[Option<KeyPolicy>]>, ConfigError> {
    let mut policies: Vec<Option<KeyPolicy>> = (0..client_keys.len()).map(|_| None).collect();
    for entry in raw {
        let resolved = resolve_secret(&entry.key)?;
        let Some(index) = client_keys
            .iter()
            .position(|key| key.as_ref() == resolved.as_ref())
        else {
            return Err(invalid(
                "server.key_policies keys must be entries of server.client_keys",
            ));
        };
        let models = entry.models.unwrap_or_default();
        let blocked = entry.blocked.unwrap_or_default();
        let free_only = entry.free_only.unwrap_or(false);
        let billed_allow = entry.billed_allow.unwrap_or_default();
        let owned_subscription = entry.owned_subscription.unwrap_or(false);
        // The opt-in only widens a free-only key; on any other key it would
        // be a no-op that hides a misconfiguration.
        if owned_subscription && !free_only {
            return Err(invalid(
                "server.key_policies owned_subscription requires free_only = true",
            ));
        }
        if !billed_allow.is_empty() && !free_only {
            return Err(invalid(
                "server.key_policies billed_allow requires free_only = true",
            ));
        }
        if billed_allow
            .iter()
            .any(|id| id.is_empty() || id.contains(['*', '?']))
        {
            return Err(invalid(
                "server.key_policies billed_allow requires nonempty exact model IDs, not globs",
            ));
        }
        if models.is_empty() && blocked.is_empty() && !free_only && entry.traffic_class.is_none() {
            return Err(invalid(
                "server.key_policies entries need a nonempty models or blocked list, free_only, or traffic_class",
            ));
        }
        if models
            .iter()
            .chain(blocked.iter())
            .any(|pattern| pattern.is_empty())
        {
            return Err(invalid("server.key_policies patterns must be nonempty"));
        }
        if policies[index]
            .replace(KeyPolicy {
                models: models.into(),
                blocked: blocked.into(),
                free_only,
                billed_allow: billed_allow.into(),
                owned_subscription,
                traffic_class: entry.traffic_class,
            })
            .is_some()
        {
            return Err(invalid("server.key_policies must not repeat a key"));
        }
    }
    Ok(policies.into_boxed_slice())
}

/// Resolve `[[server.char_filters]]` entries. A `key` must be one configured
/// client key; a name must be a nonempty string of at most
/// [`CHAR_FILTER_NAME_MAX_CHARS`] characters. A name whose first character
/// the filter would not remove is accepted and simply never consulted.
fn resolve_char_filters(
    raw: Vec<RawCharFilter>,
    client_keys: &[Arc<str>],
) -> Result<Box<[CharFilterRule]>, ConfigError> {
    let mut rules = Vec::with_capacity(raw.len());
    for entry in raw {
        let models_present = entry.models.is_some();
        let models = entry.models.unwrap_or_default();
        if models.iter().any(|pattern| pattern.is_empty()) {
            return Err(invalid("server.char_filters patterns must be nonempty"));
        }
        let keys = match entry.key {
            Some(reference) => {
                let resolved = resolve_secret(&reference)?;
                let Some(index) = client_keys
                    .iter()
                    .position(|key| key.as_ref() == resolved.as_ref())
                else {
                    return Err(invalid(
                        "server.char_filters keys must be entries of server.client_keys",
                    ));
                };
                vec![index].into_boxed_slice()
            }
            None => Box::new([]),
        };
        let names = entry.names.unwrap_or_default();
        if names
            .iter()
            .any(|name| name.is_empty() || name.chars().count() > CHAR_FILTER_NAME_MAX_CHARS)
        {
            return Err(invalid(
                "server.char_filters names must be 1 to 8 characters long",
            ));
        }
        if !models_present && keys.is_empty() {
            return Err(invalid(
                "server.char_filters entries need a models list or a key",
            ));
        }
        rules.push(CharFilterRule {
            models: models.into(),
            keys,
            names: names.into(),
        });
    }
    Ok(rules.into_boxed_slice())
}

struct EndUserSettings {
    header: Option<HeaderName>,
    salt: Option<Arc<str>>,
    from_body: bool,
}

fn end_user_settings(server: &RawServer) -> Result<EndUserSettings, ConfigError> {
    let header = match server.end_user_header.as_deref() {
        None => None,
        Some(name) if name.is_empty() || name.trim().is_empty() => {
            return Err(invalid(
                "end_user_header must be a nonempty HTTP header name",
            ));
        }
        Some(name) => Some(end_user_header_name(name)?),
    };
    let salt = match (&header, server.end_user_salt.as_deref()) {
        (None, None) => None,
        (None, Some(_)) => return Err(invalid("end_user_salt requires end_user_header")),
        (Some(_), None | Some("")) => {
            return Err(invalid(
                "end_user_salt is required when end_user_header is set and must be a nonempty env: or file: secret",
            ));
        }
        (Some(_), Some(reference)) => Some(resolve_secret(reference).map_err(|err| {
            invalid(&format!(
                "end_user_salt must be a nonempty env: or file: secret ({err})"
            ))
        })?),
    };
    let from_body = match (header.is_some(), server.end_user_from_body) {
        (false, Some(_)) => return Err(invalid("end_user_from_body requires end_user_header")),
        (false, None) => false,
        (true, None) => true,
        (true, Some(value)) => value,
    };
    Ok(EndUserSettings {
        header,
        salt,
        from_body,
    })
}

fn end_user_header_name(name: &str) -> Result<HeaderName, ConfigError> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| invalid("end_user_header must be a valid HTTP header name"))?;
    if matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
    ) {
        return Err(invalid(
            "end_user_header cannot be a credential, cookie, or hop-by-hop header",
        ));
    }
    Ok(name)
}

fn expiry(deployment: &str, stamp: toml::value::Datetime) -> Result<SystemTime, ConfigError> {
    rfc3339(deployment, "expires_at", stamp)
}

fn boost_until(deployment: &str, stamp: toml::value::Datetime) -> Result<SystemTime, ConfigError> {
    rfc3339(deployment, "priority_boost_until", stamp)
}

fn free_until(deployment: &str, stamp: toml::value::Datetime) -> Result<SystemTime, ConfigError> {
    rfc3339(deployment, "free_until", stamp)
}

/// A free end date and the source that announced it, parsed as one unit
/// because each is meaningless without the other: a date with no source
/// cannot be traced, and a source with no date describes nothing.
fn free_until_pair(
    deployment: &str,
    stamp: Option<toml::value::Datetime>,
    source: Option<String>,
) -> Result<(Option<SystemTime>, Option<Arc<str>>), ConfigError> {
    match (stamp, source) {
        (Some(stamp), Some(source)) if !source.trim().is_empty() => {
            Ok((Some(free_until(deployment, stamp)?), Some(source.into())))
        }
        (Some(_), Some(_)) => Err(invalid(&format!(
            "deployment {deployment} free_until_source must be nonempty"
        ))),
        (Some(_), None) => Err(invalid(&format!(
            "deployment {deployment} free_until requires free_until_source"
        ))),
        (None, Some(_)) => Err(invalid(&format!(
            "deployment {deployment} free_until_source requires free_until"
        ))),
        (None, None) => Ok((None, None)),
    }
}

/// Fixed quota windows must meter a positive amount over a positive span; a
/// zero span would divide by zero in the engine and a zero cap only ever
/// parks the leg, both operator errors rather than real limits.
fn invalid_fixed_windows(quota: &QuotaSpec) -> bool {
    quota
        .fixed
        .iter()
        .any(|window| window.max == 0 || window.span_secs == 0)
}

/// Hosts whose own model ids mark free capacity with a name suffix: an
/// OpenRouter-style `:free` variant, or a leaf ending in `-free`. Each row is
/// the provider's documented marker (`llmux-import`'s free-conditions table
/// asserts free on the same suffix for OpenRouter; Kenari and 100milionseek
/// were confirmed by the 2026-12-04 production scan). A `:free` on any other
/// host is an unreviewed name and says nothing about billing, so it is not
/// judged here.
const FREE_MARKED_HOSTS: &[&str] = &["openrouter.ai", "api.kenari.dev", "100milionseek.com"];

/// Whether a leg's upstream model id carries its provider's free marker on a
/// host where that marker is known to mean free. A leg named this way is free
/// capacity by the provider's definition, so registering it as
/// `billing = "billed"` silently drops it from free-only routing; the
/// 2026-12-04 production scan found five such legs. A billed leg on a
/// free-marked name is a config error: the leg must say `billing = "free"`
/// or the name must drop the marker.
fn free_marked(base_url: &str, upstream_model: &str) -> bool {
    let leaf = upstream_model.rsplit('/').next().unwrap_or(upstream_model);
    if !(leaf.ends_with(":free") || (leaf.ends_with("-free") && leaf.len() > "-free".len())) {
        return false;
    }
    // The loader sees the URL as written; `http::Uri` is built after parse.
    let host = base_url
        .rsplit("://")
        .next()
        .unwrap_or(base_url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    FREE_MARKED_HOSTS.contains(&host)
}

/// Refuses a `usd_cents` quota window without a price, or a price on a
/// window that does not meter spend: the ledger cannot turn tokens into
/// cents without one and would count nothing.
fn unpriced_spend_window(quota: &QuotaSpec) -> bool {
    quota.fixed.iter().any(|window| match window.unit {
        FixedUnit::UsdCents => window.price.is_none(),
        _ => window.price.is_some(),
    })
}

fn rfc3339(
    deployment: &str,
    field: &str,
    stamp: toml::value::Datetime,
) -> Result<SystemTime, ConfigError> {
    let text = stamp.to_string();
    let parsed = time::OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
        .map_err(|_| {
            invalid(&format!(
                "deployment {deployment} {field} must be an RFC 3339 timestamp"
            ))
        })?;
    let seconds: u64 = parsed
        .unix_timestamp()
        .try_into()
        .map_err(|_| invalid(&format!("deployment {deployment} {field} is out of range")))?;
    Ok(SystemTime::UNIX_EPOCH + Duration::new(seconds, parsed.nanosecond()))
}

fn required_oauth(value: Option<String>, field: &str) -> Result<String, ConfigError> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(&format!("oauth {field} is required and must be nonempty")))
}

fn valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn timeout(ms: u64) -> Result<Duration, ConfigError> {
    if !(1..=MAX_TIMEOUT_MS).contains(&ms) {
        return Err(invalid("timeouts must be 1 through 86400000 milliseconds"));
    }
    Ok(Duration::from_millis(ms))
}

/// Validate the `[[free_catalogs]]` entries into their resolved specs. The
/// hard rules: a catalog URL is never `openrouter.ai` (the one provider
/// whose free-marker shape this gateway never trusts) nor anything but HTTPS
/// or a loopback HTTP endpoint, a credential the entries name must be a
/// declared one, and an `orcarouter_free` entry whose legs would dial its
/// default gateway must name one, because that gateway reads the package
/// anonymously but requires a bearer key for inference. What a catalog entry
/// means for billing is the fetcher's fail-closed decision, not this
/// validation's.
#[allow(clippy::too_many_arguments)]
fn resolve_free_catalogs(
    raw: Vec<RawFreeCatalog>,
    shared_quotas: &HashMap<Arc<str>, QuotaSpec>,
    credit_pools: &HashMap<Arc<str>, CreditPool>,
    api_keys: &HashMap<Arc<str>, ApiKey>,
    oauth: &HashMap<Arc<str>, OAuthCredential>,
    nous: &HashMap<Arc<str>, NousPortalCredential>,
    dahl: &HashMap<Arc<str>, DahlCredential>,
    autoclaw: &HashMap<Arc<str>, AutoClawPortalCredential>,
    acp_agents: &HashMap<Arc<str>, AcpAgentSpec>,
) -> Result<Box<[FreeCatalogSpec]>, ConfigError> {
    let mut ids: HashSet<Arc<str>> = HashSet::new();
    let mut prefixes: HashSet<Arc<str>> = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let id: Arc<str> = entry.id.as_str().into();
        if id.is_empty() || !ids.insert(id.clone()) {
            return Err(invalid("free catalog ids must be nonempty and unique"));
        }
        let kind = match entry.kind.as_str() {
            "opencode_zen" => FreeCatalogKind::OpenCodeZen,
            "kilo" => FreeCatalogKind::Kilo,
            "orcarouter_free" => FreeCatalogKind::OrcaRouterFree,
            other => {
                return Err(invalid(&format!(
                    "free catalog kind {other:?} is not a supported catalog; supported kinds: opencode_zen, kilo, orcarouter_free"
                )))
            }
        };
        let catalog_url = entry
            .catalog_url
            .as_deref()
            .unwrap_or_else(|| kind.default_catalog_url());
        let uri = upstream_uri(catalog_url).map_err(|_| {
            invalid("free catalog catalog_url must be HTTPS (HTTP only for loopback), without credentials, query or fragment")
        })?;
        if is_openrouter_host(uri.host().unwrap_or_default()) {
            return Err(invalid(
                "free catalog catalog_url must not be openrouter.ai: its free-marker shape is never trusted for runtime discovery",
            ));
        }
        let prefix: Arc<str> = entry
            .prefix
            .as_deref()
            .unwrap_or_else(|| kind.default_prefix())
            .into();
        if prefix.is_empty()
            || !prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(invalid(
                "free catalog prefix must be nonempty ASCII alphanumerics, dashes, dots or underscores",
            ));
        }
        if !prefixes.insert(prefix.clone()) {
            return Err(invalid("free catalog prefixes must be unique"));
        }
        let credential: Option<Arc<str>> = entry.credential.as_deref().map(Arc::from);
        if let Some(credential) = &credential {
            let known = api_keys.contains_key(credential)
                || oauth.contains_key(credential)
                || nous.contains_key(credential)
                || dahl.contains_key(credential)
                || autoclaw.contains_key(credential)
                || acp_agents.contains_key(credential);
            if !known {
                return Err(invalid("free catalog references an unknown credential"));
            }
        }
        let base_url = entry
            .base_url
            .as_deref()
            .map(|url| {
                let uri = upstream_uri(url).map_err(|_| {
                    invalid("free catalog base_url must be HTTPS (HTTP only for loopback), without credentials, query or fragment")
                })?;
                // The deployments a catalog generates point here, so the
                // openrouter ban must cover it too, normalized the same way.
                if is_openrouter_host(uri.host().unwrap_or_default()) {
                    return Err(invalid(
                        "free catalog base_url must not be openrouter.ai: its free-marker shape is never trusted for runtime discovery",
                    ));
                }
                Ok(uri.to_string())
            })
            .transpose()?;
        // The public package is read anonymously, but inference on the
        // default OrcaRouter gateway always needs a bearer key. An
        // anonymous catalog aimed there would register lanes buyers can see
        // and never call, so it is refused at load time. An operator-run
        // gateway override keeps its own auth policy.
        if kind == FreeCatalogKind::OrcaRouterFree && credential.is_none() {
            let gateway = base_url.as_deref().or_else(|| kind.default_base_url());
            if gateway.is_some_and(targets_orcarouter_default_gateway) {
                return Err(invalid(
                    "free catalog kind orcarouter_free needs a credential: its public package is anonymous to read, but inference on the default api.orcarouter.ai gateway requires a bearer key",
                ));
            }
        }
        if let Some(group) = &entry.shared_quota {
            if !shared_quotas.contains_key(group.as_str())
                && !credit_pools.contains_key(group.as_str())
            {
                return Err(invalid(
                    "free catalog references an unknown shared_quota; the discovered legs would fail every reload once registered",
                ));
            }
        }
        let poll_secs = entry.poll_interval_secs.unwrap_or(3600);
        if poll_secs == 0 {
            return Err(invalid("free catalog poll_interval_secs must be positive"));
        }
        out.push(FreeCatalogSpec {
            id,
            kind,
            catalog_url: catalog_url.to_owned(),
            prefix,
            provider: ProviderKind(
                entry
                    .provider
                    .as_deref()
                    .unwrap_or_else(|| kind.default_provider())
                    .into(),
            ),
            base_url,
            credential,
            shared_quota: entry.shared_quota.as_deref().map(Arc::from),
            priority: entry.priority.unwrap_or(0),
            timeout_ms: entry.timeout_ms,
            poll_interval: Duration::from_secs(poll_secs),
        });
    }
    Ok(out.into_boxed_slice())
}

/// The endpoint a deployment that omits `base_url` routes to.
fn default_base_url(provider: &ProviderKind) -> Option<&'static str> {
    match provider.0.as_ref() {
        provider::OPENAI_RESPONSES => Some("https://api.openai.com/v1"),
        provider::OPENCODE => Some(provider::OPENCODE_BASE_URL),
        provider::DEVIN_ACP => Some(provider::DEVIN_ACP_BASE_URL),
        provider::ACP_AGENT => Some(provider::ACP_AGENT_BASE_URL),
        provider::AWS_QUICK => Some(provider::AWS_QUICK_BASE_URL),
        _ => None,
    }
}

/// `openrouter.ai` or any subdomain of it, case- and trailing-dot-normalized:
/// the DNS names `WWW.OPENROUTER.AI` and `openrouter.ai.` are the same host.
fn is_openrouter_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

fn upstream_uri(value: &str) -> Result<Uri, ConfigError> {
    if let Ok(uri) = value.parse::<Uri>() {
        if let (Some(authority), Some(_)) = (uri.authority(), uri.scheme_str()) {
            if llmux_types::is_https_or_loopback_http(&uri)
                && !authority.as_str().contains('@')
                && uri.query().is_none()
                && !value.contains('#')
            {
                return Ok(uri);
            }
        }
    }
    Err(invalid("base_url must be HTTPS (HTTP is allowed only for loopback) with no credentials, query or fragment"))
}

/// The default OrcaRouter inference gateway. Its free package is anonymous
/// to read, but every inference call on this host needs a bearer key.
const ORCAROUTER_GATEWAY_HOST: &str = "api.orcarouter.ai";

fn targets_orcarouter_default_gateway(url: &str) -> bool {
    let Ok(uri) = upstream_uri(url) else {
        return false;
    };
    uri.scheme_str() == Some("https")
        && matches!(uri.port_u16(), None | Some(443))
        && uri.host().is_some_and(|host| {
            // A trailing dot names the same DNS host, as `is_openrouter_host`
            // treats it, so it must not slip past the credential check.
            host.trim_end_matches('.')
                .eq_ignore_ascii_case(ORCAROUTER_GATEWAY_HOST)
        })
}

/// Morph upstream ids the Ultra plan includes without per-token billing
/// ("No token meter", docs.morphllm.com/ultra-plan). Inclusion is a property
/// of the account's seat, not of the model, so the loader cannot tell a free
/// Ultra leg from a list-price leg on its own; it only enforces that one
/// credential is not split between the two readings of the same supply.
const ULTRA_INCLUDED_UPSTREAM_MODELS: &[&str] =
    &["morph-kimik31", "morph-dsv41flash", "morph-dsv41flash-1017"];

fn ultra_included_model(base_url: &http::Uri, upstream_model: &str) -> bool {
    let host = base_url.host().unwrap_or_default();
    host.eq_ignore_ascii_case("api.morphllm.com")
        && ULTRA_INCLUDED_UPSTREAM_MODELS.contains(&upstream_model)
}

/// Refuses a credential whose Morph Ultra-included legs disagree on billing:
/// once one of them is declared `free`, a sibling marked `billed` is the
/// mislabel that hides free supply from free-only traffic. A credential that
/// marks every included leg `billed` (a non-Ultra seat paying list price) is
/// left alone, and so are anonymous legs that share no credential.
fn consistent_free_billing(deployments: &[Deployment]) -> Result<(), ConfigError> {
    let included = |dep: &&Deployment| {
        !dep.credential.is_empty() && ultra_included_model(&dep.base_url, &dep.upstream_model)
    };
    let mut declared_free: HashMap<&str, &Deployment> = HashMap::new();
    for dep in deployments
        .iter()
        .filter(included)
        .filter(|dep| dep.billing == Billing::Free)
    {
        declared_free.entry(dep.credential.as_ref()).or_insert(dep);
    }
    for dep in deployments
        .iter()
        .filter(included)
        .filter(|dep| dep.billing.spends_money())
    {
        if let Some(free) = declared_free.get(dep.credential.as_ref()) {
            return Err(invalid(&format!(
                "deployment {} marks Morph Ultra-included supply ({}) as billed while {} on credential {} marks {} as free; one credential must read the same supply one way",
                dep.id, dep.upstream_model, free.id, dep.credential, free.upstream_model
            )));
        }
    }
    Ok(())
}

/// The free legs whose allowance the config does not state: no token cap,
/// no priced spend cap, no budgeted credit pool, or an expiry already
/// passed. Free-only traffic ranks them below free legs with a stated
/// allowance; the list is the operator's cue to add the cap or drop the
/// `free` mark. Nothing is changed or refused.
fn unknown_free_allowance(config: &RuntimeConfig) -> Box<[Arc<str>]> {
    let now = SystemTime::now();
    config
        .deployments
        .iter()
        .filter(|dep| dep.billing == Billing::Free)
        .filter(|dep| !is_restricted_opencode_free_route(&dep.provider, dep.billing, &dep.base_url))
        .filter(|dep| !config.free_allowance_stated(dep, now))
        .map(|dep| dep.id.clone())
        .collect()
}

fn deployment_headers(
    raw: HashMap<String, String>,
    anonymous: bool,
    provider: &str,
    base_url: &http::Uri,
) -> Result<http::HeaderMap, ConfigError> {
    let mut headers = http::HeaderMap::new();
    for (name, reference) in raw {
        let value = if reference.starts_with("env:") || reference.starts_with("file:") {
            resolve_reference(&reference)?
        } else {
            reference
        };
        let (name, header_value) = validate_deployment_header(&name, &value, anonymous, provider)?;
        if let Some(message) =
            gemini_supply::browser_session_header_error(provider, base_url, &name, &value)
        {
            return Err(invalid(message));
        }
        if headers.insert(name, header_value).is_some() {
            return Err(invalid("duplicate deployment header"));
        }
    }
    Ok(headers)
}

pub fn validate_deployment_header(
    name: &str,
    value: &str,
    anonymous: bool,
    provider: &str,
) -> Result<(http::HeaderName, http::HeaderValue), ConfigError> {
    let name = http::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| invalid("invalid deployment header name"))?;
    if matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "proxy-connection"
            | "http2-settings"
    ) || (!anonymous
        && (name == http::header::AUTHORIZATION
            || (provider == provider::ANTHROPIC && name == provider::ANTHROPIC_KEY_HEADER)
            || ((provider == provider::DEEPAI || provider == provider::DEEPAI_CODE)
                && name == provider::DEEPAI_KEY_HEADER)
            || (provider == provider::AUTOCLAW && name == "x-authorization")))
    {
        return Err(invalid("forbidden deployment header"));
    }
    let mut value = http::HeaderValue::from_str(value)
        .map_err(|_| invalid("invalid deployment header value"))?;
    value.set_sensitive(true);
    Ok((name, value))
}

/// The Gemini-context header refusal the runtime loader applies, exposed so an
/// importer can skip that connection instead of emitting a config the loader
/// refuses wholesale.
pub fn deployment_header_refusal(
    provider: &str,
    base_url: &str,
    name: &str,
    value: &str,
) -> Option<&'static str> {
    let base_url: Uri = base_url.parse().ok()?;
    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    gemini_supply::browser_session_header_error(provider, &base_url, &name, value)
}

/// The upstream target the current host rules refuse, exposed so regeneration
/// can drop a history leg instead of failing the whole run.
pub fn deployment_target_refusal(provider: &str, base_url: &str) -> Option<&'static str> {
    let base_url: Uri = base_url.parse().ok()?;
    gemini_supply::target_error(provider, &base_url)
}

fn resolve_secret(reference: &str) -> Result<Arc<str>, ConfigError> {
    let value = resolve_reference(reference)?;
    let val = value.as_str();
    if val.is_empty() || !val.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(invalid(
            "secrets must be nonempty, printable ASCII without whitespace",
        ));
    }
    Ok(Arc::from(val))
}

fn resolve_reference(reference: &str) -> Result<String, ConfigError> {
    let value = if let Some(name) = reference
        .strip_prefix("env:")
        .filter(|name| !name.is_empty())
    {
        std::env::var(name)
            .map_err(|_| invalid("could not read a secret from its environment reference"))?
    } else if let Some(path) = reference
        .strip_prefix("file:")
        .filter(|path| !path.is_empty())
    {
        fs::read_to_string(path)
            .map_err(|_| invalid("could not read a secret from its file reference"))?
    } else {
        return Err(invalid(
            "secrets must be env: or file: references, not literal values",
        ));
    };
    let val = value.trim_end_matches(['\r', '\n']);
    Ok(val.to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn inventory_accepts_credit_pool_bindings_like_the_runtime_loader() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let input = r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "opendesign"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[credit_pools]]
name = "coding"
reserve_micros_per_request = 1000
budget_micros = 1000000
reset_at = 2099-01-01T00:00:00Z
valid_until = 2099-01-01T00:00:00Z

[[models]]
name = "claude-sonnet-5.5"
[[models.deployments]]
id = "sonnet-coding"
credential = "opendesign"
base_url = "https://upstream.invalid/v1"
upstream_model = "claude-sonnet-5.5"
shared_quota = "coding"
priority = 0
"#;
        RuntimeConfig::parse(input).expect("the runtime loader accepts credit pools");
        ConfigInventory::parse(input)
            .expect("the inventory must accept a config the runtime loader accepts");
    }

    #[test]
    fn inventory_still_rejects_an_unknown_shared_quota_name() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let input = r#"
[[credentials]]
id = "opendesign"
kind = "api_key"
provider = "openai_compat"
key = "synthetic-opendesign-key"

[[models]]
name = "claude-sonnet-5.5"
[[models.deployments]]
id = "sonnet-coding"
credential = "opendesign"
base_url = "https://upstream.invalid/v1"
upstream_model = "claude-sonnet-5.5"
shared_quota = "nowhere"
priority = 0
"#;
        assert!(ConfigInventory::parse(input).is_err());
    }
    #[test]
    fn structural_free_leg_ignores_billed_fallback_disabled_and_expired_legs() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let leg = |name: &str, extra: &str| {
            format!(
                r#"
[[models]]
name = "{name}"
[[models.deployments]]
id = "{name}-leg"
auth = "none"
provider = "openai_compat"
base_url = "http://127.0.0.1:1/v1"
upstream_model = "up"
{extra}
"#
            )
        };
        let text = [
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "off"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"
disabled = true
[[models]]
name = "off-cred"
[[models.deployments]]
id = "off-leg"
credential = "off"
base_url = "http://127.0.0.1:1/v1"
upstream_model = "up"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }
"#
            .to_owned(),
            // Every free leg states an allowance: the ledger only lets a free
            // leg with a stated cap count as free capacity, and this test is
            // about billing, fallback, expiry and disabled credentials.
            leg("free", "billing = \"free\"\n{CAP}").replace(
                "name = \"free\"",
                "name = \"free\"\naliases = [\"free-alias\"]",
            ),
            leg("billed", "billing = \"billed\""),
            leg("unmarked", ""),
            leg("fallback-free", "billing = \"free\"\n{CAP}\nfallback = true"),
            leg(
                "dated",
                "billing = \"free\"\n{CAP}\nexpires_at = 2030-01-01T00:00:00Z",
            ),
            leg("*", "billing = \"free\"\n{CAP}")
                .replace("upstream_model = \"up\"", "upstream_model = \"*\"")
                .replace("id = \"*-leg\"", "id = \"catch-all\""),
        ]
        .concat()
        .replace("{CAP}", "quota = { fixed = [ { unit = \"tokens\", max = 100000000, span_secs = 86400, anchor = \"2026-12-01T00:00:00Z\" } ] }");
        let config = RuntimeConfig::parse(&text).unwrap();
        let before = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let after = SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        for (name, expected) in [
            ("free", true),
            ("free-alias", true),
            ("billed", false),
            ("unmarked", false),      // a missing billing marker is billed
            ("fallback-free", false), // a free fallback leg is not own capacity
            ("off-cred", false),      // credential starts disabled
            ("dated", true),
            ("*", false), // the catch-all is never free capacity
            ("unknown", false),
        ] {
            assert_eq!(
                config.has_structural_free_leg(name, before, |_| false),
                expected,
                "{name}"
            );
        }
        assert!(
            !config.has_structural_free_leg("dated", after, |_| false),
            "expired"
        );
        // An override re-enabling a config-disabled credential counts.
        assert!(config.has_structural_free_leg("off-cred", before, |id| id == "off"));
    }

    #[test]
    fn structural_offered_leg_counts_owned_legs_only_when_opted_in() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let text = r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "sub"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[subscription_guards]]
credential = "sub"
concurrent = 1
rpm = 2
rph = 3
rpd = 4

[[models]]
name = "owned-only"
[[models.deployments]]
id = "sub-leg"
credential = "sub"
base_url = "http://127.0.0.1:1/v1"
upstream_model = "up"
billing = "owned_subscription"

[[models]]
name = "billed-only"
[[models.deployments]]
id = "billed-leg"
auth = "none"
provider = "openai_compat"
base_url = "http://127.0.0.1:1/v1"
upstream_model = "up"
billing = "billed"
"#;
        let config = RuntimeConfig::parse(text).unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        // An owned leg is not free capacity...
        assert!(!config.has_structural_offered_leg("owned-only", now, |_| false, false));
        // ...but it is offered once the request opted into the subscription.
        assert!(config.has_structural_offered_leg("owned-only", now, |_| false, true));
        // The opt-in never makes billed capacity free.
        assert!(!config.has_structural_offered_leg("billed-only", now, |_| false, true));
        assert!(!config.has_structural_offered_leg("unknown", now, |_| false, true));
    }

    use super::*;

    #[test]
    fn deployment_headers_resolve_and_reject_unsafe_values() {
        let base = config(REQUIRED);
        let loaded = RuntimeConfig::parse(&format!(
            "{base}\nheaders = {{ x-test = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\" }}\n"
        ));
        assert!(loaded.is_ok(), "custom headers must load");
        let loaded = loaded.unwrap();
        assert_eq!(loaded.deployments[0].headers["x-test"], "test-secret");
        assert!(loaded.deployments[0].headers["x-test"].is_sensitive());
        assert!(!format!("{:?}", loaded.deployments[0]).contains("test-secret"));
        assert!(RuntimeConfig::parse(&format!("{base}\nheaders = {{}}\n")).is_ok());
        assert!(
            validate_deployment_header("x-api-key", "value", false, provider::ANTHROPIC).is_err()
        );
        assert!(validate_deployment_header("Api-Key", "value", false, provider::DEEPAI).is_err());
        assert!(
            validate_deployment_header("Api-Key", "value", false, provider::DEEPAI_CODE).is_err()
        );
        assert!(validate_deployment_header(
            "authorization",
            "value",
            true,
            provider::OPENAI_COMPAT
        )
        .is_ok());
        for name in [
            "Host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "TE",
            "Trailer",
            "Upgrade",
            "Proxy-Authorization",
            "Proxy-Connection",
            "HTTP2-Settings",
            "Authorization",
            "bad name",
        ] {
            assert!(
                RuntimeConfig::parse(&format!("{base}\nheaders = {{ \"{name}\" = \"value\" }}\n"))
                    .is_err(),
                "{name}"
            );
        }
        assert!(RuntimeConfig::parse(&format!(
            "{base}\nheaders = {{ x-test = \"bad\\r\\nvalue\" }}\n"
        ))
        .is_err());
        for reference in [
            "env:LLMUX_MISSING_CUSTOM_HEADER_TEST",
            "file:/nonexistent/llmux-header",
        ] {
            let error = RuntimeConfig::parse(&format!(
                "{base}\nheaders = {{ x-test = \"{reference}\" }}\n"
            ))
            .err()
            .unwrap();
            assert!(!error.to_string().contains(reference));
        }
    }

    #[test]
    fn anonymous_auth_requires_explicit_unambiguous_opt_in() {
        let _ = self::config("");
        let prefix = "[server]\nclient_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n";
        let config = |auth: &str| {
            format!("{prefix}\n[[models]]\nname = \"test\"\n[[models.deployments]]\nid = \"anonymous\"\nbase_url = \"https://example.com/v1\"\nupstream_model = \"test\"\n{auth}\n")
        };
        assert!(super::RuntimeConfig::parse(&config(
            "auth = \"none\"\nprovider = \"openai_compat\""
        ))
        .is_ok());
        assert!(
            super::RuntimeConfig::parse(&config("auth = \"none\"\nprovider = \"opencode\""))
                .is_ok()
        );
        let without_base = config("auth = \"none\"\nprovider = \"opencode\"")
            .replace("base_url = \"https://example.com/v1\"\n", "");
        let opencode = super::RuntimeConfig::parse(&without_base).unwrap();
        assert_eq!(
            opencode.deployments[0].base_url.to_string(),
            provider::OPENCODE_BASE_URL
        );
        for auth in [
            "",
            "provider = \"openai_compat\"",
            "auth = \"none\"",
            "auth = \"none\"\nprovider = \"anthropic\"",
            "auth = \"typo\"\nprovider = \"openai_compat\"",
            "auth = \"none\"\nprovider = \"openai_compat\"\ncredential = \"missing\"",
            "credential = \"missing\"",
        ] {
            assert!(
                super::RuntimeConfig::parse(&config(auth)).is_err(),
                "{auth}"
            );
        }
    }

    #[test]
    fn shipped_examples_keep_the_free_offers_out_of_the_quickstart() {
        for (name, value) in [
            ("LLMUX_CLIENT_KEY", "example-client-key"),
            ("GROQ_API_KEY", "example-groq-key"),
            ("TOGETHER_API_KEY", "example-together-key"),
            ("ANTHROPIC_API_KEY", "example-anthropic-key"),
        ] {
            std::env::set_var(name, value);
        }
        let quickstart = RuntimeConfig::parse(include_str!("../../../examples/llmux.example.toml"))
            .expect("the quickstart example must load without the free-tier provider keys");
        assert!(
            quickstart
                .deployments
                .iter()
                .all(|deployment| deployment.expires_at.is_none()),
            "the quickstart example must not carry the opt-in free offers"
        );

        for (name, value) in [
            ("EXPLABS_API_KEY", "example-explabs-key"),
            ("PACKET_API_KEY", "example-packet-key"),
            ("NVIDIA_API_KEY", "example-nvidia-key"),
            ("OPENCODE_ZEN_API_KEY", "unused-legacy-example-key"),
            ("FREEMODEL_API_KEY", "example-freemodel-key"),
            ("MORPH_API_KEY", "example-morph-key"),
            ("CLOUDFLARE_API_TOKEN", "example-cloudflare-token"),
        ] {
            std::env::set_var(name, value);
        }
        let example = include_str!("../../../examples/llmux.free-providers.example.toml");
        let parsed =
            RuntimeConfig::parse(example).expect("the shipped free-provider example must load");
        assert!(
            parsed
                .deployments
                .iter()
                .all(|deployment| deployment.base_url.host() != Some("openrouter.ai")),
            "the shipped free-provider example must not route through OpenRouter"
        );
        assert!(
            parsed
                .free_catalogs
                .iter()
                .all(|spec| { spec.kind != super::FreeCatalogKind::OpenCodeZen }),
            "the shipped example must not request restricted OpenCode free discovery"
        );
        assert!(
            parsed.deployments.iter().all(|dep| {
                dep.billing != Billing::Free || dep.provider.0.as_ref() != provider::OPENCODE
            }),
            "the shipped example must not advertise OpenCode chat as free"
        );
        assert!(
            parsed.deployments.iter().all(|dep| {
                dep.billing != Billing::Free || dep.base_url.host() != Some("opencode.ai")
            }),
            "the shipped example must not route free traffic to OpenCode through another adapter"
        );
        // FreeCode2API is excluded from free routing (docs/free-providers.md,
        // 2026-12-27), so the free sample must not carry its lanes back in.
        assert!(
            parsed
                .deployments
                .iter()
                .all(|dep| dep.provider.0.as_ref() != provider::FREECODE),
            "the free sample must not carry the FreeCode2API lanes"
        );
        assert!(
            parsed.deployments.iter().all(|dep| {
                dep.billing != Billing::Free
                    || dep.base_url.host() != Some("integrate.api.nvidia.com")
            }),
            "NVIDIA hosted trial endpoints are not general production-free routes"
        );
        for host in [
            "freemodel.in",
            "api.experientiallabs.ai",
            "api.cloudflare.com",
            "ai-gateway.kilo.ai",
            "api.morphllm.com",
        ] {
            assert!(
                parsed.deployments.iter().any(|dep| {
                    dep.billing == Billing::Free && dep.base_url.host() == Some(host)
                }),
                "eligible free provider {host} must remain in the sample"
            );
        }
        // Structure and generic rules only. Temporary offers rotate, so this
        // permanent check must not pin deployment IDs, expiry dates, or exact
        // route counts; aliases and multiple legs are covered by the synthetic
        // test below. Provider eligibility terms belong in the dated audit,
        // not in a model-name or route-count assertion.
        for dep in parsed.deployments.iter() {
            if dep.billing != Billing::Free {
                continue;
            }
            let family = dep
                .shared_quota
                .as_deref()
                .unwrap_or_else(|| panic!("{} must name a shared quota family", dep.id));
            assert!(
                parsed.shared_quotas.contains_key(family),
                "{} references undefined shared quota {family}",
                dep.id
            );
            assert_ne!(dep.base_url.host(), Some("openrouter.ai"), "{}", dep.id);
        }
        // Morph Ultra: three free legs on one plan allowance. The USD guard
        // reads the account's `ultraDailyAllowance`; the abliterated model
        // is metered and must not appear as a free leg.
        let ultra = &parsed.budget_guards[0];
        assert_eq!(ultra.id.as_ref(), "morph-ultra-allowance");
        assert_eq!(ultra.usage_format, UsageFormat::MorphUltraAllowance);
        assert_eq!(ultra.credential.as_ref(), "morph-ultra-key");
        assert_eq!(ultra.internal_budget_usd, 10.0);
        assert!(ultra.prices.is_empty() && ultra.external_models.is_empty());
        assert!(
            parsed.shared_quotas.contains_key("morph-ultra-free"),
            "the three legs share one client-side rpm family"
        );
        assert!(
            parsed
                .deployments
                .iter()
                .all(|dep| !dep.id.contains("abliterated")),
            "a metered Morph model is never a free leg"
        );
        let (kind, catalog_url, shared_quota) = (
            super::FreeCatalogKind::Kilo,
            "https://ai-gateway.kilo.ai/api/v1/models",
            "kilo-anonymous",
        );
        let spec = parsed
            .free_catalogs
            .iter()
            .find(|spec| spec.kind == kind)
            .expect("runtime free-catalog source");
        assert_eq!(spec.catalog_url, catalog_url);
        assert_eq!(spec.shared_quota.as_deref(), Some(shared_quota));
        assert_eq!(
            parsed.credential_quotas["freemodel-key"].concurrent,
            Some(3)
        );
        assert_eq!(parsed.shared_quotas["freemodel-free"].rpm, Some(30));
        assert_eq!(parsed.shared_quotas["freemodel-free"].tpm, Some(400_000));
        assert_eq!(
            parsed.shared_quotas["freemodel-free"].fixed[0].max,
            1_000_000
        );
        // Kilo anonymous: 200 requests/hour/IP [K2]; rpm=3 admits at most
        // 180/hour — the closest bound that never exceeds the real cap.
        assert_eq!(parsed.shared_quotas["kilo-anonymous"].rpm, Some(3));
        // Cloudflare free allocation: 10,000 neurons/day resetting 00:00 UTC
        // [CF1]. The most expensive configured lane charges ~0.291 neurons
        // per output token (qwen3.8-27b), so 30,000 tokens/day can never
        // exceed the neuron allowance under any input/output mix.
        let cf = &parsed.shared_quotas["cloudflare-free"];
        assert_eq!(cf.fixed[0].max, 30_000);
        assert_eq!(cf.fixed[0].span_secs, 86_400);
    }

    #[test]
    fn a_freecode_deployment_is_rejected_for_every_free_gated_billing_class() {
        std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
        let text = |billing: &str| {
            format!(
                r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "freecode-key"
kind = "api_key"
provider = "freecode"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[models]]
name = "freecode-deepseek"
[[models.deployments]]
id = "freecode-leg"
credential = "freecode-key"
base_url = "http://127.0.0.1:10088/v1"
upstream_model = "free"
billing = "{billing}"
"#
            )
        };
        for billing in [
            Billing::Billed,
            Billing::Free,
            Billing::Included,
            Billing::OwnedSubscription,
        ] {
            let name = match billing {
                Billing::Billed => "billed",
                Billing::Free => "free",
                Billing::Included => "included",
                Billing::OwnedSubscription => "owned_subscription",
            };
            // The guard must name the same classes the free-only gate can
            // route: this assertion breaks when a class is added to the gate.
            let gate_accepts = llmux_types::free_only_eligible(billing, false, true);
            assert_eq!(gate_accepts, billing.eligible(true, true), "{name}");
            let loaded = RuntimeConfig::parse(&text(name));
            if gate_accepts {
                let error = loaded.err().unwrap_or_else(|| {
                    panic!("a freecode deployment with billing = \"{name}\" must be rejected as free supply")
                });
                assert!(
                    error
                        .to_string()
                        .contains("docs/free-providers.md excludes from free routing"),
                    "{error}"
                );
            } else {
                loaded.expect("a billed freecode deployment must load");
            }
        }
        // The guard is scoped to freecode: another provider keeps these classes.
        let control =
            text("included").replace(r#"provider = "freecode""#, r#"provider = "openai_compat""#);
        RuntimeConfig::parse(&control).expect("the guard applies to freecode only");
    }

    #[test]
    fn synthetic_alias_and_multiple_legs_share_one_free_quota() {
        std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
        let text = r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "free-key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[shared_quotas]]
name = "shared-family"
rpm = 3
tpm = 400000

[[models]]
name = "canonical-model"
aliases = ["legacy-name", "other-alias"]

[[models.deployments]]
id = "leg-a"
credential = "free-key"
base_url = "https://example.invalid/v1"
upstream_model = "up-a"
billing = "free"
shared_quota = "shared-family"

[[models.deployments]]
id = "leg-b"
credential = "free-key"
base_url = "https://example.invalid/v1"
upstream_model = "up-b"
billing = "free"
shared_quota = "shared-family"
"#;
        let parsed = RuntimeConfig::parse(text).expect("fixed synthetic alias config must load");
        let canonical = parsed.model_names["canonical-model"];
        for alias in ["canonical-model", "legacy-name", "other-alias"] {
            assert_eq!(parsed.model_names[alias], canonical, "{alias}");
        }
        let model = &parsed.models[canonical];
        assert_eq!(model.deployments.len(), 2, "both legs serve the alias");
        for leg in model.deployments.iter() {
            let dep = &parsed.deployments[leg.0 as usize];
            assert_eq!(dep.billing, Billing::Free, "{}", dep.id);
            assert_eq!(dep.shared_quota.as_deref(), Some("shared-family"));
        }
        assert_eq!(parsed.shared_quotas["shared-family"].rpm, Some(3));
    }

    #[test]
    fn priority_boost_parses_and_requires_a_deadline() {
        let base = config(REQUIRED);
        let parsed = RuntimeConfig::parse(&base.replace(
            "upstream_model = \"upstream\"",
            "priority_boost = -1\npriority_boost_until = 2030-01-01T00:00:00Z\nupstream_model = \"upstream\"",
        ))
        .expect("boost with deadline");
        assert_eq!(parsed.deployments[0].priority_boost, Some(-1));
        assert!(parsed.deployments[0].priority_boost_until.is_some());
        // A promotion without its deadline is meaningless; an unparseable
        // deadline is rejected the same way expires_at is.
        for bad in [
            "priority_boost = -1\nupstream_model = \"upstream\"",
            "priority_boost_until = \"soon\"\nupstream_model = \"upstream\"",
        ] {
            assert!(
                RuntimeConfig::parse(&base.replace("upstream_model = \"upstream\"", bad)).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn free_until_and_its_source_are_required_together() {
        let base = config(REQUIRED);
        let with = |fields: &str| {
            RuntimeConfig::parse(&base.replace(
                "upstream_model = \"upstream\"",
                &format!("{fields}\nupstream_model = \"upstream\""),
            ))
        };
        let both =
            with("free_until = 2030-01-01T00:00:00Z\nfree_until_source = \"kilo:expiration_date\"")
                .expect("date and source together");
        assert_eq!(
            both.deployments[0].free_until_source.as_deref(),
            Some("kilo:expiration_date")
        );
        for (fields, why) in [
            (
                "free_until = 2030-01-01T00:00:00Z",
                "a date without a source",
            ),
            (
                "free_until_source = \"kilo:expiration_date\"",
                "a source without a date",
            ),
            (
                "free_until = 2030-01-01T00:00:00Z\nfree_until_source = \" \"",
                "a blank source",
            ),
        ] {
            assert!(with(fields).is_err(), "{why} must be rejected");
        }
    }

    #[test]
    fn free_until_parses_as_metadata_and_bad_timestamps_are_rejected() {
        let base = config(REQUIRED);
        let parsed = RuntimeConfig::parse(&base.replace(
            "upstream_model = \"upstream\"",
            "free_until = 2030-01-01T00:00:00Z\nfree_until_source = \"kilo:expiration_date\"\nupstream_model = \"upstream\"",
        ))
        .expect("RFC 3339 free_until");
        let free_until = parsed.deployments[0].free_until.expect("free_until is set");
        assert_eq!(
            free_until
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_893_456_000
        );
        assert!(
            RuntimeConfig::parse(&base).unwrap().deployments[0]
                .free_until
                .is_none(),
            "an omitted free_until is unknown, never a default date"
        );
        for value in ["\"soon\"", "2030-01-01", "\"2030-01-01 00:00:00\""] {
            assert!(
                RuntimeConfig::parse(&base.replace(
                    "upstream_model = \"upstream\"",
                    &format!(
                        "free_until = {value}\nfree_until_source = \"kilo:expiration_date\"\nupstream_model = \"upstream\""
                    ),
                ))
                .is_err(),
                "accepted free_until = {value}"
            );
        }
    }

    #[test]
    fn deployment_expiry_parses_and_bad_timestamps_are_rejected() {
        let base = config(REQUIRED);
        let parsed = RuntimeConfig::parse(&base.replace(
            "upstream_model = \"upstream\"",
            "expires_at = 2030-01-01T00:00:00Z\nupstream_model = \"upstream\"",
        ))
        .expect("RFC 3339 expiry");
        assert!(parsed.deployments[0].expires_at.is_some());
        let fractional = RuntimeConfig::parse(&base.replace(
            "upstream_model = \"upstream\"",
            "expires_at = 2030-01-01T00:00:00.900Z\nupstream_model = \"upstream\"",
        ))
        .expect("fractional RFC 3339 expiry");
        assert_eq!(
            fractional.deployments[0]
                .expires_at
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .subsec_millis(),
            900
        );
        assert!(RuntimeConfig::parse(&base).unwrap().deployments[0]
            .expires_at
            .is_none());
        for value in ["\"soon\"", "2030-01-01", "\"2030-01-01 00:00:00\""] {
            assert!(
                RuntimeConfig::parse(&base.replace(
                    "upstream_model = \"upstream\"",
                    &format!("expires_at = {value}\nupstream_model = \"upstream\""),
                ))
                .is_err(),
                "accepted expires_at = {value}"
            );
        }
    }

    #[test]
    fn token_and_daily_quotas_are_accepted_and_must_be_positive() {
        let with_quota = |quota: &str| format!("{}quota = {{ {quota} }}\n", config(REQUIRED));
        RuntimeConfig::parse(&with_quota("rpm = 20, rpd = 50, tpm = 30000, tpd = 200000"))
            .expect("token and daily quotas");
        for quota in ["rpd = 0", "tpm = 0", "tpd = 0"] {
            let err = RuntimeConfig::parse(&with_quota(quota)).err().expect(quota);
            assert!(err.to_string().contains("positive"), "{quota}: {err}");
        }
    }

    #[test]
    fn deployment_billing_parses_and_defaults_to_billed() {
        let base = config(REQUIRED);
        let parsed = RuntimeConfig::parse(&base).unwrap();
        assert_eq!(parsed.deployments[0].billing, Billing::Billed);
        let free = RuntimeConfig::parse(
            &base.replace("upstream_model =", "billing = \"free\"\nupstream_model ="),
        )
        .unwrap();
        assert_eq!(free.deployments[0].billing, Billing::Free);
        let included = RuntimeConfig::parse(&base.replace(
            "upstream_model =",
            "billing = \"included\"\nupstream_model =",
        ))
        .unwrap();
        assert_eq!(included.deployments[0].billing, Billing::Included);
        // Included capacity is still the operator's account: it keeps the
        // credential and expiry rules a billed leg follows.
        assert_eq!(
            included.deployments[0].credential,
            parsed.deployments[0].credential
        );
        for invalid in [
            "billing = \"paid\"",
            "billing = \"none\"",
            "billing = \"metered\"",
        ] {
            assert!(RuntimeConfig::parse(
                &base.replace("upstream_model =", &format!("{invalid}\nupstream_model ="))
            )
            .is_err());
        }
    }

    /// A leg whose upstream model carries the provider's own free marker
    /// (`:free`, a `-free` leaf) must not be registered as `billed`: a
    /// free-only request would skip free capacity. The leg ids are the ones
    /// the 2026-12-04 production scan found misclassified.
    #[test]
    fn free_marked_upstream_models_cannot_be_registered_as_billed() {
        // Set the test secret `config()` relies on, so the only failure below
        // is the billing lint and not a missing environment reference.
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let leg = |credential: &str, base_url: &str, upstream: &str| {
            format!(
                r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "{credential}"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[models]]
name = "{upstream}"
[[models.deployments]]
id = "leg-{credential}"
credential = "{credential}"
base_url = "{base_url}"
upstream_model = "{upstream}"
"#
            )
        };
        // Kenari hy4-flash:free and 100milionseek's three deepseek aliases.
        let violations = [
            ("kenari", "https://api.kenari.dev/v1", "hy4-flash:free"),
            (
                "100milionseek",
                "https://100milionseek.com/v1",
                "deepseek-v4.1-flash-free",
            ),
            (
                "100milionseek",
                "https://100milionseek.com/v1",
                "moonshotai/deepseek-v4.1-flash-free",
            ),
            (
                "100milionseek",
                "https://100milionseek.com/v1",
                "deepseek/deepseek-v4.1-flash-free",
            ),
            // OpenRouter's own `:free` variant suffix on a paid model name.
            (
                "openrouter",
                "https://openrouter.ai/api/v1",
                "qwen/qwen3-14b:free",
            ),
        ];
        for (credential, base_url, upstream) in violations {
            let err = RuntimeConfig::parse(&leg(credential, base_url, upstream))
                .err()
                .expect("a free-marked upstream model must not load as billed");
            assert!(
                err.to_string().contains("free-marked upstream model"),
                "{upstream}: {err}"
            );
        }
        // Included and owned-subscription legs do not spend money per
        // request, but a free-marked upstream model is free capacity:
        // only `billing = "free"` may carry the marker.
        for billing in ["included", "owned_subscription"] {
            let marked = leg("kenari", "https://api.kenari.dev/v1", "hy4-flash:free").replace(
                "upstream_model =",
                &format!("billing = \"{billing}\"\nupstream_model ="),
            );
            let err = RuntimeConfig::parse(&marked)
                .err()
                .expect("a free-marked upstream model must not load as included");
            assert!(
                err.to_string().contains("free-marked upstream model"),
                "{billing}: {err}"
            );
        }
        // A `:free` name on a host whose marker is unreviewed (an import
        // fixture's `openrouter.ai.evil.com`) says nothing about billing.
        for (base_url, upstream) in [
            (
                "https://openrouter.ai.evil.com/api/v1",
                "qwen/qwen3-14b:free",
            ),
            (
                "https://not-a-known-host.example/v1",
                "deepseek-v4.1-flash-free",
            ),
        ] {
            assert!(
                RuntimeConfig::parse(&leg("mystery", base_url, upstream)).is_ok(),
                "{base_url} {upstream}: an unreviewed host keeps its billing"
            );
        }
        // Marking the same leg free, or dropping the marker, keeps it loadable.
        let fixed = leg("kenari", "https://kenari.example/v1", "hy4-flash:free")
            .replace("upstream_model =", "billing = \"free\"\nupstream_model =");
        assert!(RuntimeConfig::parse(&fixed).is_ok());
        let plain = leg("kenari", "https://kenari.example/v1", "hy4-flash");
        assert!(RuntimeConfig::parse(&plain).is_ok());
    }

    #[test]
    fn credential_upstream_model_allowlist_is_exact_and_enforced() {
        let base = config(REQUIRED);
        let allowed = base.replace(
            "provider = \"openai_compat\"",
            "provider = \"openai_compat\"\nallowed_upstream_models = [\"upstream\", \"other\"]",
        );
        assert!(RuntimeConfig::parse(&allowed).is_ok());
        assert!(RuntimeConfig::parse(&allowed.replace(
            "upstream_model = \"upstream\"",
            "upstream_model = \"other\"",
        ))
        .is_ok());
        for input in [
            allowed.replace(
                "upstream_model = \"upstream\"",
                "upstream_model = \"outside\"",
            ),
            allowed
                .replace("name = \"model\"", "name = \"*\"")
                .replace("upstream_model = \"upstream\"", "upstream_model = \"*\""),
            allowed.replace(
                "allowed_upstream_models = [\"upstream\", \"other\"]",
                "allowed_upstream_models = []",
            ),
            allowed.replace(
                "allowed_upstream_models = [\"upstream\", \"other\"]",
                "allowed_upstream_models = [\"\"]",
            ),
            allowed.replace(
                "allowed_upstream_models = [\"upstream\", \"other\"]",
                "allowed_upstream_models = [\"upstream\", \"upstream\"]",
            ),
            allowed.replace(
                "allowed_upstream_models = [\"upstream\", \"other\"]",
                "allowed_upstream_models = [\"*\"]",
            ),
        ] {
            let err = RuntimeConfig::parse(&input)
                .err()
                .unwrap_or_else(|| panic!("accepted {input}"));
            assert!(err.to_string().contains("allowed_upstream_models"), "{err}");
        }
    }

    #[test]
    fn removed_routing_and_deployment_knobs_are_rejected() {
        let base = config(REQUIRED);
        for legacy in [
            "[routing]\ndefault_strategy = \"priority\"\n",
            "[routing]\nretry_same_deployment = true\n",
            "[models]\nstrategy = \"priority\"\n[[models]",
            "weight = 2\n",
            "billing = \"free\"\n",
        ] {
            let input = base.replace("[[models]]", &format!("{legacy}[[models]]"));
            assert!(
                RuntimeConfig::parse(&input).is_err(),
                "legacy key still accepted: {legacy}"
            );
        }
    }

    #[test]
    fn credential_quotas_are_shared_limits_that_must_be_positive() {
        let parsed = RuntimeConfig::parse(&config(&format!(
            "{REQUIRED}\nquota = {{ rpm = 20, rpd = 50, concurrent = 3 }}"
        )))
        .expect("credential quota");
        assert_eq!(
            parsed.credential_quotas["oauth"].concurrent,
            Some(3),
            "a credential's concurrency cap parses"
        );
        for quota in ["rpm = 0", "concurrent = 0"] {
            let err = RuntimeConfig::parse(&config(&format!("{REQUIRED}\nquota = {{ {quota} }}")))
                .err()
                .expect(quota);
            assert!(
                err.to_string().contains("credential quota"),
                "{quota}: {err}"
            );
        }
    }

    #[test]
    fn shared_quota_groups_bind_deployments_and_must_be_defined() {
        let base = config(REQUIRED);
        let grouped = format!("[[shared_quotas]]\nname = \"fam\"\nrpm = 20\nrpd = 50\n{base}")
            .replace(
                "upstream_model =",
                "shared_quota = \"fam\"\nupstream_model =",
            );
        let parsed = RuntimeConfig::parse(&grouped).expect("shared quota group");
        assert_eq!(parsed.deployments[0].shared_quota.as_deref(), Some("fam"));
        assert_eq!(parsed.shared_quotas["fam"].rpd, Some(50));

        let dangling = base.replace(
            "upstream_model =",
            "shared_quota = \"nope\"\nupstream_model =",
        );
        let err = RuntimeConfig::parse(&dangling)
            .err()
            .expect("unknown group");
        assert!(err.to_string().contains("shared_quota"), "{err}");

        for quota in ["rpm = 0", "concurrent = 2"] {
            let input = format!("[[shared_quotas]]\nname = \"fam\"\n{quota}\n{base}").replace(
                "upstream_model =",
                "shared_quota = \"fam\"\nupstream_model =",
            );
            assert!(RuntimeConfig::parse(&input).is_err(), "{quota}");
        }
    }

    #[test]
    fn fixed_quota_windows_parse_and_validate() {
        let base = config(REQUIRED);
        let input = base.replace(
            "upstream_model =",
            "quota = { fixed = [ { unit = \"requests\", max = 200, span_secs = 604800, anchor = \"2026-11-17T00:00:00Z\" } ] }\nupstream_model =",
        );
        let parsed = RuntimeConfig::parse(&input).expect("a fixed quota window parses");
        let window = &parsed.deployments[0].quota.fixed[0];
        assert_eq!(window.unit, llmux_types::FixedUnit::Requests);
        assert_eq!(window.max, 200);
        assert_eq!(window.span_secs, 604800);
        let anchor_secs = window
            .anchor
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(anchor_secs, 1_794_873_600, "2026-11-17T00:00:00Z");

        // A shared quota family carries fixed windows too — the account-wide
        // allowance is the primary use case.
        let family = format!(
            "[[shared_quotas]]\nname = \"fam\"\nfixed = [ {{ unit = \"tokens\", max = 1000000, span_secs = 2592000, anchor = \"2026-11-01T00:00:00Z\" }} ]\n{base}"
        )
        .replace(
            "upstream_model =",
            "shared_quota = \"fam\"\nupstream_model =",
        );
        let parsed = RuntimeConfig::parse(&family).expect("shared family fixed window");
        assert_eq!(parsed.shared_quotas["fam"].fixed[0].max, 1_000_000);

        for bad in [
            "unit = \"requests\", max = 0, span_secs = 3600, anchor = \"2026-11-17T00:00:00Z\"",
            "unit = \"requests\", max = 200, span_secs = 0, anchor = \"2026-11-17T00:00:00Z\"",
            "unit = \"requests\", max = 200, span_secs = 3600, anchor = \"not-a-date\"",
        ] {
            let input = base.replace(
                "upstream_model =",
                &format!("quota = {{ fixed = [ {{ {bad} }} ] }}\nupstream_model ="),
            );
            assert!(RuntimeConfig::parse(&input).is_err(), "{bad}");
        }
    }

    fn config(fields: &str) -> String {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
{fields}
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "oauth"
base_url = "https://example.com/v1"
upstream_model = "upstream"
"#
        )
    }

    #[test]
    fn dahl_credential_requires_explicit_budget_and_absolute_state() {
        let dahl = |fields: &str| {
            RuntimeConfig::parse(
                &config(&format!(
                    "fingerprint = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"\n{fields}"
                ))
                .replace("kind = \"oauth\"", "kind = \"dahl\""),
            )
        };
        let loaded =
            dahl("state_file = \"/var/lib/llmux/dahl.json\"\nallocation_tokens = 10").unwrap();
        let credential = &loaded.dahl["oauth"];
        assert_eq!(credential.base_url, "https://inference.dahl.global");
        assert_eq!(credential.allocation_tokens, Some(10));
        assert!(!credential.allocate_entire_pool);
        assert!(
            dahl("state_file = \"/var/lib/llmux/dahl.json\"\nallocate_entire_pool = true")
                .unwrap()
                .dahl["oauth"]
                .allocate_entire_pool
        );
        for (fields, message) in [
            (
                "state_file = \"dahl.json\"\nallocation_tokens = 10",
                "dahl state_file must be an absolute path",
            ),
            (
                "state_file = \"/var/lib/llmux/dahl.json\"\nallocation_tokens = 0",
                "dahl allocation_tokens must be positive",
            ),
            (
                "state_file = \"/var/lib/llmux/dahl.json\"",
                "dahl requires allocation_tokens or allocate_entire_pool = true",
            ),
        ] {
            assert!(
                matches!(dahl(fields), Err(ConfigError::Invalid(error)) if error == message),
                "{fields}"
            );
        }
    }

    const REQUIRED: &str = r#"token_url = "https://example.com/token"
client_id = "client"
refresh_token = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET""#;

    /// The `autoclaw_portal` kind loads by its documented name, resolves the
    /// signing client values from references, and keeps the credential's own
    /// `x-authorization` header out of the deployment's static headers.
    #[test]
    fn autoclaw_portal_credential_loads_and_guards_its_headers() {
        static INIT: std::sync::Once = std::sync::Once::new();
        // nextest runs each test in its own process, so set every variable
        // this config reads here rather than relying on another test.
        INIT.call_once(|| {
            std::env::set_var("LLMUX_CONFIG_AUTOCLAW_TEST_SECRET", "synthetic-app-key");
            std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
        });
        // No tempfile dev-dependency here: a private directory under the
        // system temp dir, removed at the end of the test.
        let dir = std::env::temp_dir().join(format!(
            "llmux-config-test-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state.json");
        AutoClawState {
            api_base_url: "https://autoglm-api.autoglm.ai".into(),
            access_token: "h.e30.s".into(),
            refresh_token: "r".into(),
            device_id: "d".into(),
        }
        .save(&state)
        .unwrap();
        let app_id = dir.join("app-id");
        std::fs::write(&app_id, "synthetic-app-id").unwrap();
        let base = format!(
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "autoclaw"
kind = "autoclaw_portal"
provider = "autoclaw"
state_file = "{}"
app_id = "file:{}"
app_key = "env:LLMUX_CONFIG_AUTOCLAW_TEST_SECRET"
[[models]]
name = "model"
[[models.deployments]]
id = "d"
credential = "autoclaw"
base_url = "https://autoglm-api.autoglm.ai/autoclaw-proxy/proxy/autoclaw"
upstream_model = "upstream"
"#,
            state.display(),
            app_id.display()
        );
        let loaded = RuntimeConfig::parse(&base).unwrap();
        let credential = &loaded.autoclaw["autoclaw"];
        assert_eq!(credential.app_id.as_ref(), "synthetic-app-id");
        assert_eq!(credential.app_key.as_ref(), "synthetic-app-key");
        // The credential type carries no Debug, so the key cannot leak through
        // a log line.
        assert_eq!(credential.refresh_skew, Duration::from_millis(300_000));
        // The token is the credential source's to send, never a static header.
        assert!(RuntimeConfig::parse(&format!(
            "{base}headers = {{ x-authorization = \"Bearer static\" }}\n"
        ))
        .is_err());
        assert!(
            RuntimeConfig::parse(&format!("{base}headers = {{ x-signature = \"public\" }}\n"))
                .is_ok()
        );
        // Signing values must come from a reference, not the config file.
        let literal_id = base.replace(
            &format!("app_id = \"file:{}\"", app_id.display()),
            "app_id = \"literal\"",
        );
        assert!(RuntimeConfig::parse(&literal_id).is_err(), "app_id");
        let literal_key = base.replace(
            "app_key = \"env:LLMUX_CONFIG_AUTOCLAW_TEST_SECRET\"",
            "app_key = \"literal\"",
        );
        assert!(RuntimeConfig::parse(&literal_key).is_err(), "app_key");
        // The state file must exist and be absolute.
        let missing = base.replace(&state.display().to_string(), "/nonexistent/state.json");
        assert!(RuntimeConfig::parse(&missing).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn catch_all_config_validation() {
        let base = config(REQUIRED);
        let wildcard = base
            .replace("name = \"model\"", "name = \"*\"")
            .replace("upstream_model = \"upstream\"", "upstream_model = \"*\"");
        assert!(RuntimeConfig::parse(&wildcard).is_ok());
        assert!(!RuntimeConfig::parse(&base).unwrap().deployments[0].fallback);
        assert!(
            RuntimeConfig::parse(
                &base.replace("upstream_model =", "fallback = true\nupstream_model =")
            )
            .unwrap()
            .deployments[0]
                .fallback
        );
        assert!(RuntimeConfig::parse(&wildcard).unwrap().deployments[0].fallback);
        let excluded = wildcard.replace(
            "name = \"*\"",
            "name = \"*\"\nexclude = [\"codex/*\", \"exact\"]",
        );
        assert!(RuntimeConfig::parse(&excluded).is_ok());
        for input in [
            wildcard.replace("name = \"*\"", "name = \"*\"\naliases = [\"alias\"]"),
            wildcard.replace("name = \"*\"", "name = \"*\"\nallowed_keys = []"),
            wildcard.replace("upstream_model = \"*\"", "upstream_model = \"fixed\""),
            base.replace("upstream_model = \"upstream\"", "upstream_model = \"*\""),
            base.replace("name = \"model\"", "name = \"model\"\nexclude = []"),
            base.replace("name = \"model\"", "name = \"model\"\naliases = [\"*\"]"),
            format!("{wildcard}\n[[models]]\nname = \"*\"\ndeployments = []"),
        ] {
            assert!(RuntimeConfig::parse(&input).is_err(), "accepted {input}");
        }
        for pattern in ["", "a*b", "a**", "*x"] {
            let input = wildcard.replace(
                "name = \"*\"",
                &format!("name = \"*\"\nexclude = [{pattern:?}]"),
            );
            assert!(RuntimeConfig::parse(&input).is_err(), "accepted {pattern}");
        }
    }

    #[test]
    fn shutdown_timeout_validation() {
        let base = config(REQUIRED);
        assert_eq!(
            RuntimeConfig::parse(&base).unwrap().server.shutdown_timeout,
            Duration::from_secs(60)
        );
        for value in [0, 86_400_001] {
            let input = base.replace(
                "[server]",
                &format!("[server]\nshutdown_timeout_ms = {value}"),
            );
            assert!(RuntimeConfig::parse(&input)
                .err()
                .unwrap()
                .to_string()
                .contains("timeouts"));
        }
        assert!(RuntimeConfig::parse(
            &base.replace("[server]", "[server]\nshutdown_timeout_ms = 1234")
        )
        .is_ok());
    }

    #[test]
    fn drain_grace_validation() {
        let base = config(REQUIRED);
        assert_eq!(
            RuntimeConfig::parse(&base).unwrap().server.drain_grace,
            Duration::from_millis(2000)
        );
        for value in [0, 1, 2000, 10_000] {
            let input = base.replace("[server]", &format!("[server]\ndrain_grace_ms = {value}"));
            assert_eq!(
                RuntimeConfig::parse(&input).unwrap().server.drain_grace,
                Duration::from_millis(value)
            );
        }
        let input = base.replace("[server]", "[server]\ndrain_grace_ms = 10001");
        assert!(RuntimeConfig::parse(&input)
            .err()
            .unwrap()
            .to_string()
            .contains("drain_grace_ms"));
    }

    #[test]
    fn cooldown_quota_max_defaults_to_32_days_and_must_cover_max_ms() {
        let parsed = RuntimeConfig::parse(&config(REQUIRED)).unwrap();
        assert_eq!(parsed.cooldown.default, Duration::from_secs(30));
        assert_eq!(parsed.cooldown.max, Duration::from_secs(3_600));
        assert_eq!(parsed.cooldown.quota_max, Duration::from_secs(32 * 86_400));
        let with_quota_max = |quota_max_ms: u64| {
            config(REQUIRED).replace(
                "[[credentials]]",
                &format!("[cooldown]\nquota_max_ms = {quota_max_ms}\n[[credentials]]"),
            )
        };
        assert_eq!(
            RuntimeConfig::parse(&with_quota_max(60 * 86_400_000))
                .unwrap()
                .cooldown
                .quota_max,
            Duration::from_secs(60 * 86_400)
        );
        assert_eq!(
            RuntimeConfig::parse(&with_quota_max(3_600_000))
                .unwrap()
                .cooldown
                .quota_max,
            Duration::from_secs(3_600),
            "quota_max_ms may equal max_ms"
        );
        for invalid in [3_599_999, 0] {
            let err = RuntimeConfig::parse(&with_quota_max(invalid))
                .err()
                .expect("quota_max_ms below max_ms is invalid");
            assert!(err.to_string().contains("cooldown"), "{invalid}: {err}");
        }
    }

    fn error(fields: &str) -> String {
        RuntimeConfig::parse(&config(fields))
            .err()
            .expect("invalid config")
            .to_string()
    }

    #[test]
    fn oauth_defaults_and_options() {
        let parsed = RuntimeConfig::parse(&config(REQUIRED)).unwrap();
        let credential = &parsed.oauth["oauth"];
        assert!(parsed.api_keys.is_empty());
        assert_eq!(credential.token_url, "https://example.com/token");
        assert_eq!(credential.client_id, "client");
        assert_eq!(&*credential.refresh_token, "test-secret");
        assert!(credential.client_secret.is_none());
        assert!(credential.scopes.is_none());
        assert_eq!(credential.refresh_skew, Duration::from_secs(60));
        assert_eq!(credential.request_timeout, Duration::from_secs(30));
        let parsed = RuntimeConfig::parse(&config(&format!("{REQUIRED}\nclient_secret = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"\nscopes = [\"read\", \"write\"]\nrefresh_skew_ms = 0\nrequest_timeout_ms = 1000"))).unwrap();
        let credential = &parsed.oauth["oauth"];
        assert_eq!(credential.client_secret.as_deref(), Some("test-secret"));
        assert_eq!(credential.scopes.as_deref().unwrap(), ["read", "write"]);
        assert_eq!(credential.refresh_skew, Duration::ZERO);
        assert_eq!(credential.request_timeout, Duration::from_secs(1));
    }

    #[test]
    fn oauth_resource_validation() {
        let parsed = RuntimeConfig::parse(&config(REQUIRED)).unwrap();
        assert!(parsed.oauth["oauth"].resource.is_none());
        assert!(parsed.oauth["oauth"].refresh_token_path.is_none());
        let parsed = RuntimeConfig::parse(&config(&format!(
            "{REQUIRED}\nresource = \"https://api.openai.com/v1\""
        )))
        .unwrap();
        assert_eq!(
            parsed.oauth["oauth"].resource.as_deref(),
            Some("https://api.openai.com/v1")
        );
        for resource in [
            "",
            "relative/path",
            "http://api.openai.com/v1",
            "https:///",
            "https://user:secret@example.com/v1",
            "https://example.com/v1#fragment",
        ] {
            assert!(error(&format!("{REQUIRED}\nresource = {resource:?}")).contains("resource"));
        }
    }

    #[test]
    fn oauth_empty_scopes_are_absent() {
        let parsed = RuntimeConfig::parse(&config(&format!("{REQUIRED}\nscopes = []"))).unwrap();
        assert!(parsed.oauth["oauth"].scopes.is_none());
    }

    #[test]
    fn oauth_required_fields_are_clear_and_nonempty() {
        for field in ["token_url", "client_id", "refresh_token"] {
            let fields = REQUIRED
                .lines()
                .filter(|line| !line.starts_with(field))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(error(&fields).contains(&format!("oauth {field} is required")));
            assert!(error(&format!("{fields}\n{field} = \"\""))
                .contains(&format!("oauth {field} is required")));
        }
    }

    #[test]
    fn oauth_rejects_invalid_endpoint_secrets_and_options() {
        for url in [
            "http://example.com/token",
            "not-a-url",
            "https://user:secret@example.com/token",
        ] {
            assert!(error(&REQUIRED.replace("https://example.com/token", url))
                .contains("oauth token_url"));
        }
        assert!(
            error(&REQUIRED.replace("env:LLMUX_CONFIG_OAUTH_TEST_SECRET", "inline-secret"))
                .contains("not literal values")
        );
        assert!(
            error(&format!("{REQUIRED}\nclient_secret = \"inline-secret\""))
                .contains("not literal values")
        );
        assert!(error(&format!("{REQUIRED}\nscopes = [\"\"]")).contains("oauth scopes"));
        assert!(error(&format!("{REQUIRED}\nrequest_timeout_ms = 0")).contains("timeouts"));
        assert!(error(&format!("{REQUIRED}\nrefresh_skew_ms = 86400001"))
            .contains("oauth refresh_skew_ms"));
    }
    fn context_config(model: &str, deployment: &str) -> String {
        config(REQUIRED).replace(
            "[[models]]\nname = \"model\"\n",
            &format!("[[models]]\nname = \"model\"\n{model}\n"),
        ) + &format!(
            "{deployment}\n[[models.deployments]]\nid = \"other\"\ncredential = \"oauth\"\nbase_url = \"https://example.com/v1\"\nupstream_model = \"upstream\"\n"
        )
    }

    #[test]
    fn context_overflow_defaults_to_reject() {
        let parsed = RuntimeConfig::parse(&context_config("", "")).unwrap();
        assert_eq!(parsed.models[0].context_overflow, ContextOverflow::Reject);
        let parsed =
            RuntimeConfig::parse(&context_config(r#"context_overflow = "middle-out""#, ""))
                .unwrap();
        assert_eq!(
            parsed.models[0].context_overflow,
            ContextOverflow::MiddleOut
        );
        assert!(
            RuntimeConfig::parse(&context_config(r#"context_overflow = "truncate""#, "")).is_err()
        );
    }

    #[test]
    fn deployment_max_context_overrides_model_capability() {
        let parsed = RuntimeConfig::parse(&context_config("", "")).unwrap();
        assert!(parsed
            .deployments
            .iter()
            .all(|dep| dep.max_context.is_none()));
        let parsed = RuntimeConfig::parse(&context_config(
            "capabilities = { max_context = 8192 }",
            "max_context = 32768",
        ))
        .unwrap();
        let limits: Vec<_> = parsed
            .deployments
            .iter()
            .map(|dep| dep.max_context)
            .collect();
        assert_eq!(limits, [Some(32768), Some(8192)]);
        for (model, deployment) in [
            ("capabilities = { max_context = 0 }", ""),
            ("", "max_context = 0"),
        ] {
            assert!(RuntimeConfig::parse(&context_config(model, deployment))
                .err()
                .expect("invalid config")
                .to_string()
                .contains("max_context must be positive"));
        }
    }

    #[test]
    fn nonstream_max_output_tokens_parses_and_validates() {
        let parsed = RuntimeConfig::parse(&context_config("", "")).unwrap();
        assert!(parsed
            .deployments
            .iter()
            .all(|dep| dep.nonstream_max_output_tokens.is_none()));
        let parsed =
            RuntimeConfig::parse(&context_config("", "nonstream_max_output_tokens = 65536"))
                .unwrap();
        assert_eq!(
            parsed.deployments[0].nonstream_max_output_tokens,
            Some(65536)
        );
        // No model-capability fallback: the cap is a per-leg upstream limit.
        assert!(parsed.deployments[1].nonstream_max_output_tokens.is_none());
        assert!(
            RuntimeConfig::parse(&context_config("", "nonstream_max_output_tokens = 0"))
                .err()
                .expect("invalid config")
                .to_string()
                .contains("nonstream_max_output_tokens must be positive")
        );
    }

    #[test]
    fn request_log_path_parses_and_defaults_absent() {
        let base = config(REQUIRED);
        let loaded = RuntimeConfig::parse(&base.replace(
            "[server]",
            "[server]\nrequest_log = \"/var/log/llmux/requests.jsonl\"",
        ))
        .unwrap();
        assert_eq!(
            loaded.server.request_log.as_deref(),
            Some(Path::new("/var/log/llmux/requests.jsonl"))
        );
        let loaded = RuntimeConfig::parse(&base).unwrap();
        assert!(loaded.server.request_log.is_none());
    }

    #[test]
    fn strip_request_fields_on_anthropic_accepts_only_sampling_parameters() {
        let base = |provider: &str, fields: &str| {
            std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
            format!(
                r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "key"
kind = "api_key"
provider = "{provider}"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "key"
base_url = "https://example.com/v1"
upstream_model = "upstream"
strip_request_fields = {fields}
"#
            )
        };
        let loaded =
            RuntimeConfig::parse(&base("anthropic", r#"["temperature", "top_p", "top_k"]"#))
                .unwrap();
        assert_eq!(
            loaded.deployments[0].strip_request_fields.as_ref(),
            [
                ChatRequestField::Temperature,
                ChatRequestField::TopP,
                ChatRequestField::TopK
            ]
        );
        assert!(RuntimeConfig::parse(&base("anthropic", r#"["temperature", "seed"]"#)).is_err());
        assert!(RuntimeConfig::parse(&base("xai", r#"["temperature"]"#)).is_err());
        assert!(RuntimeConfig::parse(&base("openai", r#"["seed", "temperature"]"#)).is_ok());
        assert!(RuntimeConfig::parse(&base("deepai_code", r#"["seed", "temperature"]"#)).is_ok());
    }

    #[test]
    fn max_request_bytes_config_is_optional_and_must_be_positive() {
        let base = config(REQUIRED);
        let with = |extra: &str| {
            base.replace(
                "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
                &format!("client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n{extra}\n"),
            )
        };

        let default = RuntimeConfig::parse(&base).unwrap();
        assert_eq!(default.server.max_request_bytes, 32 * 1024 * 1024);
        let custom = RuntimeConfig::parse(&with("max_request_bytes = 192")).unwrap();
        assert_eq!(custom.server.max_request_bytes, 192);
        let err = RuntimeConfig::parse(&with("max_request_bytes = 0"))
            .err()
            .expect("zero max_request_bytes config");
        assert!(
            err.to_string()
                .contains("max_request_bytes must be positive"),
            "{err}"
        );
        assert!(RuntimeConfig::parse(&with("max_request_bytes = -1")).is_err());
        assert!(
            RuntimeConfig::parse(&with("leg_state_poll_interval_secs = 1")).is_ok(),
            "one second is a valid poll interval"
        );
    }

    #[test]
    fn leg_state_poll_defaults_on_and_zero_disables_it() {
        let base = config(REQUIRED);
        let with = |extra: &str| {
            base.replace(
                "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
                &format!("client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n{extra}\n"),
            )
        };

        let default = RuntimeConfig::parse(&base).unwrap();
        assert_eq!(
            default.server.leg_state_poll_interval,
            Some(Duration::from_secs(60)),
            "discovery is part of the shipped deployment, so runtime leg-state polling must not depend on a hand-edited config key"
        );
        let custom = RuntimeConfig::parse(&with("leg_state_poll_interval_secs = 300")).unwrap();
        assert_eq!(
            custom.server.leg_state_poll_interval,
            Some(Duration::from_secs(300))
        );
        let disabled = RuntimeConfig::parse(&with("leg_state_poll_interval_secs = 0")).unwrap();
        assert_eq!(disabled.server.leg_state_poll_interval, None);
    }

    #[test]
    fn request_body_spool_config_defaults_and_rejects_nonpositive_values() {
        let base = config(REQUIRED);
        let with = |extra: &str| {
            base.replace(
                "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
                &format!("client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n{extra}\n"),
            )
        };

        let default = RuntimeConfig::parse(&base).unwrap();
        assert_eq!(default.server.request_body_memory_bytes, 1024 * 1024);
        assert_eq!(
            default.server.request_body_spool_budget_bytes,
            512 * 1024 * 1024
        );
        assert!(!default.server.request_body_spool_dir.as_os_str().is_empty());

        let custom = RuntimeConfig::parse(&with(
            "request_body_memory_bytes = 4096\nrequest_body_spool_dir = \"/tmp/llmux-test-spool\"\nrequest_body_spool_budget_bytes = 8192",
        ))
        .unwrap();
        assert_eq!(custom.server.request_body_memory_bytes, 4096);
        assert_eq!(
            custom.server.request_body_spool_dir,
            PathBuf::from("/tmp/llmux-test-spool")
        );
        assert_eq!(custom.server.request_body_spool_budget_bytes, 8192);

        for (field, message) in [
            (
                "request_body_memory_bytes",
                "request_body_memory_bytes must be positive",
            ),
            (
                "request_body_spool_budget_bytes",
                "request_body_spool_budget_bytes must be positive",
            ),
        ] {
            let err = RuntimeConfig::parse(&with(&format!("{field} = 0")))
                .err()
                .expect("zero spool config");
            assert!(err.to_string().contains(message), "{err}");
            assert!(RuntimeConfig::parse(&with(&format!("{field} = -1"))).is_err());
        }
        assert!(RuntimeConfig::parse(&with("request_body_spool_dir = \"\"")).is_err());
    }

    #[test]
    fn end_user_and_image_policy_config_is_off_by_default_and_rejects_bad_values() {
        std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
        std::env::set_var("LLMUX_END_USER_SALT_TEST", "salt-one");
        std::env::set_var("LLMUX_END_USER_EMPTY_TEST", "");
        let base = r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "key"
kind = "api_key"
provider = "anthropic"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "key"
base_url = "https://example.com/v1"
upstream_model = "upstream"
"#;
        let plain = RuntimeConfig::parse(base).unwrap();
        assert!(plain.server.end_user_header.is_none());
        assert!(plain.server.end_user_salt.is_none());
        assert!(!plain.server.end_user_from_body);
        assert_eq!(plain.server.remote_images, RemoteImages::Allow);
        assert!(plain.server.max_image_bytes.is_none());

        let with = |extra: &str| {
            base.replace(
                "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
                &format!("client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n{extra}\n"),
            )
        };
        let enabled = RuntimeConfig::parse(&with(
            "end_user_header = \"X-Client-User\"\nend_user_salt = \"env:LLMUX_END_USER_SALT_TEST\"\nremote_images = \"reject\"\nmax_image_bytes = 8",
        ))
        .unwrap();
        assert_eq!(
            enabled.server.end_user_header.unwrap().as_str(),
            "x-client-user"
        );
        assert_eq!(enabled.server.end_user_salt.unwrap().as_ref(), "salt-one");
        assert!(enabled.server.end_user_from_body);
        assert_eq!(enabled.server.remote_images, RemoteImages::Reject);
        assert_eq!(enabled.server.max_image_bytes, Some(8));

        let body_off = RuntimeConfig::parse(&with(
            "end_user_header = \"x-client-user\"\nend_user_salt = \"env:LLMUX_END_USER_SALT_TEST\"\nend_user_from_body = false",
        ))
        .unwrap();
        assert!(!body_off.server.end_user_from_body);

        let literal = "super-secret-salt-value";
        let err = RuntimeConfig::parse(&with(&format!(
            "end_user_header = \"x-client-user\"\nend_user_salt = \"{literal}\""
        )))
        .map(|_| ())
        .unwrap_err();
        assert!(!err.to_string().contains(literal));
        for extra in [
            "end_user_header = \"x-client-user\"",
            "end_user_salt = \"env:LLMUX_END_USER_SALT_TEST\"",
            "end_user_from_body = true",
            "end_user_header = \"\"",
            "end_user_header = \"authorization\"\nend_user_salt = \"env:LLMUX_END_USER_SALT_TEST\"",
            "end_user_header = \"x-client-user\"\nend_user_salt = \"env:LLMUX_END_USER_EMPTY_TEST\"",
            "max_image_bytes = 0",
            "remote_images = \"drop\"",
        ] {
            assert!(RuntimeConfig::parse(&with(extra)).is_err(), "{extra}");
        }

        let path = std::env::temp_dir().join(format!(
            "llmux-end-user-salt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "file-salt\n").unwrap();
        let loaded = RuntimeConfig::parse(&with(&format!(
            "end_user_header = \"x-client-user\"\nend_user_salt = \"file:{}\"",
            path.display()
        )))
        .unwrap();
        assert_eq!(loaded.server.end_user_salt.unwrap().as_ref(), "file-salt");
        std::fs::remove_file(path).unwrap();
    }

    fn acp_config(fields: &str) -> String {
        // nextest runs each test in its own process: the env ref must be
        // populated here, not leaked from another test's fixture.
        std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret");
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]
[[credentials]]
id = "agent"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
args = ["--acp"]
env = {{ AGENT_FLAG = "on", AGENT_KEY = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET" }}
home = "/tmp/agent-home"
{fields}
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "agent"
upstream_model = "upstream"
"#
        )
    }

    #[test]
    fn key_policies_parse_align_with_client_keys_and_validate() {
        for (name, value) in [
            ("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"),
            ("LLMUX_CONFIG_CI_TEST_SECRET", "ci-secret"),
            ("LLMUX_CONFIG_OTHER_TEST_SECRET", "other-secret"),
        ] {
            std::env::set_var(name, value);
        }
        let base = |policies: &str| {
            format!(
                r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET", "env:LLMUX_CONFIG_CI_TEST_SECRET"]
{policies}
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "key"
base_url = "https://example.com/v1"
upstream_model = "upstream"
"#
            )
        };
        let policy =
            |key: &str, extra: &str| format!("[[server.key_policies]]\nkey = \"{key}\"\n{extra}");
        let ci = "env:LLMUX_CONFIG_CI_TEST_SECRET";

        // Keys without an entry stay unrestricted; the policy aligns by index.
        let parsed = RuntimeConfig::parse(&base("")).unwrap();
        assert!(parsed.server.key_policies.iter().all(Option::is_none));
        let parsed = RuntimeConfig::parse(&base(&policy(
            ci,
            "models = [\"claude-*\", \"gpt-*\"]\nblocked = [\"zc/*\"]",
        )))
        .unwrap();
        assert!(parsed.server.key_policies[0].is_none());
        let entry = parsed.server.key_policies[1].as_ref().unwrap();
        assert_eq!(entry.models.join(","), "claude-*,gpt-*");
        assert_eq!(entry.blocked.join(","), "zc/*");

        // A blocked-only entry is valid: allow-all minus blocked.
        let parsed = RuntimeConfig::parse(&base(&policy(ci, "blocked = [\"zc/*\"]"))).unwrap();
        let entry = parsed.server.key_policies[1].as_ref().unwrap();
        assert!(entry.models.is_empty());
        assert_eq!(entry.blocked.join(","), "zc/*");

        // A traffic-class-only entry is meaningful: it attaches server-side
        // accounting identity without narrowing the key's model access.
        let parsed =
            RuntimeConfig::parse(&base(&policy(ci, "traffic_class = \"synthetic_probe\"")))
                .unwrap();
        assert_eq!(
            parsed.server.key_policies[1]
                .as_ref()
                .unwrap()
                .traffic_class,
            Some(TrafficClass::SyntheticProbe)
        );

        let err = |policies: &str| {
            RuntimeConfig::parse(&base(policies))
                .err()
                .expect("invalid key_policies")
                .to_string()
        };
        assert!(err(&policy(
            "env:LLMUX_CONFIG_OTHER_TEST_SECRET",
            "models = [\"x\"]"
        ))
        .contains("client_keys"));
        assert!(err(&policy("literal-value", "models = [\"x\"]")).contains("env: or file:"));
        for meaningless in [
            "",
            "models = []",
            "blocked = []",
            "models = []\nblocked = []",
        ] {
            assert!(
                err(&policy(ci, meaningless)).contains("models or blocked"),
                "{meaningless}"
            );
        }
        assert!(err(&policy(ci, "models = [\"\"]")).contains("nonempty"));
        assert!(err(&format!(
            "{}\n{}",
            policy(ci, "models = [\"a\"]"),
            policy("env:LLMUX_CONFIG_CI_TEST_SECRET", "blocked = [\"b\"]")
        ))
        .contains("repeat"));
        assert!(RuntimeConfig::parse(&base(&policy(ci, "models = [\"a\"]\nunknown = 1"))).is_err());
    }

    #[test]
    fn acp_agent_credentials_parse_into_process_specs() {
        let loaded = RuntimeConfig::parse(&acp_config(
            "turn_timeout_ms = 5000\nsession_mode = \"persistent\"\ncwd = \"/tmp/agent-work\"",
        ))
        .expect("an acp_agent credential must load");
        let spec = loaded.acp_agents.get("agent").expect("the spec is stored");
        assert_eq!(spec.command, PathBuf::from("/usr/bin/env"));
        assert_eq!(spec.args, vec!["--acp".to_owned()]);
        assert_eq!(spec.env["AGENT_FLAG"], "on");
        assert_eq!(spec.env["AGENT_KEY"], "test-secret");
        assert_eq!(spec.home, PathBuf::from("/tmp/agent-home"));
        assert_eq!(spec.cwd.as_deref(), Some(Path::new("/tmp/agent-work")));
        assert_eq!(spec.turn_timeout, Duration::from_secs(5));
        assert_eq!(spec.mode, AcpSessionMode::Persistent);
        let authed = RuntimeConfig::parse(&acp_config("auth_method = \"oauth-personal\"")).unwrap();
        assert_eq!(
            authed.acp_agents["agent"].auth_method.as_deref(),
            Some("oauth-personal")
        );
        assert!(RuntimeConfig::parse(&acp_config("auth_method = \"\"")).is_err());
        assert_eq!(
            loaded.acp_agents["agent"].model_selection,
            llmux_types::AcpModelSelection::TopLevel
        );
        let kiro = RuntimeConfig::parse(&acp_config("model_selection = \"kiro_v3\"")).unwrap();
        assert_eq!(
            kiro.acp_agents["agent"].model_selection,
            llmux_types::AcpModelSelection::KiroV3
        );
        assert!(RuntimeConfig::parse(&acp_config("model_selection = \"guess\"")).is_err());
        assert_eq!(
            loaded.deployments[0].provider.0.as_ref(),
            provider::ACP_AGENT
        );
        assert_eq!(
            loaded.deployments[0].base_url.to_string(),
            provider::ACP_AGENT_BASE_URL
        );
        assert_eq!(loaded.deployments[0].credential.as_ref(), "agent");

        // Defaults: cwd falls back to home, per-request children, request-level
        // turn bound; base_url can still be given explicitly.
        let defaults = RuntimeConfig::parse(&acp_config("")).unwrap();
        let spec = defaults.acp_agents.get("agent").unwrap();
        assert!(spec.cwd.is_none());
        assert_eq!(spec.cwd(), Path::new("/tmp/agent-home"));
        assert_eq!(spec.mode, AcpSessionMode::PerRequest);
        assert_eq!(spec.turn_timeout, Duration::from_secs(120));
    }

    #[test]
    fn acp_agent_credentials_are_validated() {
        let swap = |from: &str, to: &str| RuntimeConfig::parse(&acp_config("").replace(from, to));
        for (from, to) in [
            ("provider = \"acp_agent\"", "provider = \"openai_compat\""),
            ("command = \"/usr/bin/env\"", "command = \"env\""),
            ("command = \"/usr/bin/env\"", "command = \"\""),
            ("home = \"/tmp/agent-home\"", "home = \"agent-home\""),
            ("home = \"/tmp/agent-home\"", "home = \"\""),
            ("AGENT_FLAG = \"on\"", "HOME = \"/elsewhere\""),
            ("AGENT_FLAG = \"on\"", "XDG_DATA_HOME = \"/elsewhere\""),
        ] {
            let err = swap(from, to)
                .err()
                .unwrap_or_else(|| panic!("accepted {to}"));
            assert!(err.to_string().contains("acp_agent"), "{to}: {err}");
        }
        for bad in [
            "cwd = \"work\"",
            "turn_timeout_ms = 0",
            "session_mode = \"forever\"",
        ] {
            assert!(
                RuntimeConfig::parse(&acp_config(bad)).is_err(),
                "accepted {bad}"
            );
        }
        // Env values may also come from file: references; bad names are rejected.
        let path = std::env::temp_dir().join(format!(
            "llmux-acp-env-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "from-file\n").unwrap();
        let loaded = RuntimeConfig::parse(&acp_config("").replace(
            "AGENT_FLAG = \"on\"",
            &format!("AGENT_FLAG = \"file:{}\"", path.display()),
        ))
        .unwrap();
        assert_eq!(loaded.acp_agents["agent"].env["AGENT_FLAG"], "from-file");
        std::fs::remove_file(path).unwrap();
        assert!(RuntimeConfig::parse(
            &acp_config("").replace("AGENT_FLAG = \"on\"", "\"BAD=NAME\" = \"x\"")
        )
        .is_err());
        // Credential values never leak into error messages.
        let err = RuntimeConfig::parse(&acp_config("").replace(
            "AGENT_KEY = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"",
            "AGENT_KEY = \"env:LLMUX_CONFIG_MISSING_ACP_SECRET\"",
        ))
        .map(|_| ())
        .unwrap_err();
        assert!(!err.to_string().contains("LLMUX_CONFIG_MISSING_ACP_SECRET"));
    }

    fn budget_guard_config(guard: &str) -> String {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_BUDGET_TEST_SECRET", "test-secret"));
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_BUDGET_TEST_SECRET"]
[[credentials]]
id = "morph"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_BUDGET_TEST_SECRET"
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "https://example.com/token"
client_id = "client"
refresh_token = "env:LLMUX_CONFIG_BUDGET_TEST_SECRET"
[[models]]
name = "model"
[[models.deployments]]
id = "morph-leg"
credential = "morph"
base_url = "https://example.com/v1"
upstream_model = "upstream"
[[models.deployments]]
id = "relay-leg"
credential = "oauth"
base_url = "https://example.com/v1"
upstream_model = "upstream"
{guard}
"#
        )
    }

    const GUARD: &str = r#"[[budget_guards]]
id = "morph-internal"
credential = "morph"
deployments = ["relay-leg"]
usage_url = "https://api.example.com/api/v1/account/usage"
internal_budget_usd = 10.0
external_models = ["DeepSeek V4.1 Flash"]
[budget_guards.prices]
"Kimi K3.1 Pro" = { input = 2.5, cached_input = 0.29, output = 14.0 }"#;

    #[test]
    fn budget_guard_parses_with_defaults() {
        let parsed = RuntimeConfig::parse(&budget_guard_config(GUARD)).unwrap();
        let [guard] = &*parsed.budget_guards else {
            panic!("expected one guard")
        };
        assert_eq!(guard.id.as_ref(), "morph-internal");
        assert_eq!(guard.credential.as_ref(), "morph");
        assert_eq!(&*guard.deployments, [Arc::from("relay-leg")]);
        assert_eq!(guard.usage_format, UsageFormat::Morph);
        assert_eq!(guard.internal_budget_usd, 10.0);
        assert_eq!(&*guard.external_models, ["DeepSeek V4.1 Flash".to_owned()]);
        assert_eq!(
            guard.prices["Kimi K3.1 Pro"],
            ModelPrice {
                input: 2.5,
                cached_input: 0.29,
                output: 14.0
            }
        );
        assert_eq!(guard.poll_interval, Duration::from_secs(600));
        assert!(RuntimeConfig::parse(&budget_guard_config(""))
            .unwrap()
            .budget_guards
            .is_empty());
    }

    #[test]
    fn budget_guard_rejects_unsafe_or_unknown_inputs() {
        for (from, to) in [
            (
                "credential = \"morph\"\ndeployments",
                "credential = \"oauth\"\ndeployments",
            ),
            (
                "credential = \"morph\"\ndeployments",
                "credential = \"missing\"\ndeployments",
            ),
            ("[\"relay-leg\"]", "[\"no-such-leg\"]"),
            ("[\"relay-leg\"]", "[\"relay-leg\", \"relay-leg\"]"),
            ("internal_budget_usd = 10.0", "internal_budget_usd = 0.0"),
            ("internal_budget_usd = 10.0", "internal_budget_usd = nan"),
            ("internal_budget_usd = 10.0", "internal_budget_usd = inf"),
            ("output = 14.0", "output = -1.0"),
            ("\"Kimi K3.1 Pro\" =", "\"\" ="),
            ("[\"DeepSeek V4.1 Flash\"]", "[\"\"]"),
            (
                "external_models",
                "poll_interval_secs = 59\nexternal_models",
            ),
            (
                "external_models",
                "poll_interval_secs = 86401\nexternal_models",
            ),
            ("https://api.example.com", "http://api.example.com"),
            ("account/usage\"", "account/usage?start=x\""),
            ("id = \"morph-internal\"", "id = \"\""),
            (
                "external_models",
                "usage_format = \"other\"\nexternal_models",
            ),
            ("external_models", "unknown_field = 1\nexternal_models"),
        ] {
            let input = budget_guard_config(&GUARD.replace(from, to));
            assert_ne!(
                input,
                budget_guard_config(GUARD),
                "fixture did not change: {from}"
            );
            assert!(RuntimeConfig::parse(&input).is_err(), "accepted {to}");
        }
        let duplicate = budget_guard_config(&format!("{GUARD}\n{GUARD}"));
        assert!(RuntimeConfig::parse(&duplicate).is_err());
        let loopback = GUARD.replace("https://api.example.com", "http://127.0.0.1:9");
        assert!(RuntimeConfig::parse(&budget_guard_config(&loopback)).is_ok());
    }

    #[test]
    fn free_named_leg_marked_billed_is_refused() {
        // Morph Ultra includes some upstream ids without per-token billing.
        // Whether a key is on an Ultra seat is not visible to the loader, so
        // the rule is consistency per credential: once one Ultra-included
        // leg of a credential declares `billing = "free"`, a sibling on the
        // same supply marked `billed` is the mislabel that hid free legs
        // from free-only traffic and is refused. A credential that marks
        // every included leg `billed` (no Ultra seat) is left alone.
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let legs = |first: &str, second: &str| {
            format!(
                r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "morph"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[models]]
name = "morph-kimik31"
[[models.deployments]]
id = "morph-kimik31"
credential = "morph"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-kimik31"
billing = "{first}"

[[models]]
name = "morph-dsv41flash-1017"
[[models.deployments]]
id = "morph-dsv41flash-1017"
credential = "morph"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-dsv41flash-1017"
billing = "{second}"

[[models]]
name = "morph-v3-large"
[[models.deployments]]
id = "morph-v3-large"
credential = "morph"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-v3-large"
billing = "billed"
"#
            )
        };
        let refused = match RuntimeConfig::parse(&legs("free", "billed")) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("a billed sibling of a free Ultra-included leg must be refused"),
        };
        assert!(
            refused.contains("marks Morph Ultra-included supply (morph-dsv41flash-1017) as billed"),
            "refusal must name the billed sibling: {refused}"
        );
        // Both free: the list-price model on the same host and credential
        // stays billed and is never part of the rule.
        assert!(RuntimeConfig::parse(&legs("free", "free")).is_ok());
        // No Ultra seat: every included leg pays list price and stays billed.
        assert!(RuntimeConfig::parse(&legs("billed", "billed")).is_ok());
    }

    #[test]
    fn a_billed_morph_kimik3_next_to_a_free_ultra_leg_loads() {
        // `morph-kimik3` is a distinct model outside the Ultra-included
        // scope (provider-quota spec): the same credential may serve the
        // Ultra subset free and this model at list price.
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let text = r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "morph"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[models]]
name = "morph-kimik31"
[[models.deployments]]
id = "morph-kimik31"
credential = "morph"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-kimik31"
billing = "free"

[[models]]
name = "morph-kimik3"
[[models.deployments]]
id = "morph-kimik3"
credential = "morph"
base_url = "https://api.morphllm.com/v1"
upstream_model = "morph-kimik3"
billing = "billed"
"#;
        RuntimeConfig::parse(text)
            .expect("a billed out-of-scope model next to a free Ultra leg loads");
    }

    fn free_leg_config(quota: &str) -> String {
        format!(
            r#"
[server]
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[credentials]]
id = "dashscope"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_CONFIG_OAUTH_TEST_SECRET"

[[models]]
name = "kimi-k2.7-code"
[[models.deployments]]
id = "dashscope-kimi-k27"
credential = "dashscope"
base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
upstream_model = "kimi-k2.7-code"
billing = "free"
quota = {quota}
"#
        )
    }

    /// freemodel.in's reviewed row (F2: 30 RPM / 400K TPM / 33,333 tokens a
    /// day, all sliding) states a token allowance even though it has no
    /// anchored fixed window. A free leg with no window at all is still
    /// unknown and lower priority for free-only traffic; the row's sliding
    /// windows keep working as rate limits. A leg whose upstream model is a
    /// different model than the one requested never reaches the ledger: the
    /// loader refuses it (#228), so it cannot be configured at all.
    #[test]
    fn freemodel_sliding_token_windows_state_the_free_allowance() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let held = free_leg_config("{}").replace(
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "https://freemodel.in/v1",
        ) + r#"
[[models]]
name = "gpt-6-luna"
[[models.deployments]]
id = "freemodel-sliding-only"
credential = "dashscope"
base_url = "https://freemodel.in/v1"
upstream_model = "free/gpt-6-luna"
billing = "free"
quota = { rpm = 30, tpm = 400000, tpd = 33333 }
"#;
        let config =
            RuntimeConfig::parse(&held).unwrap_or_else(|error| panic!("the config loads: {error}"));
        let listed: Vec<&str> = config
            .free_allowance_unknown
            .iter()
            .map(|id| id.as_ref())
            .collect();
        assert_eq!(
            listed,
            ["dashscope-kimi-k27"],
            "a free leg with no window is unknown; sliding tpm/tpd windows state the row's token allowance"
        );
        assert_eq!(
            config.models.len(),
            2,
            "listing changes nothing: every model is still loaded"
        );

        // The third leak: the production leg that served claude-opus-4.6
        // from an upstream named orcarouter-free-hy4-preview.
        let mismatched = held
            + r#"
[[models]]
name = "claude-opus-4.6"
[[models.deployments]]
id = "freemodel-mismatched"
credential = "dashscope"
base_url = "https://freemodel.in/v1"
upstream_model = "orcarouter-free-hy4-preview"
billing = "free"
quota = { rpm = 30, tpm = 400000, tpd = 33333 }
"#;
        let refused = RuntimeConfig::parse(&mismatched).err().unwrap_or_else(|| {
            panic!("a leg may not serve one model from another model's upstream")
        });
        assert!(
            refused
                .to_string()
                .contains("freemodel-mismatched model identity mismatch"),
            "{refused}"
        );
    }

    /// The allowance a free leg needs is read from the same three places
    /// at load time, in the inventory the doctor reads, and in the router:
    /// the leg's own quota, its credential's, or its shared group's. A cap
    /// on any one of them keeps the leg off the unknown list and lets the
    /// inventory call it reachable; the leg itself may state nothing.
    #[test]
    fn a_credential_or_shared_cap_counts_as_the_free_legs_allowance() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let token_cap = r#"{ fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }"#;
        let base = free_leg_config("{}").replace(
            "key = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"\n",
            &format!("key = \"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"\nquota = {token_cap}\n"),
        );
        let config =
            RuntimeConfig::parse(&base).unwrap_or_else(|error| panic!("the config loads: {error}"));
        assert!(
            config.free_allowance_unknown.is_empty(),
            "the credential's cap is the leg's allowance: {:?}",
            config.free_allowance_unknown
        );
        let inventory = ConfigInventory::parse(&base).expect("the inventory loads");
        let (_, leg) = inventory
            .models
            .iter()
            .flat_map(|model| model.deployments.iter().map(move |d| (model, d)))
            .find(|(_, leg)| leg.id.as_ref() == "dashscope-kimi-k27")
            .expect("the leg is in the inventory");
        assert!(inventory.free_leg_states_an_allowance(leg));

        // A credit pool's budget counts the same way, at load time and in
        // the doctor's inventory. The leg states nothing itself.
        let pool = |budget: &str| {
            free_leg_config("{}")
                .replace(
                    "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
                    &format!(
                        "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n\n[[credit_pools]]\nname = \"coding\"\nreserve_micros_per_request = 1000\n{budget}reset_at = 2099-01-01T00:00:00Z\nvalid_until = 2099-01-01T00:00:00Z\n"
                    ),
                )
                .replace(
                    "upstream_model = \"kimi-k2.7-code\"\n",
                    "upstream_model = \"kimi-k2.7-code\"\nshared_quota = \"coding\"\n",
                )
        };
        fn find_leg(inventory: &ConfigInventory) -> &DeploymentInventory {
            inventory
                .models
                .iter()
                .flat_map(|model| model.deployments.iter())
                .find(|leg| leg.id.as_ref() == "dashscope-kimi-k27")
                .expect("the leg is in the inventory")
        }
        let budgeted = pool("budget_micros = 10000\n");
        let config = RuntimeConfig::parse(&budgeted)
            .unwrap_or_else(|error| panic!("the config loads: {error}"));
        assert!(
            config.free_allowance_unknown.is_empty(),
            "the pool's budget is the leg's allowance: {:?}",
            config.free_allowance_unknown
        );
        let inventory = ConfigInventory::parse(&budgeted).expect("the inventory loads");
        assert!(
            inventory.free_leg_states_an_allowance(find_leg(&inventory)),
            "the doctor reads the pool's budget as the leg's allowance"
        );

        // Control: the same pool without a budget states nothing.
        let unbudgeted = pool("");
        let config = RuntimeConfig::parse(&unbudgeted)
            .unwrap_or_else(|error| panic!("the config loads: {error}"));
        let unknown: Vec<&str> = config
            .free_allowance_unknown
            .iter()
            .map(|id| id.as_ref())
            .collect();
        assert_eq!(
            unknown,
            ["dashscope-kimi-k27"],
            "a pool without a budget states no allowance"
        );
        let inventory = ConfigInventory::parse(&unbudgeted).expect("the inventory loads");
        assert!(!inventory.free_leg_states_an_allowance(find_leg(&inventory)));

        // A shared group's cap counts the same way. Its quota is flattened
        // into the table, so the fixed windows are written directly.
        let fixed = token_cap.trim_matches(|ch| ch == '{' || ch == '}').trim();
        let shared = free_leg_config("{}").replace(
            "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n",
            &format!(
                "client_keys = [\"env:LLMUX_CONFIG_OAUTH_TEST_SECRET\"]\n\n[[shared_quotas]]\nname = \"pool\"\n{fixed}\n"
            ),
        )
        .replace(
            "upstream_model = \"kimi-k2.7-code\"\n",
            "upstream_model = \"kimi-k2.7-code\"\nshared_quota = \"pool\"\n",
        );
        let config = RuntimeConfig::parse(&shared)
            .unwrap_or_else(|error| panic!("the shared config loads: {error}"));
        assert!(
            config.free_allowance_unknown.is_empty(),
            "the shared group's cap is the leg's allowance: {:?}",
            config.free_allowance_unknown
        );
        let inventory = ConfigInventory::parse(&shared).expect("the inventory loads");
        let leg = inventory
            .models
            .iter()
            .flat_map(|model| model.deployments.iter())
            .find(|leg| leg.id.as_ref() == "dashscope-kimi-k27")
            .expect("the leg is in the inventory");
        assert!(inventory.free_leg_states_an_allowance(leg));
    }

    /// A spend window needs a price: without one the ledger cannot turn
    /// tokens into cents and would count nothing while the leg looks capped.
    #[test]
    fn usd_cents_window_without_price_is_refused() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let unpriced = free_leg_config(
            r#"{ park_at_percent = 90, fixed = [ { unit = "usd_cents", max = 7000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }"#,
        );
        let refused = match RuntimeConfig::parse(&unpriced) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("a usd_cents window without a price must be refused"),
        };
        assert!(
            refused.contains("usd_cents window needs a price"),
            "refusal must name the missing price: {refused}"
        );
        let priced = free_leg_config(
            r#"{ park_at_percent = 90, fixed = [ { unit = "usd_cents", max = 7000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z", price = { input = 1000, output = 2000 } } ] }"#,
        );
        let config = RuntimeConfig::parse(&priced).expect("a priced spend window loads");
        assert!(config.free_allowance_unknown.is_empty());
        let mispriced = free_leg_config(
            r#"{ fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z", price = { input = 1000, output = 2000 } } ] }"#,
        );
        assert!(
            RuntimeConfig::parse(&mispriced).is_err(),
            "a price on a token window is refused too"
        );
    }

    /// The loader lists every free leg whose allowance it cannot state, and
    /// changes nothing else: the leg stays in the config and the server
    /// logs the list. A free leg with a token cap, or a priced spend cap,
    /// is not on it; one with no cap or an expired offer is.
    #[test]
    fn free_legs_without_a_stated_allowance_are_listed_but_still_offered() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let mut config = free_leg_config("{}");
        config.push_str(
            r#"
[[models]]
name = "qwen3.8-27b"
[[models.deployments]]
id = "dashscope-qwen-capped"
credential = "dashscope"
base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
upstream_model = "qwen3.8-27b"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "glm-5.3"
[[models.deployments]]
id = "dashscope-glm-expired"
credential = "dashscope"
base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
upstream_model = "glm-5.3"
billing = "free"
expires_at = 2000-01-01T00:00:00Z
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "paid-model"
[[models.deployments]]
id = "dashscope-paid"
credential = "dashscope"
base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
upstream_model = "paid-model"
billing = "billed"
"#,
        );
        let config = RuntimeConfig::parse(&config)
            .unwrap_or_else(|error| panic!("the config loads: {error}"));
        let listed: Vec<&str> = config
            .free_allowance_unknown
            .iter()
            .map(|id| id.as_ref())
            .collect();
        assert_eq!(
            listed,
            ["dashscope-kimi-k27", "dashscope-glm-expired"],
            "the uncapped and the expired free leg are listed; the capped and the billed are not"
        );
        assert_eq!(
            config.models.len(),
            4,
            "listing changes nothing: every model is still loaded"
        );
        let now = SystemTime::now();
        assert!(
            config.has_structural_offered_leg("kimi-k2.7-code", now, |_| false, false),
            "an uncapped free leg is lower priority for free-only traffic, not unoffered"
        );
        assert!(
            config.has_structural_offered_leg("qwen3.8-27b", now, |_| false, false),
            "a capped free leg stays offered"
        );
        assert!(
            !config.has_structural_offered_leg("glm-5.3", now, |_| false, false),
            "an expired free leg stays unoffered"
        );
        assert!(
            !config.has_structural_offered_leg("paid-model", now, |_| false, false),
            "a billed leg still makes no free offer"
        );
    }

    /// The production shape of WO-SUPPLY-REPAIR L: a leg whose `billing`
    /// says free while the provider's own metadata says the model needs a
    /// subscription. It was the only free leg of its model, so the name was
    /// advertised and every free-only request skipped it (534 requests).
    #[test]
    fn a_leg_whose_billing_contradicts_the_provider_metadata_is_named() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "gemini-3.1-pro-preview"
[[models.deployments]]
id = "apinex-free-gemini"
auth = "none"
provider = "openai_compat"
base_url = "https://apinex.bond/api/public/models"
upstream_model = "free/gemini-3.1-pro"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "agrees-billed"
[[models.deployments]]
id = "apinex-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://apinex.bond/api/public/models"
upstream_model = "free/hy4"
billing = "billed"

[[models]]
name = "unknown-signal"
[[models.deployments]]
id = "elsewhere"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "free/anything"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let disagreements = inventory.billing_disagreements();
        let names: Vec<_> = disagreements
            .iter()
            .map(|row| (row.deployment.as_ref(), row.verdict, row.billing))
            .collect();
        assert_eq!(
            names,
            [(
                "apinex-free-gemini",
                CatalogVerdict::SubscriptionOnly,
                Billing::Free
            )],
            "a leg the table does not know, and a leg that agrees with it, are not named"
        );
        let row = &disagreements[0];
        assert_eq!(row.provider, "apinex");
        assert_eq!(row.upstream_model.as_ref(), "free/gemini-3.1-pro");
    }

    /// OpenDesign. The lint names a `free` billing on `glm-5.4` and not on
    /// `hy4-flash`; `deepseek-v4-1-flash` agrees. That is the table as it
    /// stands (`KNOWN_MODEL_TIERS`), and it is what this test pins. Red
    /// before the rows: all three agreed as unknown.
    ///
    /// Evidence behind each row:
    /// - `glm-5.4` is `Billed`: it is not on the documented unlimited list
    ///   (`/model-credits/` §6), and its usage-meter rows carry a price
    ///   (dashboard read 2026-12-04). Its exact ledger row was waived on
    ///   2026-12-03 (`settlementWaived=true`, `chargeCredits=0`).
    /// - `hy4-flash` is a `Free` candidate: not on that list under its own
    ///   id, and only assumed to be the "HunYuan 4 Flash" the list names.
    ///   Its exact ledger row was waived on 2026-12-03 in the same way. Its
    ///   usage-meter rows carry a price too (same 2026-12-04 read); on that
    ///   dashboard the row amounts and the balance drop did not reconcile,
    ///   and which of the two is the actual deduction was not determined.
    ///
    /// Both models are unverified after 2026-12-03. This test asserts the
    /// lint's current behaviour, not that `hy4-flash` is free: when a newer
    /// exact ledger row or a balance drop settles the row, the table row and
    /// this assertion change together.
    #[test]
    fn the_lint_names_a_free_glm_5_4_and_not_a_free_hy4_flash_at_opendesign() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "deepseek-v4-1-flash"
[[models.deployments]]
id = "opendesign-deepseek"
auth = "none"
provider = "openai_compat"
base_url = "https://amr-link.open-design.ai/v1"
upstream_model = "deepseek-v4-1-flash"
billing = "free"

[[models]]
name = "glm-5.4"
[[models.deployments]]
id = "opendesign-glm-5-4"
auth = "none"
provider = "openai_compat"
base_url = "https://amr-link.open-design.ai/v1"
upstream_model = "glm-5.4"
billing = "free"

[[models]]
name = "hy4-flash"
[[models.deployments]]
id = "opendesign-hy4-flash"
auth = "none"
provider = "openai_compat"
base_url = "https://amr-link.open-design.ai/v1"
upstream_model = "hy4-flash"
billing = "free"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let disagreements = inventory.billing_disagreements();
        let named: Vec<_> = disagreements
            .iter()
            .map(|row| row.upstream_model.as_ref())
            .collect();
        assert_eq!(named, vec!["glm-5.4"]);
    }

    /// A leg the provider's meter prices although it is marked free
    /// carries the balance-consuming marker, so the ledger cap and its
    /// source can be found from it. Red before the field: nothing told a
    /// prepaid-balance leg from an unlimited benefit.
    #[test]
    fn a_priced_leg_marked_free_carries_the_balance_marker() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let config = r#"
[server]
listen = "127.0.0.1:8080"
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[models]]
name = "glm-5.4"
[[models.deployments]]
id = "opendesign-glm-5-4"
auth = "none"
provider = "openai_compat"
base_url = "https://amr-link.open-design.ai/v1"
upstream_model = "glm-5.4"
billing = "free"
balance_consuming = true
expires_at = 2026-12-11T14:59:59Z
quota = { fixed = [ { unit = "tokens", max = 100000000, span_secs = 86400, anchor = "2026-12-04T00:00:00Z" } ] }

[[models]]
name = "deepseek-v4-1-flash"
[[models.deployments]]
id = "opendesign-deepseek-v4-1-flash"
auth = "none"
provider = "openai_compat"
base_url = "https://amr-link.open-design.ai/v1"
upstream_model = "deepseek-v4-1-flash"
billing = "free"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let glm = inventory
            .models
            .iter()
            .flat_map(|model| model.deployments.iter())
            .find(|dep| dep.id.as_ref() == "opendesign-glm-5-4")
            .expect("the leg is inventoried");
        assert!(glm.balance_consuming);
        assert!(
            !glm.billing.spends_money(),
            "still free in its billing class: the marker is read by the gate"
        );
        let deepseek = inventory
            .models
            .iter()
            .flat_map(|model| model.deployments.iter())
            .find(|dep| dep.id.as_ref() == "opendesign-deepseek-v4-1-flash")
            .expect("the leg is inventoried");
        assert!(!deepseek.balance_consuming);
        // The runtime config carries the same marker.
        let runtime = RuntimeConfig::parse(config).expect("the runtime config loads");
        let glm = runtime
            .deployments
            .iter()
            .find(|dep| dep.id.as_ref() == "opendesign-glm-5-4")
            .expect("the leg is loaded");
        assert!(glm.balance_consuming);
        assert!(!glm.billing.spends_money());
        // A leg the lint does not name is free supply; a priced leg marked
        // free is named, so it is not advertised as free whatever list its
        // model is on. Signal source: the operator's reading of the
        // provider dashboard (`balance_consuming = true`).
        let disagreements = inventory.billing_disagreements();
        let named: Vec<_> = disagreements
            .iter()
            .map(|row| row.deployment.as_ref())
            .collect();
        assert_eq!(named, ["opendesign-glm-5-4"]);
    }

    /// The same rule for a model the provider metadata calls paid: a leg
    /// registered free would be advertised as free supply and can only
    /// answer a billing error.
    #[test]
    fn a_paid_model_registered_free_is_named() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "hy4-flash"
[[models.deployments]]
id = "kenari-hy4-flash-free"
auth = "none"
provider = "openai_compat"
base_url = "https://api.kenari.dev/v1"
upstream_model = "hy4-flash"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let disagreements = inventory.billing_disagreements();
        assert_eq!(disagreements.len(), 1, "{disagreements:?}");
        assert_eq!(
            disagreements[0].deployment.as_ref(),
            "kenari-hy4-flash-free"
        );
        assert_eq!(disagreements[0].verdict, CatalogVerdict::Billed);
        assert_eq!(disagreements[0].billing, Billing::Free);
    }

    /// A free leg that states no allowance is skipped by free-only traffic,
    /// as the server's catalog and the doctor count it. A name whose only
    /// free leg is such a leg is advertised by its list with no supply.
    #[test]
    fn a_free_leg_without_a_stated_allowance_is_not_a_free_leg() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["no-allowance"]
free_only = true

[[models]]
name = "no-allowance"
[[models.deployments]]
id = "no-allowance-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "no-allowance-upstream"
billing = "free"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        let names: Vec<_> = advertised.iter().map(|row| row.name.as_ref()).collect();
        assert_eq!(names, ["no-allowance"]);
    }

    #[test]
    fn a_hidden_restricted_model_is_not_reported_as_advertised_without_free_supply() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["restricted-model"]
free_only = true

[[models]]
name = "restricted-model"
[[models.deployments]]
id = "restricted-opencode"
auth = "none"
provider = "opencode"
base_url = "https://opencode.ai/inference/openai/v1"
upstream_model = "restricted-model"
billing = "free"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        assert!(
            advertised.is_empty(),
            "hidden restricted supply is not advertised: {advertised:?}"
        );
    }

    /// K: a `free` marker on a leg whose provider meter draws a prepaid
    /// balance is money, so a free-only key has no structural free leg for
    /// it — the server's 404 gate and the doctor's advertisement both read
    /// this. An unmarked free leg keeps the name offered.
    #[test]
    fn balance_gate_a_metered_free_leg_is_no_structural_free_leg() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            std::env::set_var("LLMUX_CONFIG_BALANCE_GATE_KEY", "test-key");
        });
        let config = r#"
[server]
listen = "127.0.0.1:8080"
client_keys = ["env:LLMUX_CONFIG_BALANCE_GATE_KEY"]

[[server.key_policies]]
key = "env:LLMUX_CONFIG_BALANCE_GATE_KEY"
models = ["metered", "plain"]
free_only = true

[[models]]
name = "metered"
[[models.deployments]]
id = "metered-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "metered-upstream"
billing = "free"
balance_consuming = true
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[models]]
name = "plain"
[[models.deployments]]
id = "plain-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "plain-upstream"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }
"#;
        // The catalog and doctor report path counts a name advertised with
        // no usable supply.
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        let names: Vec<_> = advertised.iter().map(|row| row.name.as_ref()).collect();
        assert_eq!(names, ["metered"]);

        // The server's 404 gate reads the same rule.
        let runtime = RuntimeConfig::parse(config).expect("the runtime config loads");
        let now = SystemTime::now();
        assert!(
            !runtime.has_structural_offered_leg("metered", now, |_| true, false),
            "a leg that spends a prepaid balance is no structural free leg"
        );
        assert!(
            runtime.has_structural_offered_leg("plain", now, |_| true, false),
            "an unmarked free leg stays free supply"
        );
    }

    /// A leg the provider table knows no class for is never a disagreement:
    /// an unknown signal is not a contradiction.
    #[test]
    fn an_unknown_provider_signal_is_not_a_disagreement() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[models]]
name = "gemma"
[[models.deployments]]
id = "google-gemma"
auth = "none"
provider = "openai_compat"
base_url = "https://generativelanguage.googleapis.com/v1beta/openai"
upstream_model = "gemma-4-26b-a4b-it"
billing = "billed"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        assert!(inventory.billing_disagreements().is_empty());
    }
    /// A name the global `server.deny` list hides is not in the catalog,
    /// whatever a key's list says: the doctor must not report it as a name
    /// advertised without supply.
    #[test]
    fn a_name_the_global_deny_list_hides_is_not_reported_as_advertised() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"
deny = ["denied-model"]

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["denied-model"]
free_only = true

[[models]]
name = "denied-model"
[[models.deployments]]
id = "denied-leg"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "denied-upstream"
billing = "billed"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        assert!(
            advertised.is_empty(),
            "a denied name is not advertised: {advertised:?}"
        );
    }

    /// Supply an approved upgrade brings in counts as supply: a name whose
    /// only way to serve a free-only request is the free leg its
    /// `[[model_upgrades]]` pair routes it to is offered by the catalog,
    /// so the doctor must not name it.
    #[test]
    fn an_upgrade_only_or_included_leg_counts_as_supply() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["muse-spark-1.2"]
free_only = true

[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "muse-12-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.2"
billing = "billed"

[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "muse-13-free"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.3"
billing = "free"
quota = { fixed = [ { unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" } ] }

[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        assert!(
            advertised.is_empty(),
            "upgrade supply is supply: {advertised:?}"
        );
    }

    /// `supply_deployments` opens only the supply legs it names, exactly as
    /// the server resolves the pair. A free leg of the supply model the
    /// operator did not select is not supply, so the doctor still names the
    /// request model; selecting it is supply, and the doctor stays quiet.
    #[test]
    fn only_the_supply_deployments_a_pair_names_count_as_supply() {
        let config = |selected: &str| {
            format!(
                r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["req"]
free_only = true

[[models]]
name = "req"
[[models.deployments]]
id = "req-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "req"
billing = "billed"

[[models]]
name = "supply"
[[models.deployments]]
id = "supply-free"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "supply"
billing = "free"
quota = {{ fixed = [ {{ unit = "tokens", max = 1000000, span_secs = 86400, anchor = "2026-12-01T00:00:00Z" }} ] }}
[[models.deployments]]
id = "supply-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "supply"
billing = "billed"

[[model_upgrades]]
request = "req"
supply = "supply"
supply_deployments = ["{selected}"]
"#
            )
        };
        let unselected = ConfigInventory::parse(&config("supply-billed")).expect("it loads");
        let advertised = unselected.advertised_without_free_leg();
        assert_eq!(
            advertised
                .iter()
                .map(|row| row.name.as_ref())
                .collect::<Vec<_>>(),
            ["req"],
            "the free supply leg this pair does not select is not supply"
        );
        let selected = ConfigInventory::parse(&config("supply-free")).expect("it loads");
        assert!(
            selected.advertised_without_free_leg().is_empty(),
            "the selected free supply leg is supply"
        );
    }

    /// The same rule for a `billed_allow` exception: only the billed supply
    /// legs the pair names keep the name from being reported.
    #[test]
    fn only_the_selected_billed_supply_leg_counts_for_an_allow_exception() {
        let config = |selected: &str| {
            format!(
                r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["paid-only"]
billed_allow = ["paid-only"]
free_only = true

[[models]]
name = "paid-only"

[[models]]
name = "supply"
[[models.deployments]]
id = "supply-billed"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "supply"
billing = "billed"
[[models.deployments]]
id = "supply-billed-expired"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "supply"
billing = "billed"
expires_at = 2020-01-01T00:00:00Z

[[model_upgrades]]
request = "paid-only"
supply = "supply"
supply_deployments = ["{selected}"]
"#
            )
        };
        let unselected =
            ConfigInventory::parse(&config("supply-billed-expired")).expect("it loads");
        let advertised = unselected.advertised_without_free_leg();
        assert_eq!(
            advertised
                .iter()
                .map(|row| row.name.as_ref())
                .collect::<Vec<_>>(),
            ["paid-only"],
            "an expired billed leg the pair does select cannot serve the exception, and the
             unexpired one it does not select must not be counted in its place"
        );
        let selected = ConfigInventory::parse(&config("supply-billed")).expect("it loads");
        assert!(
            selected.advertised_without_free_leg().is_empty(),
            "the selected unexpired billed supply leg serves the exception"
        );
    }

    /// B1: a request name an upgrade pair opens carries no leg of its own, so
    /// the pair's selected supply legs are its whole routing candidate list.
    /// The runtime resolves a zero-leg request row only beside a pair that
    /// names it, and this is the shape regeneration must preserve.
    #[test]
    fn a_pair_opened_request_row_routes_to_its_selected_supply_leg() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| std::env::set_var("LLMUX_CONFIG_OAUTH_TEST_SECRET", "test-secret"));
        let config = r#"
[server]
listen = "127.0.0.1:8080"
client_keys = ["env:LLMUX_CONFIG_OAUTH_TEST_SECRET"]

[[models]]
name = "pair-request-1.2"

[[models]]
name = "pair-request-1.3"
[[models.deployments]]
id = "supply-selected"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "pair-request-1.3"
billing = "free"
[[models.deployments]]
id = "supply-other"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "pair-request-1.3"
billing = "billed"

[[model_upgrades]]
request = "pair-request-1.2"
supply = "pair-request-1.3"
supply_deployments = ["supply-selected"]
"#;
        let runtime =
            RuntimeConfig::parse(config).expect("a zero-leg request row loads beside its pair");
        let request = runtime.model_names["pair-request-1.2"];
        assert!(
            runtime.models[request].deployments.is_empty(),
            "the request row carries no leg of its own"
        );
        let candidates: Vec<&str> = runtime
            .deployment_candidates(request)
            .map(|idx| runtime.deployments[idx.0 as usize].id.as_ref())
            .collect();
        assert_eq!(
            candidates,
            ["supply-selected"],
            "the pair's selected leg is the request name's routing candidate, not the supply \
             leg it did not select"
        );
    }

    /// A billed leg the key is allowed to use on purpose (`billed_allow`)
    /// is still supply when it is the only leg and it has expired: the
    /// catalog shows the name, and a request can only fail, so the doctor
    /// names it.
    #[test]
    fn an_expired_only_billed_leg_with_an_allow_exception_is_still_reported() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["paid-only"]
billed_allow = ["paid-only"]
free_only = true

[[models]]
name = "paid-only"
[[models.deployments]]
id = "paid-expired"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "paid-upstream"
billing = "billed"
expires_at = 2020-01-01T00:00:00Z
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        let names: Vec<_> = advertised.iter().map(|row| row.name.as_ref()).collect();
        assert_eq!(
            names,
            ["paid-only"],
            "a name whose every allowed billed leg has expired is advertised without usable supply"
        );
    }

    /// A free-only key that opted into owned subscriptions can use an owned
    /// leg, so the inventory's catalog check must count that leg as supply
    /// just as the server's catalog does.
    #[test]
    fn an_opted_in_owned_subscription_counts_as_supply() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["owned-only"]
free_only = true
owned_subscription = true

[[credentials]]
id = "sub"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_TEST_KEY"

[[models]]
name = "owned-only"
[[models.deployments]]
id = "owned-leg"
credential = "sub"
base_url = "https://example.com/v1"
upstream_model = "owned-upstream"
billing = "owned_subscription"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        assert!(
            advertised.is_empty(),
            "an opted-in owned subscription is supply: {advertised:?}"
        );
    }

    /// When a free-only key deliberately allows a billed name, an unexpired
    /// billed leg of the approved upgrade supply is just as much supply as an
    /// exact billed leg. An expired exact leg must not hide it.
    #[test]
    fn an_expired_exact_billed_leg_does_not_mask_an_unexpired_billed_upgrade() {
        let config = r#"
[server]
listen = "127.0.0.1:8080"

[[server.key_policies]]
key = "env:LLMUX_TEST_KEY"
models = ["paid"]
billed_allow = ["paid"]
free_only = true

[[models]]
name = "paid"
[[models.deployments]]
id = "paid-expired"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "paid-upstream"
billing = "billed"
expires_at = 2020-01-01T00:00:00Z

[[models]]
name = "paid-plus"
[[models.deployments]]
id = "paid-plus-live"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "paid-plus-upstream"
billing = "billed"
expires_at = 2099-01-01T00:00:00Z

[[model_upgrades]]
request = "paid"
supply = "paid-plus"
"#;
        let inventory = ConfigInventory::parse(config).expect("the config loads");
        let advertised = inventory.advertised_without_free_leg();
        assert!(
            advertised.is_empty(),
            "the live upgrade is allowed billed supply: {advertised:?}"
        );
    }
}
