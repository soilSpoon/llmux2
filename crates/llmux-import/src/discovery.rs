//! Free-model discovery: find free-tier upstream ids on connected
//! providers. Two paths, chosen per provider by `provider_table`:
//!
//! * A catalog adapter reads the provider's model metadata once and decides
//!   free, billed or unknown from the provider's own signal. It never calls
//!   chat completions.
//! * The Experiential adapter reads promotion markers on the public models
//!   page and verifies each candidate with a one-token probe
//!   (`usage.cost == 0` means the key pays nothing). It is the only
//!   probing adapter.

use bytes::Bytes;
use http::{header, request::Builder, HeaderMap, HeaderValue, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
/// The settled model classes live in `llmux-types` so the config inventory,
/// the doctor and CI read the same table the discovery does.
pub use llmux_types::known_tiers::{
    known_model_tier, CatalogVerdict, KnownModelTier, KNOWN_MODEL_TIERS,
};
use llmux_types::{http_client, is_https_or_loopback_http, HttpClient};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    collections::BTreeSet,
    time::{Duration, SystemTime},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub mod overlay;

pub const EXPERLABS_PAGE: &str = "https://platform.experientiallabs.ai/models";
pub const EXPERLABS_API: &str = "https://api.experientiallabs.ai/v1";
/// The exact upstream spelling whose XPLabs entitlement the metadata-only
/// scan proves. Spellings that only contain it (`-1017`, `:free` twins)
/// are different ids and never share this verdict.
pub const EXPERLABS_BARE_FLASH: &str = "deepseek-v4.1-flash";
/// `ProbeVerdict::Unknown` payload a catalog scan emits when it found the
/// id but its adapter has no price or expiry signal to read.
pub const NO_FREE_SIGNAL_IN_CATALOG: &str = "no free signal in catalog";

/// A stalled page or probe endpoint must not wedge the whole scan.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// Body caps: a streaming or oversized response must not exhaust memory.
const MAX_PROBE_BODY: usize = 64 * 1024;
const MAX_PAGE_BODY: usize = 1024 * 1024;

pub fn client() -> Result<HttpClient, String> {
    Ok(http_client())
}

pub struct Candidate {
    pub id: String,
    pub evidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// `usage.cost == 0` — the key pays nothing for this model.
    Free,
    /// A positive cost or an explicit billing error — never wire as free.
    Billed,
    /// The provider no longer serves the model (404 / model_not_allowed):
    /// also the signal that an existing free leg got terminated.
    Unavailable(String),
    /// Anything else — network, non-chat endpoints, missing cost field.
    /// Reported but never auto-adopted.
    Unknown(String),
}

/// Detailed probe outcome for lifecycle verification. `Quota` stays separate
/// here even though the scan-facing `ProbeVerdict` folds it into `Unknown`:
/// quota exhaustion parks a leg, while billing and termination verdicts are
/// removal candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeOutcome {
    Free,
    Billed,
    Quota,
    Unavailable,
    Unknown,
}

/// Why a billed probe parks a leg instead of ending it. Both kinds are
/// park-only: the free offer is unavailable to this key right now, which is
/// not proof that the model is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkReason {
    /// The 402 body mentions a subscription: the model needs a plan this
    /// key does not have. Never advertised, never adopted.
    SubscriptionOnly,
    /// A 402 with no mention of a subscription: balance or credit.
    Balance402,
}

impl ParkReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::SubscriptionOnly => "subscription_only",
            Self::Balance402 => "balance_402",
        }
    }
}

/// Park reason of an HTTP answer, or `None` when it is not a billing park.
/// Only a 402 parks for billing; the word "subscription" anywhere in the
/// error text, in any case, makes it [`ParkReason::SubscriptionOnly`].
pub fn park_reason_for(status: StatusCode, bytes: &[u8]) -> Option<ParkReason> {
    if status != StatusCode::PAYMENT_REQUIRED {
        return None;
    }
    let body = serde_json::from_slice::<Value>(bytes).ok();
    let text = body.as_ref().map(error_text).unwrap_or_default();
    Some(if text.contains("subscription") {
        ParkReason::SubscriptionOnly
    } else {
        ParkReason::Balance402
    })
}

/// Machine-readable probe evidence. `detail` preserves the scan-facing human
/// reason; callers emitting durable reports should use the normalized fields
/// instead because provider messages are uncontrolled text.
#[derive(Debug)]
pub struct ProbeReport {
    pub outcome: ProbeOutcome,
    pub cost: Option<f64>,
    pub error_class: Option<String>,
    pub http_status: Option<u16>,
    /// Set when the answer is a billing park (a 402): which kind.
    pub park_reason: Option<ParkReason>,
    detail: String,
}

impl ProbeReport {
    fn new(
        outcome: ProbeOutcome,
        cost: Option<f64>,
        error_class: Option<&str>,
        http_status: Option<u16>,
        detail: String,
    ) -> Self {
        Self::with_park_reason(outcome, cost, error_class, http_status, None, detail)
    }

    /// `new` plus the park reason a billing answer carries.
    fn with_park_reason(
        outcome: ProbeOutcome,
        cost: Option<f64>,
        error_class: Option<&str>,
        http_status: Option<u16>,
        park_reason: Option<ParkReason>,
        detail: String,
    ) -> Self {
        Self {
            outcome,
            cost,
            error_class: error_class.map(str::to_string),
            http_status,
            park_reason,
            detail,
        }
    }

    fn scan_verdict(&self) -> ProbeVerdict {
        match self.outcome {
            ProbeOutcome::Free => ProbeVerdict::Free,
            ProbeOutcome::Billed => ProbeVerdict::Billed,
            ProbeOutcome::Unavailable => ProbeVerdict::Unavailable(self.detail.clone()),
            ProbeOutcome::Quota | ProbeOutcome::Unknown => {
                ProbeVerdict::Unknown(self.detail.clone())
            }
        }
    }
}

impl std::fmt::Display for ProbeVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Free => write!(f, "free"),
            Self::Billed => write!(f, "billed"),
            Self::Unavailable(why) => write!(f, "unavailable({why})"),
            Self::Unknown(why) => write!(f, "unknown({why})"),
        }
    }
}

const PROMO_MARKER: &str = "Free as ";

fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':')
}

/// Candidate upstream ids from Experiential's public models page. The
/// gateway `/v1/models` never lists `:free` ids, so the promo marker on the
/// public page is the discovery signal.
pub fn experlabs_promo_ids(html: &str) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for part in html.split(PROMO_MARKER).skip(1) {
        let id: String = part.chars().take_while(|&c| id_char(c)).collect();
        if !id.is_empty() && !out.iter().any(|c| c.id == id) {
            out.push(Candidate {
                id,
                evidence: "experlabs page promo".to_string(),
            });
        }
    }
    out
}

/// One-token chat probe: classify whether the key pays for `model`.
/// Requires `base_url` ending before `/chat/completions` (e.g. `.../v1`).
pub async fn probe_model(
    client: &HttpClient,
    base_url: &str,
    key: &str,
    model: &str,
) -> ProbeVerdict {
    probe_model_with_deadline(client, base_url, key, model, PROBE_TIMEOUT).await
}

/// `probe_model` with an explicit deadline, so tests can use a short one.
pub async fn probe_model_with_deadline(
    client: &HttpClient,
    base_url: &str,
    key: &str,
    model: &str,
    timeout: Duration,
) -> ProbeVerdict {
    probe_model_detailed_with_deadline(
        client,
        base_url,
        Some(key),
        model,
        &HeaderMap::new(),
        timeout,
    )
    .await
    .scan_verdict()
}

/// Build a request with the deployment's configured headers first and the
/// bearer key last, so a configured header can never replace the key.
pub(crate) fn with_headers(
    builder: Builder,
    headers: &HeaderMap,
    key: Option<&str>,
    body: Full<Bytes>,
) -> Result<Request<Full<Bytes>>, String> {
    let mut request = builder.body(body).map_err(|e| e.to_string())?;
    request.headers_mut().extend(headers.clone());
    if let Some(key) = key {
        let value =
            HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| "invalid key bytes")?;
        request.headers_mut().insert(header::AUTHORIZATION, value);
    }
    Ok(request)
}

/// Detailed one-token probe used by lifecycle verification. `key = None`
/// probes an explicitly anonymous deployment without an Authorization header.
/// `headers` are the deployment's configured headers, applied before the
/// key exactly as the gateway's OpenAI-compatible adapter applies them, so
/// the probe sees the same account and organization context as buyers.
pub async fn probe_model_detailed(
    client: &HttpClient,
    base_url: &str,
    key: Option<&str>,
    model: &str,
    headers: &HeaderMap,
) -> ProbeReport {
    probe_model_detailed_with_deadline(client, base_url, key, model, headers, PROBE_TIMEOUT).await
}

async fn probe_model_detailed_with_deadline(
    client: &HttpClient,
    base_url: &str,
    key: Option<&str>,
    model: &str,
    headers: &HeaderMap,
    timeout: Duration,
) -> ProbeReport {
    // The key rides the Authorization header: plaintext HTTP to a
    // non-loopback host would leak it — the same https-or-loopback policy
    // as upstream_uri.
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    match url.parse::<Uri>() {
        Ok(uri) if is_https_or_loopback_http(&uri) => {}
        _ => {
            return ProbeReport::new(
                ProbeOutcome::Unknown,
                None,
                Some("invalid_probe_base"),
                None,
                format!("probe base must be https or loopback http: {base_url}"),
            );
        }
    }
    let payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1,
        "stream": false,
    });
    let request = match with_headers(
        Request::post(&url).header("content-type", "application/json"),
        headers,
        key,
        Full::new(Bytes::from(payload.to_string())),
    ) {
        Ok(request) => request,
        Err(e) => {
            return ProbeReport::new(
                ProbeOutcome::Unknown,
                None,
                Some("invalid_probe_request"),
                None,
                e,
            );
        }
    };
    let exchange = async {
        let response = client.request(request).await.map_err(|e| e.to_string())?;
        let status = response.status();
        let bytes = Limited::new(response.into_body(), MAX_PROBE_BODY)
            .collect()
            .await
            .map(|c| c.to_bytes())
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((status, bytes))
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok((status, bytes))) => classify(status, &bytes),
        Ok(Err(e)) => ProbeReport::new(
            ProbeOutcome::Unknown,
            None,
            Some("transport_error"),
            None,
            e,
        ),
        Err(_) => ProbeReport::new(
            ProbeOutcome::Unknown,
            None,
            Some("timeout"),
            None,
            format!("probe timed out after {timeout:?}"),
        ),
    }
}

/// Error text for classification: providers put the machine code in
/// different fields — `code`, `type`, or only `message` — and a numeric
/// `code` must not hide a `type: insufficient_quota`.
fn error_text(body: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let error = &body["error"];
    for field in [
        &error["code"],
        &error["type"],
        &error["message"],
        &body["code"],
        &body["type"],
        &body["message"],
    ] {
        if let Some(s) = field.as_str() {
            parts.push(s);
        }
    }
    parts.join(" ").to_ascii_lowercase()
}

fn quota_error_class(status: StatusCode, code: &str) -> &'static str {
    // Google AI Studio names the free tier's own metric in the message and
    // states its limit: at `limit: 0` the free tier has no allowance for
    // this model at all (measured 2026-12-05 on `gemini-3.1-pro-preview`,
    // five keys). That is not a quota that resets, so it is named apart.
    if code.contains("_free_tier_input_token_count") && code.contains("limit: 0") {
        "free_tier_zero"
    } else if status == StatusCode::TOO_MANY_REQUESTS
        || code.contains("rate_limit")
        || code.contains("rate-limit")
        || code.contains("ratelimit")
    {
        "rate_limited"
    } else if code.contains("cooldown") {
        "cooldown"
    } else {
        "quota_exhausted"
    }
}

fn billing_error_class(status: StatusCode, code: &str) -> &'static str {
    if status == StatusCode::PAYMENT_REQUIRED {
        "payment_required"
    } else if code.contains("insufficient_credits") {
        "insufficient_credits"
    } else if code.contains("insufficient") {
        "insufficient_balance"
    } else {
        "billing_error"
    }
}

fn unavailable_error_class(status: StatusCode, code: &str) -> &'static str {
    if code.contains("model_not_allowed") {
        "model_not_allowed"
    } else if code.contains("model_not_granted") {
        "model_not_granted"
    } else if status == StatusCode::NOT_FOUND {
        "not_found"
    } else {
        "model_unavailable"
    }
}

fn classify(status: StatusCode, bytes: &[u8]) -> ProbeReport {
    let body = serde_json::from_slice::<Value>(bytes).ok();
    if status.is_success() {
        return match body
            .as_ref()
            .and_then(|v| v.pointer("/usage/cost"))
            .and_then(Value::as_f64)
        {
            Some(cost) if cost <= 0.0 => ProbeReport::new(
                ProbeOutcome::Free,
                Some(cost),
                None,
                Some(status.as_u16()),
                format!("{status}: usage.cost={cost}"),
            ),
            Some(cost) => ProbeReport::new(
                ProbeOutcome::Billed,
                Some(cost),
                Some("cost_positive"),
                Some(status.as_u16()),
                format!("{status}: usage.cost={cost}"),
            ),
            None => ProbeReport::new(
                ProbeOutcome::Unknown,
                None,
                Some("missing_usage_cost"),
                Some(status.as_u16()),
                format!("{status}: no usage.cost"),
            ),
        };
    }
    let code = body.as_ref().map(error_text).unwrap_or_default();
    let detail = format!("{status}: {code}");
    // Quota/rate-limit class first: a shared free tier's daily cap can
    // surface as 429 or a code like `insufficient_quota` — a parked leg,
    // never a billing verdict. Checking it before the billed heuristics
    // keeps "insufficient_quota" out of the removal path (hard rule).
    if status == StatusCode::TOO_MANY_REQUESTS
        || code.contains("quota")
        || code.contains("rate_limit")
        || code.contains("rate-limit")
        || code.contains("ratelimit")
        || code.contains("cooldown")
    {
        ProbeReport::new(
            ProbeOutcome::Quota,
            None,
            Some(quota_error_class(status, &code)),
            Some(status.as_u16()),
            detail,
        )
    } else if status.is_server_error() {
        // A 5xx is the upstream failing, not an answer about the offer,
        // even when its text names billing ("billing service unavailable").
        ProbeReport::new(
            ProbeOutcome::Unknown,
            None,
            Some("server_error"),
            Some(status.as_u16()),
            detail,
        )
    } else if status == StatusCode::PAYMENT_REQUIRED
        || code.contains("insufficient")
        || code.contains("credit")
        || code.contains("billing")
        || code.contains("payment")
    {
        ProbeReport::with_park_reason(
            ProbeOutcome::Billed,
            None,
            Some(billing_error_class(status, &code)),
            Some(status.as_u16()),
            park_reason_for(status, bytes),
            detail,
        )
    } else if status == StatusCode::NOT_FOUND
        || code.contains("model_not_allowed")
        || code.contains("model_not_granted")
        || code.contains("not_found")
        || code.contains("does not exist")
    {
        ProbeReport::new(
            ProbeOutcome::Unavailable,
            None,
            Some(unavailable_error_class(status, &code)),
            Some(status.as_u16()),
            detail,
        )
    } else {
        ProbeReport::new(
            ProbeOutcome::Unknown,
            None,
            Some("http_error"),
            Some(status.as_u16()),
            detail,
        )
    }
}

/// How a provider's model catalog says a model is free. One variant per
/// distinct signal; providers that share a signal share the parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterKind {
    /// `id` ends with the adapter's free suffix (`:free` or `-free`).
    IdSuffix,
    /// A boolean field is exactly `true` (`isFree`, `is_free`).
    BoolFlag,
    /// `free_tier == true` and `free_allowance.paused != true`.
    FreeTierAllowance,
    /// `pricing.free == true`, unless a positive scalar price vetoes it.
    PricingFree,
    /// Input and output cost are both present and zero.
    CostZero,
    /// A string field equals `free` (`tier`).
    TierFree,
    /// `allowFree == true`, both dollar rates are zero, and the row is not a
    /// decision model.
    AllowFreeZeroCost,
    /// The whole account has a free daily quota and every catalog model
    /// draws on it. Each row's `quota_multiplier` is the rate at which that
    /// model draws the quota down; it is never a paid marker. The free cap,
    /// reset and park point live in the free-limit ledger, not here.
    AccountDailyQuota,
    /// The offer is an account-level free quota judged at request time
    /// (once per day); the catalog carries no per-model signal.
    NoSignal,
}

/// One provider's catalog endpoint and free signal. Pure data: adding a
/// provider means adding a row, not a code path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAdapter {
    /// The provider's table key, the scope of [`KNOWN_MODEL_TIERS`]. Set by
    /// [`provider_table`]; a hand-built adapter has none and the table
    /// decides nothing for it.
    pub provider: &'static str,
    /// Catalog URL; the bearer key is sent when one is given.
    pub url: &'static str,
    pub kind: AdapterKind,
    /// Free id suffix for [`AdapterKind::IdSuffix`].
    pub free_suffix: &'static str,
    /// Boolean field name for [`AdapterKind::BoolFlag`].
    pub flag: &'static str,
    /// Whether `key = None` may read the catalog (public endpoint).
    pub public: bool,
}

const OPENROUTER_SHAPED: AdapterKind = AdapterKind::IdSuffix;

const fn suffix_adapter(
    url: &'static str,
    free_suffix: &'static str,
    public: bool,
) -> ProviderAdapter {
    ProviderAdapter {
        provider: "",
        url,
        kind: OPENROUTER_SHAPED,
        free_suffix,
        flag: "",
        public,
    }
}

const fn flag_adapter(url: &'static str, flag: &'static str, public: bool) -> ProviderAdapter {
    ProviderAdapter {
        provider: "",
        url,
        kind: AdapterKind::BoolFlag,
        free_suffix: "",
        flag,
        public,
    }
}

/// Provider name as accepted by `--scan-free` -> adapter.
pub fn provider_table() -> std::collections::BTreeMap<&'static str, ProviderAdapter> {
    use AdapterKind::*;
    [
        (
            "openrouter",
            suffix_adapter("https://openrouter.ai/api/v1/models", ":free", true),
        ),
        (
            "numes",
            suffix_adapter("https://api.numes.ai/api/v1/models", ":free", false),
        ),
        (
            "orcarouter",
            suffix_adapter("https://api.orcarouter.ai/v1/models", "-free", true),
        ),
        (
            "kilo",
            flag_adapter("https://ai-gateway.kilo.ai/api/v1/models", "isFree", true),
        ),
        (
            "iteracompute",
            flag_adapter("https://api.iteracompute.com/v1/models", "is_free", true),
        ),
        (
            "runcrate",
            ProviderAdapter {
                provider: "runcrate",
                url: "https://api.runcrate.ai/v1/models",
                kind: FreeTierAllowance,
                free_suffix: "",
                flag: "",
                public: true,
            },
        ),
        (
            "kenari",
            ProviderAdapter {
                provider: "kenari",
                url: "https://kenari.id/v1/models",
                kind: PricingFree,
                free_suffix: "",
                flag: "",
                // A public catalog: an anonymous GET of this URL was recorded
                // in tests/fixtures/discovery/README.md (2026-12-12), so a
                // scan reads it keyless and never attaches a key.
                public: true,
            },
        ),
        (
            "respan",
            ProviderAdapter {
                provider: "respan",
                url: "https://api.respan.ai/api/v1/models",
                kind: CostZero,
                free_suffix: "",
                flag: "",
                public: true,
            },
        ),
        (
            "cantrust",
            ProviderAdapter {
                provider: "cantrust",
                url: "https://api.cantrustai.xyz/api/models",
                kind: TierFree,
                free_suffix: "",
                flag: "",
                public: true,
            },
        ),
        (
            "apinex",
            ProviderAdapter {
                provider: "apinex",
                url: "https://apinex.bond/api/public/models",
                kind: AllowFreeZeroCost,
                free_suffix: "",
                flag: "",
                public: true,
            },
        ),
        (
            "100milionseek",
            ProviderAdapter {
                provider: "100milionseek",
                url: "https://100milionseek.top/v1/models",
                // "Free: 100,000,000 tokens per account per day", 00:00 UTC
                // reset; `quota_multiplier` is the deduction rate.
                kind: AccountDailyQuota,
                free_suffix: "",
                flag: "",
                public: false,
            },
        ),
    ]
    .into()
}

/// Error text for a provider without an adapter; names every provider that
/// has one so the operator can pick a valid name.
pub fn unsupported_provider_error(provider: &str) -> String {
    let supported: Vec<&str> = provider_table().keys().copied().collect();
    format!(
        "--scan-free has no adapter for provider {provider:?}; supported providers: {}",
        supported.join(", ")
    )
}

/// One catalog row after applying the provider's free signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRow {
    pub id: String,
    pub verdict: CatalogVerdict,
    /// The free offer's end from provider metadata; `None` is unknown.
    pub free_until: Option<SystemTime>,
    /// The metadata field `free_until` was read from; `None` when unknown.
    pub free_until_source: Option<&'static str>,
    /// The provider says free and the operator's config does not list the
    /// id: a candidate to adopt, never adopted by the scan itself.
    pub adoption_candidate: bool,
    /// For [`AdapterKind::AccountDailyQuota`]: the rate at which this model
    /// draws the account's free quota down (`quota_multiplier`), in
    /// thousandths (0.2 is 200). `None` for every other adapter and when the
    /// row states no usable number.
    pub quota_multiplier_milli: Option<u32>,
}

impl CatalogRow {
    /// Evidence text; an adoption candidate is named as one.
    pub fn evidence(&self) -> &'static str {
        if self.adoption_candidate {
            "adoption candidate"
        } else {
            "in catalog"
        }
    }
}

/// Ids of the `balance_402` park rows in `leg_state` that match no catalog
/// model id. Park rows are keyed by deployment id and the scan does not read
/// the operator's config, so such a row changes no verdict; the operator
/// maps it to a model id. A row whose park has expired is not listed: it is
/// not evidence and needs no mapping.
pub fn unmatched_balance_402_ids(
    leg_state: &llmux_types::LegStateFile,
    rows: &[ScanRow],
    now: SystemTime,
) -> Vec<String> {
    balance_402_answers(leg_state, now)
        .into_iter()
        .map(|answer| answer.id)
        .filter(|id| !rows.iter().any(|row| &row.id == id))
        .collect()
}

/// Mark free rows the operator has not configured as adoption candidates.
/// A free verdict alone is not a candidate once the id is configured;
/// billed and unknown rows never are.
pub fn with_adoption_state(rows: Vec<CatalogRow>, configured: &[String]) -> Vec<CatalogRow> {
    rows.into_iter()
        .map(|mut row| {
            row.adoption_candidate =
                row.verdict == CatalogVerdict::Free && !configured.iter().any(|c| c == &row.id);
            row
        })
        .collect()
}

/// One probe answer to apply to a catalog row: the HTTP status and body the
/// account received for the row's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Balance402Answer {
    /// The catalog id that was probed.
    pub id: String,
    /// The HTTP status of the answer.
    pub status: StatusCode,
    /// The raw body of the answer.
    pub body: Vec<u8>,
}

/// The 402 balance answers recorded in the runtime leg state file
/// (`llmux-leg-state.toml`, #292): one answer per leg row that is `parked`
/// with `reason = "balance_402"` and whose park is still on at `now`. This
/// reads such a row; nothing writes one yet. No code on `main` parks a leg
/// as `balance_402` in that file: it is planned as a separate PR after
/// #301. Until it lands, a real state file holds no `balance_402` row, so
/// `--leg-state` changes no verdict. The scan still sends no probe and
/// needs no new input format.
///
/// A park ends like [`llmux_types::leg_state::park_until`]: a row with a
/// `parked_until` is evidence until that instant and not after it; a row
/// without one is parked until its recovery signal and is always evidence.
///
/// A park row is keyed by deployment id. The scan does not read the
/// operator's config, so a row whose id is not a catalog model id matches
/// nothing; the operator maps it. `--leg-state` names such rows on stderr.
///
/// | Leg state row | Becomes a 402 answer |
/// | --- | --- |
/// | `parked`, `balance_402`, no `parked_until` | yes, for its `id` |
/// | `parked`, `balance_402`, `parked_until` in the future | yes, for its `id` |
/// | `parked`, `balance_402`, `parked_until` already passed | no |
/// | `parked` with any other reason (`subscription_only`, `manual`, ...) | no |
/// | `active` or `candidate`, whatever the reason | no |
pub fn balance_402_answers(
    leg_state: &llmux_types::LegStateFile,
    now: SystemTime,
) -> Vec<Balance402Answer> {
    leg_state
        .leg
        .iter()
        .filter(|row| {
            row.state == llmux_types::LegState::Parked
                && row.reason == Some(llmux_types::ParkReason::Balance402)
                && row.parked_until.is_none_or(|until| now < until)
        })
        .map(|row| Balance402Answer {
            id: row.id.clone(),
            status: StatusCode::PAYMENT_REQUIRED,
            // A body that `park_reason_for` reads as `Balance402`: the row
            // holds the classification, not the provider's text.
            body: br#"{"error":{"message":"insufficient balance"}}"#.to_vec(),
        })
        .collect()
}

/// Apply the account's 402 balance answers to the catalog verdicts. A row the
/// provider marks free is only free if this account can use it for free: a
/// 402 `insufficient_balance` answer on that id says it cannot, so the row is
/// [`CatalogVerdict::Billed`]. Only a row that is free and has such an
/// answer changes. A `tier: "free"` row with no 402 answer stays free, a
/// subscription-only 402 is not balance evidence, and a row that was never
/// free keeps its verdict.
///
/// | Row verdict before | Answer on its id | Verdict after |
/// | --- | --- | --- |
/// | Free | 402, no "subscription" in the text (`Balance402`) | Billed |
/// | Free | 402 mentioning "subscription" (`SubscriptionOnly`) | Free (unchanged) |
/// | Free | any other status, or no answer | Free (unchanged) |
/// | Billed or Unknown | any answer | unchanged |
///
/// A row turned `Billed` here loses its adoption-candidate mark: a billed
/// row is never a candidate, whoever set the mark before.
pub fn with_balance_402(rows: Vec<CatalogRow>, answers: &[Balance402Answer]) -> Vec<CatalogRow> {
    demote_balance_spent(rows, answers).0
}

/// [`with_balance_402`], also returning the ids of the rows it turned from
/// `Free` to `Billed`. A row billed by the catalog itself is not among them,
/// whatever park row carries its id: the marker and the park reason belong
/// to rows the 402 demoted, so both are read from this set and nowhere else.
pub fn demote_balance_spent(
    rows: Vec<CatalogRow>,
    answers: &[Balance402Answer],
) -> (Vec<CatalogRow>, Vec<String>) {
    let balance_spent: Vec<&str> = answers
        .iter()
        .filter(|answer| {
            park_reason_for(answer.status, &answer.body) == Some(ParkReason::Balance402)
        })
        .map(|answer| answer.id.as_str())
        .collect();
    let mut demoted = Vec::new();
    let rows = rows
        .into_iter()
        .map(|mut row| {
            if row.verdict == CatalogVerdict::Free && balance_spent.contains(&row.id.as_str()) {
                row.verdict = CatalogVerdict::Billed;
                // A billed row is never an adoption candidate.
                row.adoption_candidate = false;
                demoted.push(row.id.clone());
            }
            row
        })
        .collect();
    (rows, demoted)
}

fn truthy(value: Option<&Value>) -> Option<bool> {
    match value {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PriceReading {
    Missing,
    Invalid,
    Zero,
    Positive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecimalSign {
    Negative,
    Zero,
    Positive,
}

/// The sign of a decimal number spelling, using only its mantissa. The
/// exponent changes magnitude, never sign, and a mantissa of zero is zero at
/// every exponent. `None` means the spelling is not one decimal number.
fn decimal_sign(text: &str) -> Option<DecimalSign> {
    let bytes = text.as_bytes();
    let mut at = 0;
    let negative = match bytes.first() {
        Some(b'-') => {
            at = 1;
            true
        }
        Some(b'+') => {
            at = 1;
            false
        }
        _ => false,
    };
    let mut digits = 0usize;
    let mut nonzero = false;
    while bytes.get(at).is_some_and(u8::is_ascii_digit) {
        nonzero |= bytes[at] != b'0';
        digits += 1;
        at += 1;
    }
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            nonzero |= bytes[at] != b'0';
            digits += 1;
            at += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent_start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == exponent_start {
            return None;
        }
    }
    if at != bytes.len() {
        return None;
    }
    if !nonzero {
        return Some(DecimalSign::Zero);
    }
    Some(if negative {
        DecimalSign::Negative
    } else {
        DecimalSign::Positive
    })
}

/// Read a decimal string's sign from its preserved spelling. The binary
/// conversion is still the finite/overflow boundary, but a nonzero mantissa
/// does not become zero merely because the exponent underflows `f64`.
fn reading_of_decimal(text: &str) -> PriceReading {
    let Some(sign) = decimal_sign(text) else {
        return PriceReading::Invalid;
    };
    if sign == DecimalSign::Zero {
        return PriceReading::Zero;
    }
    if !text
        .parse::<f64>()
        .ok()
        .is_some_and(|number| number.is_finite())
    {
        return PriceReading::Invalid;
    }
    match sign {
        DecimalSign::Negative => PriceReading::Invalid,
        DecimalSign::Zero => PriceReading::Zero,
        DecimalSign::Positive => PriceReading::Positive,
    }
}

fn price_reading(value: Option<&Value>) -> PriceReading {
    let Some(value) = value else {
        return PriceReading::Missing;
    };
    match value {
        Value::Number(number) => reading_of(number.as_f64()),
        Value::String(text) => reading_of_decimal(text.trim()),
        _ => PriceReading::Invalid,
    }
}

fn reading_of(number: Option<f64>) -> PriceReading {
    match number {
        Some(number) if !number.is_finite() || number < 0.0 => PriceReading::Invalid,
        Some(0.0) => PriceReading::Zero,
        Some(_) => PriceReading::Positive,
        None => PriceReading::Invalid,
    }
}

/// Which JSON type a price field must carry. The Runcrate catalog spells the
/// per-million prices as numbers and the per-token prices as strings; a field
/// of any other type is not the price the provider published, so it is no
/// evidence about that row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PriceJsonKind {
    Number,
    Text,
}

fn typed_price_reading(value: Option<&Value>, kind: PriceJsonKind) -> PriceReading {
    let Some(value) = value else {
        return PriceReading::Missing;
    };
    match (value, kind) {
        (Value::Number(number), PriceJsonKind::Number) => reading_of(number.as_f64()),
        (Value::String(text), PriceJsonKind::Text) => reading_of_decimal(text.trim()),
        _ => PriceReading::Invalid,
    }
}

fn zero(value: Option<&Value>) -> bool {
    price_reading(value) == PriceReading::Zero
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PriceEvidence {
    None,
    Positive,
    Invalid,
}

fn price_value(value: &Value) -> PriceEvidence {
    if matches!(value, Value::Null) {
        return PriceEvidence::None;
    }
    match price_reading(Some(value)) {
        PriceReading::Missing | PriceReading::Zero => PriceEvidence::None,
        PriceReading::Positive => PriceEvidence::Positive,
        PriceReading::Invalid => PriceEvidence::Invalid,
    }
}

fn pricing_cost_evidence(pricing: Option<&Value>) -> PriceEvidence {
    let mut invalid = false;
    let Some(pricing) = pricing else {
        return PriceEvidence::None;
    };
    for key in [
        "input",
        "output",
        "prompt",
        "completion",
        "cache_read",
        "cache_write",
    ] {
        match pricing.get(key).map(price_value) {
            Some(PriceEvidence::Positive) => return PriceEvidence::Positive,
            Some(PriceEvidence::Invalid) => invalid = true,
            _ => {}
        }
    }
    if invalid {
        PriceEvidence::Invalid
    } else {
        PriceEvidence::None
    }
}

fn price_pair_verdict(input: PriceReading, output: PriceReading) -> CatalogVerdict {
    match (input, output) {
        (PriceReading::Zero, PriceReading::Zero) => CatalogVerdict::Free,
        (
            PriceReading::Zero | PriceReading::Positive,
            PriceReading::Zero | PriceReading::Positive,
        ) => CatalogVerdict::Billed,
        _ => CatalogVerdict::Unknown,
    }
}

/// Model rows of any known envelope: `data` (OpenRouter, Kilo, Respan,
/// OrcaRouter, Iteracompute), `models` (CanTrust, Apinex), or a bare list.
/// `None` only when the body is not one of those shapes; an empty list is
/// a known shape with no models.
fn model_rows(body: &Value) -> Option<Vec<&Value>> {
    match body {
        Value::Array(rows) => Some(rows.iter().collect()),
        Value::Object(_) => body
            .get("data")
            .or_else(|| body.get("models"))
            .and_then(Value::as_array)
            .map(|rows| rows.iter().collect()),
        _ => None,
    }
}

/// Rows that carry a usable string `id`; a row without one is skipped.
fn catalog_rows(body: &Value) -> Option<Vec<&Value>> {
    let rows = model_rows(body)?;
    Some(
        rows.into_iter()
            .filter(|row| {
                row.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.chars().any(|c| !c.is_whitespace()))
            })
            .collect(),
    )
}

/// `free/<id>` ids whose non-free twin in the same catalog is tagged
/// `decision`: chat completions rejects them, so they are not free chat.
fn decision_twins(rows: &[&Value]) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            row.get("tags")
                .and_then(Value::as_array)
                .is_some_and(|tags| tags.iter().any(|t| t == "decision"))
        })
        .filter_map(|row| row.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn classify_row(row: &Value, adapter: &ProviderAdapter, decisions: &[String]) -> CatalogVerdict {
    let id = row.get("id").and_then(Value::as_str).unwrap_or("");
    // A class the provider's own metadata settles outranks the catalog
    // signal: the row may still be advertised free after its price or plan
    // changed.
    if let Some(known) = known_model_tier(adapter.provider, id) {
        return known;
    }
    match adapter.kind {
        AdapterKind::IdSuffix => {
            if id.ends_with(adapter.free_suffix) {
                CatalogVerdict::Free
            } else {
                CatalogVerdict::Billed
            }
        }
        AdapterKind::BoolFlag => match truthy(row.get(adapter.flag)) {
            Some(true) => CatalogVerdict::Free,
            Some(false) => CatalogVerdict::Billed,
            None => CatalogVerdict::Unknown,
        },
        AdapterKind::FreeTierAllowance => match row.get("free_tier") {
            // A marker that is present speaks for itself; a marker of the
            // wrong type is not evidence, even when a price exists.
            Some(_) => match truthy(row.get("free_tier")) {
                Some(true)
                    if truthy(row.get("free_allowance").and_then(|a| a.get("paused")))
                        == Some(true) =>
                {
                    CatalogVerdict::Billed
                }
                Some(true) => CatalogVerdict::Free,
                Some(false) => CatalogVerdict::Billed,
                None => CatalogVerdict::Unknown,
            },
            // The provider removed the marker (2026-12-12) and left the
            // price pairs as the only signal: both zero is the free offer,
            // any valid positive price is billing, and missing or invalid
            // evidence is unknown.
            None => {
                let pricing = row.get("pricing");
                let million = price_pair_verdict(
                    typed_price_reading(
                        pricing.and_then(|p| p.get("input")),
                        PriceJsonKind::Number,
                    ),
                    typed_price_reading(
                        pricing.and_then(|p| p.get("output")),
                        PriceJsonKind::Number,
                    ),
                );
                let token = price_pair_verdict(
                    typed_price_reading(pricing.and_then(|p| p.get("prompt")), PriceJsonKind::Text),
                    typed_price_reading(
                        pricing.and_then(|p| p.get("completion")),
                        PriceJsonKind::Text,
                    ),
                );
                if million == CatalogVerdict::Unknown || token == CatalogVerdict::Unknown {
                    CatalogVerdict::Unknown
                } else if million == CatalogVerdict::Free && token == CatalogVerdict::Free {
                    CatalogVerdict::Free
                } else {
                    CatalogVerdict::Billed
                }
            }
        },
        AdapterKind::PricingFree => {
            let pricing = row.get("pricing");
            let free = truthy(pricing.and_then(|p| p.get("free")));
            match (free, pricing_cost_evidence(pricing)) {
                (_, PriceEvidence::Positive) => CatalogVerdict::Billed,
                (Some(false), _) => CatalogVerdict::Billed,
                (_, PriceEvidence::Invalid) => CatalogVerdict::Unknown,
                (Some(true), _) => CatalogVerdict::Free,
                _ => CatalogVerdict::Unknown,
            }
        }
        AdapterKind::CostZero => {
            let pricing = row.get("pricing");
            let input = pricing.and_then(|p| p.get("input_cost"));
            let output = pricing.and_then(|p| p.get("output_cost"));
            if input.is_some() && output.is_some() && zero(input) && zero(output) {
                CatalogVerdict::Free
            } else if input.is_some() && output.is_some() {
                CatalogVerdict::Billed
            } else {
                CatalogVerdict::Unknown
            }
        }
        AdapterKind::TierFree => match row.get("tier").and_then(Value::as_str) {
            Some("free") => CatalogVerdict::Free,
            Some(_) => CatalogVerdict::Billed,
            None => CatalogVerdict::Unknown,
        },
        AdapterKind::AllowFreeZeroCost => {
            let allow = truthy(row.get("allowFree"));
            let input = row.get("dollarsPer1M");
            let output = row.get("outputDollarsPer1M");
            // The signal is incomplete: neither free nor billed.
            if allow.is_none() || input.is_none() || output.is_none() {
                return CatalogVerdict::Unknown;
            }
            if allow != Some(true) || !zero(input) || !zero(output) {
                return CatalogVerdict::Billed;
            }
            let twin = id.strip_prefix("free/").unwrap_or(id);
            if decisions.contains(&twin.to_string()) {
                return CatalogVerdict::Billed;
            }
            CatalogVerdict::Free
        }
        // Every model of the account draws on the one free daily quota, so
        // the verdict does not depend on the row; the multiplier only says
        // how fast. A row that states no usable multiplier is still free.
        AdapterKind::AccountDailyQuota => CatalogVerdict::Free,
        AdapterKind::NoSignal => CatalogVerdict::Unknown,
    }
}

/// A usable quota deduction rate in thousandths: a finite number greater
/// than zero. A missing, boolean, zero or negative value states nothing and
/// is `None`. The row is `Eq`, so the rate is an integer, not a float.
fn quota_rate_milli(value: &Value) -> Option<u32> {
    let rate = value
        .as_f64()
        .filter(|rate| rate.is_finite() && *rate > 0.0)?;
    // Round half away from zero so 0.2 is 200, not 199. A positive rate
    // too small to round to one thousandth (0.0004) states no usable
    // rate: `None`, never `Some(0)`.
    let milli = (rate * 1_000.0).round();
    if milli < 1.0 {
        return None;
    }
    u32::try_from(milli as i64).ok()
}

/// Apply `adapter`'s free signal to a model catalog. `None` means the body
/// is not a model catalog at all (the caller logs the shape); `Some` rows
/// carry one entry per distinct string id.
pub fn classify_catalog(body: &Value, adapter: &ProviderAdapter) -> Vec<CatalogRow> {
    let Some(rows) = catalog_rows(body) else {
        return Vec::new();
    };
    let decisions = decision_twins(&rows);
    let mut out: Vec<CatalogRow> = Vec::new();
    for row in rows {
        let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
        if out.iter().any(|r| r.id == id) {
            continue;
        }
        // One reader for the free end date: it also knows `promo_ends_at`
        // and the `pricing` envelope, and names the field it came from.
        let free = free_until_from_metadata(row);
        out.push(CatalogRow {
            id: id.to_string(),
            verdict: classify_row(row, adapter, &decisions),
            free_until: free.map(|seen| seen.free_until),
            free_until_source: free.map(|seen| seen.source),
            adoption_candidate: false,
            quota_multiplier_milli: (adapter.kind == AdapterKind::AccountDailyQuota)
                .then(|| row.get("quota_multiplier").and_then(quota_rate_milli))
                .flatten(),
        });
    }
    out
}

/// Whether `body` is a model catalog of a known envelope at all.
pub fn is_catalog_shape(body: &Value) -> bool {
    model_rows(body).is_some()
}

/// Host of a catalog URL without its query, so a key in the query string
/// is never logged.
fn url_host(url: &str) -> &str {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme)
}

/// Log line for a response whose shape the adapter does not know: names the
/// provider, the host, and the top-level JSON keys — never the key or body.
pub fn unknown_shape_note(provider: &str, url: &str, body: &Value) -> String {
    let keys: Vec<&str> = match body {
        Value::Object(map) => map.keys().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    let kind = match body {
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        _ => "scalar",
    };
    format!(
        "discovery: provider {provider} host {} returned an unknown shape ({kind}, keys [{}]); verdict unknown",
        url_host(url),
        keys.join(", ")
    )
}

/// Whether a recognizable catalog envelope says the rows continue on
/// another page. The adapter contract is exactly one metadata GET, so such
/// a response is not a complete catalog: absence from page one is unknown,
/// never evidence that the provider removed a model.
fn catalog_page_is_incomplete(body: &Value) -> bool {
    let Some(rows) = model_rows(body) else {
        return false;
    };
    let Some(object) = body.as_object() else {
        return false;
    };
    if object
        .get("total_count")
        .and_then(Value::as_u64)
        .is_some_and(|total| total as usize > rows.len())
    {
        return true;
    }
    fn present(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(present) => *present,
            Value::String(text) => !text.trim().is_empty(),
            Value::Number(_) => true,
            Value::Array(values) => !values.is_empty(),
            Value::Object(values) => !values.is_empty(),
        }
    }
    fn continuation(map: &serde_json::Map<String, Value>) -> bool {
        map.get("has_more") == Some(&Value::Bool(true))
            || ["next", "next_page", "next_cursor", "continuation"]
                .iter()
                .any(|key| map.get(*key).is_some_and(present))
    }
    continuation(object)
        || ["links", "pagination", "meta"]
            .iter()
            .filter_map(|key| object.get(*key).and_then(Value::as_object))
            .any(continuation)
}

/// Log line for a catalog whose own envelope says this page is incomplete.
/// The scan does not follow page two because the adapter contract bounds
/// the read to one metadata GET; the writing caller must fail instead.
pub fn partial_catalog_note(provider: &str, url: &str) -> String {
    format!(
        "discovery: provider {provider} host {} returned a partial catalog (pagination continues); verdict unknown",
        url_host(url)
    )
}

fn empty_catalog_note(provider: &str, url: &str) -> String {
    format!(
        "discovery: provider {provider} host {} returned an empty catalog; verdict unknown",
        url_host(url)
    )
}

/// Where a free offer's end date came from in provider metadata: the
/// instant plus the field it was read from, so a report can say both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeUntil {
    pub free_until: SystemTime,
    pub source: &'static str,
}

/// Metadata field names providers use for a free offer's end date, in the
/// order they are tried. A date in any of them is the offer's end; a model
/// with none is unknown, never assumed open-ended.
const FREE_UNTIL_FIELDS: &[&str] = &["expiration_date", "retires_on", "promo_ends_at"];

/// The free offer's end from one provider model entry, or `None` when the
/// entry carries no readable date. Unparseable values are unknown too: a
/// wrong date would park a live leg or keep a dead one.
pub fn free_until_from_metadata(entry: &Value) -> Option<FreeUntil> {
    let direct = FREE_UNTIL_FIELDS.iter().find_map(|field| {
        entry
            .get(field)
            .and_then(parse_provider_date)
            .map(|free_until| FreeUntil {
                free_until,
                source: field,
            })
    });
    direct.or_else(|| {
        entry.get("pricing").and_then(|pricing| {
            FREE_UNTIL_FIELDS.iter().find_map(|field| {
                pricing
                    .get(field)
                    .and_then(parse_provider_date)
                    .map(|free_until| FreeUntil {
                        free_until,
                        source: match *field {
                            "expiration_date" => "pricing.expiration_date",
                            "retires_on" => "pricing.retires_on",
                            _ => "pricing.promo_ends_at",
                        },
                    })
            })
        })
    })
}

/// Provider dates arrive as RFC 3339 (`2026-12-11T00:00:00Z`), a bare day
/// (`2026-12-11`, meaning 00:00:00 UTC that day) or a bare epoch count.
/// Anything else is not a date this code can act on.
fn parse_provider_date(value: &Value) -> Option<SystemTime> {
    if let Some(secs) = value.as_u64() {
        return (secs <= i64::MAX as u64)
            .then(|| SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = OffsetDateTime::parse(text, &Rfc3339).ok().or_else(|| {
        time::Date::parse(
            text,
            &time::macros::format_description!("[year]-[month]-[day]"),
        )
        .ok()
        .map(|date| date.midnight().assume_utc())
    })?;
    unix_time(parsed)
}

fn unix_time(stamp: OffsetDateTime) -> Option<SystemTime> {
    let nanos = stamp.unix_timestamp_nanos();
    if nanos < 0 {
        return None;
    }
    Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos.min(u64::MAX as i128) as u64))
}

/// How one capacity ref's free end changed between two observations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreeUntilChange {
    Added(SystemTime),
    Extended { from: SystemTime, to: SystemTime },
    Shortened { from: SystemTime, to: SystemTime },
    Removed(SystemTime),
}

/// Compare the previously observed free end of one capacity ref with the
/// current one. Empty when nothing changed, including when both are unknown.
pub fn diff_free_until(
    previous: Option<SystemTime>,
    observed: Option<SystemTime>,
) -> Vec<FreeUntilChange> {
    match (previous, observed) {
        (None, Some(to)) => vec![FreeUntilChange::Added(to)],
        (Some(from), Some(to)) if from < to => vec![FreeUntilChange::Extended { from, to }],
        (Some(from), Some(to)) if from > to => vec![FreeUntilChange::Shortened { from, to }],
        (Some(from), None) => vec![FreeUntilChange::Removed(from)],
        _ => Vec::new(),
    }
}

/// How a provider's free id set changed between two observations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreeIdsChange {
    /// A free id the previous observation did not list.
    Added(String),
    /// A free id the previous observation listed and this one does not:
    /// the signal that an existing free leg is gone (park, `gone`), and a
    /// recovery when the id comes back.
    Removed(String),
}

/// Compare the free ids of two observations of one provider's catalog.
/// Order follows the inputs; duplicates are ignored.
pub fn diff_free_ids(previous: &[String], observed: &[String]) -> Vec<FreeIdsChange> {
    let mut out = Vec::new();
    for id in observed {
        if !previous.iter().any(|p| p == id)
            && !out
                .iter()
                .any(|c| matches!(c, FreeIdsChange::Added(a) if a == id))
        {
            out.push(FreeIdsChange::Added(id.clone()));
        }
    }
    for id in previous {
        if !observed.iter().any(|o| o == id)
            && !out
                .iter()
                .any(|c| matches!(c, FreeIdsChange::Removed(r) if r == id))
        {
            out.push(FreeIdsChange::Removed(id.clone()));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanRow {
    pub id: String,
    pub evidence: String,
    /// Whether the id is already in the provider's reviewed free map.
    pub listed: bool,
    /// `None` when no key was given — candidates stay unverified.
    pub verdict: Option<ProbeVerdict>,
    /// Why a billed probe parks the leg (a 402); `None` for any other
    /// answer. Kept apart from `verdict` so the printed line can name the
    /// reason without changing the verdict.
    pub park_reason: Option<ParkReason>,
    /// When the provider said this offer stops being free; `None` is unknown.
    pub free_until: Option<SystemTime>,
    /// The metadata field `free_until` was read from; `None` when unknown.
    pub free_until_source: Option<&'static str>,
    /// [`CatalogRow::quota_multiplier_milli`]: the rate at which a free row
    /// draws an account's daily free quota down, in thousandths.
    pub quota_multiplier_milli: Option<u32>,
}

/// A metadata GET can fail before any provider request (for example a
/// malformed key makes the bearer header impossible to build), or after the
/// provider/read boundary. The caller must not relabel the first kind as a
/// catalog outage.
enum FetchTextError {
    Usage(String),
    Read(String),
}

impl FetchTextError {
    fn into_message(self) -> String {
        match self {
            Self::Usage(message) | Self::Read(message) => message,
        }
    }
}

fn scan_fetch_text_error(provider: &str, error: FetchTextError) -> ScanError {
    match error {
        FetchTextError::Usage(message) => {
            ScanError::Usage(format!("scan-free {provider}: {message}"))
        }
        FetchTextError::Read(message) => {
            ScanError::ProviderRead(format!("scan-free {provider}: {message}"))
        }
    }
}

async fn fetch_text(client: &HttpClient, url: &str) -> Result<String, FetchTextError> {
    fetch_text_with_key(client, url, None).await
}

async fn fetch_text_with_key(
    client: &HttpClient,
    url: &str,
    key: Option<&str>,
) -> Result<String, FetchTextError> {
    let fetch = async {
        let request = with_headers(
            Request::get(url).header("user-agent", "llmux-free-scan"),
            &HeaderMap::new(),
            key,
            Full::new(Bytes::new()),
        )
        .map_err(|error| FetchTextError::Usage(format!("GET {url}: {error}")))?;
        let response = client
            .request(request)
            .await
            .map_err(|error| FetchTextError::Read(error.to_string()))?;
        let status = response.status();
        let bytes = Limited::new(response.into_body(), MAX_PAGE_BODY)
            .collect()
            .await
            .map(|c| c.to_bytes())
            .map_err(|error| FetchTextError::Read(error.to_string()))?;
        Ok::<_, FetchTextError>((status, bytes))
    };
    let (status, bytes) = tokio::time::timeout(PAGE_TIMEOUT, fetch)
        .await
        .map_err(|_| {
            FetchTextError::Read(format!("GET {url}: timed out after {PAGE_TIMEOUT:?}"))
        })??;
    if !status.is_success() {
        return Err(FetchTextError::Read(format!("GET {url}: {status}")));
    }
    String::from_utf8(bytes.to_vec()).map_err(|error| FetchTextError::Read(error.to_string()))
}

/// One provider's discovery plan: where candidates come from and where
/// probes go. New providers add a variant plus an adapter function.
pub enum ScanPlan {
    Experlabs {
        page: String,
        base: String,
        /// Read account and plan metadata only. No promotion probe or
        /// chat-completion request is made on this path.
        metadata_only: bool,
    },
    /// One metadata GET classified by the provider's own free signal.
    /// No chat completion is ever sent on this path.
    Catalog {
        provider: &'static str,
        adapter: ProviderAdapter,
        url: String,
        /// Text of the runtime leg state file the operator gave with
        /// `--leg-state`; `None` when none was given. Until a writer for
        /// `balance_402` rows lands (after #301), the file has none and this
        /// changes no verdict.
        leg_state: Option<String>,
    },
}

/// Why one scan plan could not produce usable rows. `Usage` is a local
/// input error before the provider read; `ProviderRead` means the provider
/// evidence itself could not be fetched or decoded, so absence of rows is
/// never evidence that models went away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanError {
    Usage(String),
    ProviderRead(String),
}

impl ScanError {
    pub fn is_provider_read(&self) -> bool {
        matches!(self, Self::ProviderRead(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Usage(message) | Self::ProviderRead(message) => message,
        }
    }
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ScanError {}

impl ScanPlan {
    /// Give the plan the text of the runtime leg state file. Its `parked`
    /// `balance_402` rows become 402 answers for the catalog scan. No code
    /// writes such a row yet (planned after #301), so today there are none.
    pub fn with_leg_state(&mut self, leg_state: &str) -> &mut Self {
        if let Self::Catalog {
            leg_state: slot, ..
        } = self
        {
            *slot = Some(leg_state.to_string());
        }
        self
    }

    /// Whether the scan reads only a selection of the provider's catalog
    /// (Experlabs' promotion page). A missing id in such a scan is unknown,
    /// never evidence that the provider removed it.
    pub fn is_partial_catalog(&self) -> bool {
        matches!(self, Self::Experlabs { .. })
    }

    /// Whether this Experiential scan is the metadata-only entitlement read.
    pub fn is_experlabs_metadata_only(&self) -> bool {
        matches!(
            self,
            Self::Experlabs {
                metadata_only: true,
                ..
            }
        )
    }

    pub async fn run(
        &self,
        client: &HttpClient,
        key: Option<&str>,
        known: &[String],
    ) -> Result<Vec<ScanRow>, ScanError> {
        self.run_reported(client, key, known)
            .await
            .map(|(rows, _)| rows)
    }

    /// `run`, and also the note of a catalog the scan could not read. Such
    /// a note means the rows are empty because nothing could be read, not
    /// because the provider lists nothing: the caller that writes a state
    /// file from the rows must treat it as a failure.
    pub async fn run_reported(
        &self,
        client: &HttpClient,
        key: Option<&str>,
        known: &[String],
    ) -> Result<(Vec<ScanRow>, Option<String>), ScanError> {
        match self {
            Self::Experlabs {
                page,
                base,
                metadata_only,
            } => {
                if *metadata_only {
                    scan_experlabs_bare_flash_entitlement(client, base, key, known)
                        .await
                        .map(|rows| (rows, None))
                } else {
                    scan_experlabs(client, page, base, key, known)
                        .await
                        .map(|rows| (rows, None))
                }
            }
            Self::Catalog {
                provider,
                adapter,
                url,
                leg_state,
            } => {
                let answers = leg_state
                    .as_deref()
                    .and_then(|text| llmux_types::LegStateFile::parse(text).ok())
                    .map(|(file, _)| balance_402_answers(&file, SystemTime::now()));
                scan_catalog(
                    client,
                    provider,
                    adapter,
                    url,
                    key,
                    known,
                    answers.as_deref(),
                )
                .await
            }
        }
    }
}

/// End of the JSON number token starting at `start`, or `start` when the
/// bytes do not begin with the JSON number grammar. The caller copies invalid
/// bytes unchanged so serde_json remains the JSON validator.
fn json_number_end(bytes: &[u8], start: usize) -> usize {
    let mut at = start;
    if bytes.get(at) == Some(&b'-') {
        at += 1;
    }
    match bytes.get(at) {
        Some(b'0') => at += 1,
        Some(byte) if byte.is_ascii_digit() => {
            while bytes.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
        }
        _ => return start,
    }
    if bytes.get(at) == Some(&b'.') {
        let fraction_start = at + 1;
        at = fraction_start;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == fraction_start {
            return start;
        }
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        let exponent_mark = at;
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent_start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == exponent_start {
            return exponent_mark;
        }
    }
    at
}

/// The leaf key names whose value the adapters read as price evidence: the
/// per-million and per-token prices, cache prices, the shared cost-zero pair,
/// and the allow-free-zero-cost dollar rates. A number under any other key is
/// metadata, and its existing typed reading must not change.
const PRICE_EVIDENCE_KEYS: &[&str] = &[
    "input",
    "output",
    "prompt",
    "completion",
    "cache_read",
    "cache_write",
    "input_cost",
    "output_cost",
    "dollarsPer1M",
    "outputDollarsPer1M",
];

/// Whether the number at `start` is the direct value of a price-evidence
/// key. Looks back over the `"key" :` that immediately owns the number, so a
/// rewrite never reaches a date, tier, or other metadata field.
fn price_evidence_owner(bytes: &[u8], start: usize) -> bool {
    let mut at = start;
    while at > 0 && bytes[at - 1].is_ascii_whitespace() {
        at -= 1;
    }
    if at == 0 || bytes[at - 1] != b':' {
        return false;
    }
    at -= 1;
    while at > 0 && bytes[at - 1].is_ascii_whitespace() {
        at -= 1;
    }
    if at == 0 || bytes[at - 1] != b'"' {
        return false;
    }
    let key_end = at - 1;
    let mut key_start = key_end;
    while key_start > 0 {
        key_start -= 1;
        if bytes[key_start] == b'"' && (key_start == 0 || bytes[key_start - 1] != b'\\') {
            break;
        }
    }
    if key_start >= key_end {
        return false;
    }
    let key = &bytes[key_start + 1..key_end];
    // A key with no escape is compared as written. serde_json decodes the
    // escapes of a key before an adapter reads its value, so `in\u0070ut`
    // names the price key `input`; comparing raw bytes would miss it and leave
    // a tiny positive price as the binary zero the type reads as free.
    if !key.contains(&b'\\') {
        return PRICE_EVIDENCE_KEYS
            .iter()
            .any(|candidate| candidate.as_bytes() == key);
    }
    let Some(decoded) = decode_json_key(key) else {
        return false;
    };
    PRICE_EVIDENCE_KEYS
        .iter()
        .any(|candidate| candidate.as_bytes() == decoded.as_slice())
}

/// Decode the JSON string escapes of a key token. Every escape serde_json
/// accepts is decoded, including a `\uXXXX` surrogate pair; a truncated or
/// invalid escape returns `None`, which is not price evidence. The number then
/// keeps its spelling, the body stays for serde_json to reject, and the scan
/// fails before it can change any leg state.
fn decode_json_key(key: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(key.len());
    let mut at = 0;
    while at < key.len() {
        let byte = key[at];
        if byte != b'\\' {
            out.push(byte);
            at += 1;
            continue;
        }
        at += 1;
        let escape = *key.get(at)?;
        at += 1;
        match escape {
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => {
                let unit = json_hex4(key, at)?;
                at += 4;
                let scalar = if (0xD800..0xDC00).contains(&unit) {
                    // A high surrogate must pair with a following low
                    // surrogate; anything else is not a JSON string.
                    if key.get(at..at + 2)? != b"\\u" {
                        return None;
                    }
                    at += 2;
                    let low = json_hex4(key, at)?;
                    if !(0xDC00..0xE000).contains(&low) {
                        return None;
                    }
                    at += 4;
                    0x10000 + (unit - 0xD800) * 0x400 + (low - 0xDC00)
                } else if (0xDC00..0xE000).contains(&unit) {
                    return None;
                } else {
                    unit
                };
                out.extend_from_slice(char::from_u32(scalar)?.to_string().as_bytes());
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Read the four hex digits of a `\uXXXX` escape body.
fn json_hex4(key: &[u8], at: usize) -> Option<u32> {
    let hex = key.get(at..at + 4)?;
    let mut code = 0u32;
    for byte in hex {
        code = code * 16 + (*byte as char).to_digit(16)?;
    }
    Some(code)
}

/// Rewrite only the price-evidence JSON number spellings binary conversion
/// cannot represent faithfully. A nonzero decimal that underflows to zero
/// becomes the least significant nonzero sign evidence the classifier needs;
/// a nonzero decimal that overflows becomes its quoted spelling so price
/// readers classify it as invalid rather than positive. A zero mantissa is
/// zero at every exponent in binary, so it is copied unchanged. Ordinary
/// numbers are copied byte for byte.
fn rewrite_json_number(token: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(token) else {
        return token.to_vec();
    };
    let Some(sign) = decimal_sign(text) else {
        return token.to_vec();
    };
    if sign == DecimalSign::Zero {
        return token.to_vec();
    }
    let Ok(number) = text.parse::<f64>() else {
        return token.to_vec();
    };
    if number == 0.0 {
        return if sign == DecimalSign::Negative {
            b"-1e-308".to_vec()
        } else {
            b"1e-308".to_vec()
        };
    }
    if !number.is_finite() {
        let mut quoted = Vec::with_capacity(token.len() + 2);
        quoted.push(b'"');
        quoted.extend_from_slice(token);
        quoted.push(b'"');
        return quoted;
    }
    token.to_vec()
}

/// Preserve decimal signs of price evidence at the catalog boundary before
/// serde_json reduces numbers to binary floating point. Only a number that is
/// the value of a price-evidence key, and that ends at a JSON value delimiter,
/// may be rewritten: a malformed spelling stays malformed so the body fails
/// JSON parsing, and unrelated metadata keeps its existing typed reading.
fn preserve_json_decimal_signs(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let mut in_string = false;
    while at < bytes.len() {
        let byte = bytes[at];
        if in_string {
            out.push(byte);
            at += 1;
            if byte == b'\\' {
                if at < bytes.len() {
                    out.push(bytes[at]);
                    at += 1;
                }
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(byte);
            at += 1;
            continue;
        }
        if byte == b'-' || byte.is_ascii_digit() {
            let end = json_number_end(bytes, at);
            if end > at {
                let terminated = matches!(bytes.get(end), None | Some(b',' | b'}' | b']'))
                    || bytes.get(end).is_some_and(u8::is_ascii_whitespace);
                if terminated && price_evidence_owner(bytes, at) {
                    out.extend_from_slice(&rewrite_json_number(&bytes[at..end]));
                } else {
                    out.extend_from_slice(&bytes[at..end]);
                }
                at = end;
                continue;
            }
        }
        out.push(byte);
        at += 1;
    }
    out
}

/// Read one provider's model catalog with its real key and decide each row
/// from the provider's own free signal. A public endpoint is read without
/// the key; a key-only endpoint refuses to run keyless rather than sending
/// an anonymous request that would 401. A response of an unknown shape is
/// no rows and the note of it, in that order: a failed read is told apart
/// from a catalog that lists nothing. The note names the host and the
/// top-level keys, never the key or the body.
pub async fn scan_catalog(
    client: &HttpClient,
    provider: &'static str,
    adapter: &ProviderAdapter,
    url: &str,
    key: Option<&str>,
    known: &[String],
    // `Some(answers)` when the operator gave a leg state file (possibly
    // holding no balance park); `None` when no file was given.
    balance_402: Option<&[Balance402Answer]>,
) -> Result<(Vec<ScanRow>, Option<String>), ScanError> {
    if key.is_none() && !adapter.public {
        return Err(ScanError::Usage(format!(
            "--scan-free {provider} needs --scan-key-file: its catalog is not public"
        )));
    }
    // The same https-or-loopback rule as the probe: the key rides the
    // Authorization header and must never leave on a plaintext channel.
    match url.parse::<Uri>() {
        Ok(uri) if is_https_or_loopback_http(&uri) => {}
        _ => {
            return Err(ScanError::Usage(format!(
                "GET {provider} catalog: url must be https or loopback http: {url}"
            )));
        }
    }
    let fetch = async {
        let builder = Request::get(url).header("user-agent", "llmux-free-scan");
        // A public catalog is read anonymously even when a key was given:
        // the key is sent only where the catalog needs it.
        let key = key.filter(|_| !adapter.public);
        let request = with_headers(builder, &HeaderMap::new(), key, Full::new(Bytes::new()))
            .map_err(|e| {
                ScanError::Usage(format!(
                    "scan-free {provider}: could not build GET {url}: {e}"
                ))
            })?;
        let response = client.request(request).await.map_err(|e| {
            ScanError::ProviderRead(format!("scan-free {provider}: GET {url}: {e}"))
        })?;
        let status = response.status();
        let bytes = Limited::new(response.into_body(), MAX_PAGE_BODY)
            .collect()
            .await
            .map(|c| c.to_bytes())
            .map_err(|e| {
                ScanError::ProviderRead(format!("scan-free {provider}: GET {url}: {e}"))
            })?;
        Ok::<_, ScanError>((status, bytes))
    };
    let (status, bytes) = tokio::time::timeout(PAGE_TIMEOUT, fetch)
        .await
        .map_err(|_| {
            ScanError::ProviderRead(format!(
                "scan-free {provider}: GET {url}: timed out after {PAGE_TIMEOUT:?}"
            ))
        })??;
    if !status.is_success() {
        // Keep the form `is_rate_limited` reads: the status ends the line.
        return Err(ScanError::ProviderRead(format!(
            "scan-free {provider}: GET {url}: {}",
            status.as_u16()
        )));
    }
    let bytes = preserve_json_decimal_signs(&bytes);
    let body = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
        ScanError::ProviderRead(format!(
            "discovery: provider {provider} host {} returned non-JSON ({}); verdict unknown",
            url_host(url),
            status.as_u16()
        ))
    })?;
    if !is_catalog_shape(&body) {
        // Nothing recognisable: a failed read, not an empty catalog. The
        // note is returned with no rows so that no caller mistakes it for
        // evidence that the provider lists nothing.
        return Ok((Vec::new(), Some(unknown_shape_note(provider, url, &body))));
    }
    if catalog_page_is_incomplete(&body) {
        return Ok((Vec::new(), Some(partial_catalog_note(provider, url))));
    }
    let catalog_rows = classify_catalog(&body, adapter);
    if catalog_rows.is_empty() {
        return Ok((Vec::new(), Some(empty_catalog_note(provider, url))));
    }
    let rows = with_adoption_state(catalog_rows, known);
    // The rows the 402 answers demote, by id: the balance marker and the
    // park reason are read from this set alone, so a row the catalog itself
    // bills never carries them.
    let (rows, demoted) = match balance_402 {
        Some(answers) => demote_balance_spent(rows, answers),
        // No leg state file: the free verdicts carry no balance evidence.
        None => (rows, Vec::new()),
    };
    Ok((
        rows.into_iter()
            .map(|row| {
                let balance_spent = demoted.iter().any(|id| id == &row.id);
                let mut evidence =
                    format!("{provider} catalog {:?} {}", adapter.kind, row.evidence());
                if let Some(until) = row.free_until {
                    evidence.push_str(&format!(
                        " free_until={} ({})",
                        crate::verify_free::rfc3339(until),
                        row.free_until_source.unwrap_or("?")
                    ));
                }
                // A free row with no balance evidence for its id says so, whether
                // the operator gave no leg state file or one without a
                // `balance_402` park for that id.
                if balance_spent {
                    evidence.push_str(" leg state: parked balance_402");
                } else if row.verdict == CatalogVerdict::Free {
                    evidence.push_str(" no-402-evidence");
                }
                ScanRow {
                    listed: known.iter().any(|k| k == &row.id),
                    id: row.id,
                    park_reason: balance_spent.then_some(ParkReason::Balance402),
                    free_until: row.free_until,
                    free_until_source: row.free_until_source,
                    quota_multiplier_milli: row.quota_multiplier_milli,
                    evidence,
                    verdict: Some(match row.verdict {
                        CatalogVerdict::Free => ProbeVerdict::Free,
                        CatalogVerdict::Billed => ProbeVerdict::Billed,
                        // Not a free advertisement and not a park: reported as
                        // unknown to the scan, with the class in the evidence.
                        CatalogVerdict::SubscriptionOnly => ProbeVerdict::Unknown(
                            "subscription only (provider metadata)".to_string(),
                        ),
                        CatalogVerdict::Unknown => {
                            ProbeVerdict::Unknown(NO_FREE_SIGNAL_IN_CATALOG.to_string())
                        }
                    }),
                }
            })
            .collect(),
        None,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ExperlabsPlanTier {
    Free,
    Pro,
    Max,
    Ultra,
}

impl ExperlabsPlanTier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Pro => "pro",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

struct ExperlabsAccountEntitlement {
    plan: ExperlabsPlanTier,
    free_core_models: BTreeSet<String>,
}

#[derive(Clone, Copy)]
struct ExperlabsPlanDiscount {
    free: f64,
    pro: f64,
    max: f64,
    ultra: f64,
}

impl ExperlabsPlanDiscount {
    fn for_plan(self, plan: ExperlabsPlanTier) -> f64 {
        match plan {
            ExperlabsPlanTier::Free => self.free,
            ExperlabsPlanTier::Pro => self.pro,
            ExperlabsPlanTier::Max => self.max,
            ExperlabsPlanTier::Ultra => self.ultra,
        }
    }
}

#[derive(serde::Deserialize)]
struct ExperlabsCreditsBody {
    data: ExperlabsCreditsData,
}

#[derive(serde::Deserialize)]
struct ExperlabsCreditsData {
    plan: ExperlabsCreditsPlan,
}

#[derive(serde::Deserialize)]
struct ExperlabsCreditsPlan {
    tier: ExperlabsPlanTier,
    free_core: ExperlabsFreeCore,
}

#[derive(serde::Deserialize)]
struct ExperlabsFreeCore {
    models: Vec<ExperlabsFreeCoreModel>,
}

#[derive(serde::Deserialize)]
struct ExperlabsFreeCoreModel {
    slug: String,
}

#[derive(serde::Deserialize)]
struct ExperlabsPlanDiscountsBody {
    models: Vec<ExperlabsPlanDiscountRow>,
}

#[derive(serde::Deserialize)]
struct ExperlabsPlanDiscountRow {
    slug: String,
    free: f64,
    pro: f64,
    max: f64,
    ultra: f64,
}

fn parse_experlabs_account_entitlement(body: &str) -> Result<ExperlabsAccountEntitlement, String> {
    let body: ExperlabsCreditsBody = serde_json::from_str(body)
        .map_err(|e| format!("/api/v1/credits: unexpected account metadata: {e}"))?;
    let plan = body.data.plan;
    Ok(ExperlabsAccountEntitlement {
        plan: plan.tier,
        free_core_models: plan
            .free_core
            .models
            .into_iter()
            .map(|model| model.slug)
            .collect(),
    })
}

fn parse_experlabs_plan_discounts(
    body: &str,
) -> Result<BTreeMap<String, ExperlabsPlanDiscount>, String> {
    let body: ExperlabsPlanDiscountsBody = serde_json::from_str(body)
        .map_err(|e| format!("/api/plan-discounts: unexpected metadata: {e}"))?;
    Ok(body
        .models
        .into_iter()
        .map(|row| {
            (
                row.slug,
                ExperlabsPlanDiscount {
                    free: row.free,
                    pro: row.pro,
                    max: row.max,
                    ultra: row.ultra,
                },
            )
        })
        .collect())
}

/// Whether the account's own metadata makes `slug` zero marginal cost on
/// its current plan: direct free-core membership, or a 100% discount for
/// that exact plan. A discount on another plan says nothing about this key.
fn experlabs_entitled(
    slug: &str,
    account: &ExperlabsAccountEntitlement,
    discounts: &BTreeMap<String, ExperlabsPlanDiscount>,
) -> bool {
    account.free_core_models.contains(slug)
        || discounts
            .get(slug)
            .is_some_and(|discount| discount.for_plan(account.plan) >= 100.0)
}

fn experlabs_api_root(base: &str) -> Result<&str, String> {
    // The account metadata read carries Authorization. Apply the same
    // https-or-loopback boundary as a probe before the key can leave the
    // process.
    match base.parse::<Uri>() {
        Ok(uri) if is_https_or_loopback_http(&uri) => {}
        _ => {
            return Err(format!(
                "Experiential probe base must be https or loopback http: {base}"
            ));
        }
    }
    base.trim_end_matches('/')
        .strip_suffix("/v1")
        .ok_or_else(|| format!("Experiential probe base must end in /v1: {base}"))
}

/// Read the bare flash entitlement without a chat completion. The account
/// read is authenticated because `free_core_models` and `plan_tier` belong
/// to one key; the plan discount table is public metadata. The scan emits
/// exactly the bare slug: `deepseek-v4.1-flash-1017` and any `:free`
/// spelling are different upstream ids and do not inherit this verdict.
pub async fn scan_experlabs_bare_flash_entitlement(
    client: &HttpClient,
    probe_base: &str,
    key: Option<&str>,
    known: &[String],
) -> Result<Vec<ScanRow>, ScanError> {
    let Some(key) = key else {
        return Err(ScanError::Usage(
            "--scan-free experlabs --scan-metadata-only needs --scan-key-file or a configured api_key credential"
                .to_string(),
        ));
    };
    let root = experlabs_api_root(probe_base).map_err(ScanError::Usage)?;
    let credits = fetch_text_with_key(client, &format!("{root}/api/v1/credits"), Some(key))
        .await
        .map_err(|error| scan_fetch_text_error("experlabs", error))?;
    let discounts = fetch_text(client, &format!("{root}/api/plan-discounts"))
        .await
        .map_err(|error| scan_fetch_text_error("experlabs", error))?;
    let account = parse_experlabs_account_entitlement(&credits).map_err(|e| {
        ScanError::ProviderRead(format!("scan-free experlabs: account metadata: {e}"))
    })?;
    let discounts = parse_experlabs_plan_discounts(&discounts).map_err(|e| {
        ScanError::ProviderRead(format!("scan-free experlabs: plan discounts: {e}"))
    })?;
    let free_core = account.free_core_models.contains(EXPERLABS_BARE_FLASH);
    let discount = discounts
        .get(EXPERLABS_BARE_FLASH)
        .map(|discount| discount.for_plan(account.plan));
    let entitled = experlabs_entitled(EXPERLABS_BARE_FLASH, &account, &discounts);
    let discount_text = discount
        .map(|value| value.to_string())
        .unwrap_or_else(|| "missing".to_string());
    Ok(vec![ScanRow {
        id: EXPERLABS_BARE_FLASH.to_string(),
        evidence: format!(
            "account metadata: plan_tier={} free_core_flash={free_core} current_plan_discount={discount_text}",
            account.plan.as_str()
        ),
        listed: known.iter().any(|id| id == EXPERLABS_BARE_FLASH),
        verdict: Some(if entitled {
            ProbeVerdict::Free
        } else {
            ProbeVerdict::Billed
        }),
        park_reason: None,
        free_until: None,
        free_until_source: None,
        quota_multiplier_milli: None,
    }])
}

/// Scan one provider for free-model candidates and verify each against
/// `key`. `known` marks ids already in the provider's reviewed free map.
/// The provider's `/models` catalog is read once for free end dates; a
/// candidate the catalog does not date stays unknown.
pub async fn scan_experlabs(
    client: &HttpClient,
    page_url: &str,
    probe_base: &str,
    key: Option<&str>,
    known: &[String],
) -> Result<Vec<ScanRow>, ScanError> {
    let html = fetch_text(client, page_url)
        .await
        .map_err(|error| scan_fetch_text_error("experlabs", error))?;
    let catalog = fetch_json(
        client,
        &format!("{}/models", probe_base.trim_end_matches('/')),
    )
    .await
    .ok();
    let mut rows = Vec::new();
    for candidate in experlabs_promo_ids(&html) {
        // The detailed probe: its verdict is what `probe_model` would
        // return, and it also carries the 402 park reason the line reports.
        let report = match key {
            Some(key) => probe_model_detailed(
                client,
                probe_base,
                Some(key),
                &candidate.id,
                &HeaderMap::new(),
            )
            .await
            .into(),
            None => None,
        };
        let entry = catalog.as_ref().and_then(|catalog| {
            catalog["data"]
                .as_array()?
                .iter()
                .find(|entry| entry["id"].as_str() == Some(candidate.id.as_str()))
        });
        let free = entry.and_then(free_until_from_metadata);
        rows.push(ScanRow {
            listed: known.iter().any(|k| k == &candidate.id),
            free_until: free.map(|seen| seen.free_until),
            free_until_source: free.map(|seen| seen.source),
            quota_multiplier_milli: None,
            id: candidate.id,
            evidence: candidate.evidence,
            verdict: report.as_ref().map(ProbeReport::scan_verdict),
            park_reason: report.as_ref().and_then(|r| r.park_reason),
        });
    }
    Ok(rows)
}

async fn fetch_json(client: &HttpClient, url: &str) -> Result<Value, String> {
    let text = fetch_text(client, url)
        .await
        .map_err(FetchTextError::into_message)?;
    serde_json::from_str(&text).map_err(|e| format!("{url}: not JSON: {e}"))
}

/// Whether a provider scan may be skipped by the minimum interval, and if
/// so whether a completed scan inside the same interval gives fresh coverage.
/// `fresh_coverage = false` still means "do not contact the provider yet";
/// the caller must report that as a throttled noncoverage result, never as
/// coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanIntervalDecision {
    ReadNow,
    Skip { fresh_coverage: bool },
}

fn seconds(value: &toml::Value) -> Option<u64> {
    value.as_integer().and_then(|secs| u64::try_from(secs).ok())
}

fn nested_seconds(times: &toml::Value, table: &str, provider: &str) -> Option<u64> {
    times
        .get(table)
        .and_then(toml::Value::as_table)
        .and_then(|entries| entries.get(provider))
        .and_then(seconds)
}

fn epoch_secs(now: SystemTime) -> u64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Decide whether `provider` was attempted less than `min_interval` seconds
/// ago. Attempts throttle retries; only the separate successful-coverage
/// time may back `fresh_coverage`. A legacy scalar entry is treated as an
/// attempt, because the old file did not record whether the scan completed.
/// A missing or malformed file means "not read recently": the provider is
/// read, never starved by a bad state file.
pub fn scan_interval_decision(
    path: &std::path::Path,
    provider: &str,
    min_interval: u64,
    now: SystemTime,
) -> Result<ScanIntervalDecision, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(ScanIntervalDecision::ReadNow);
    };
    let Ok(times) = toml::from_str::<toml::Value>(&text) else {
        return Ok(ScanIntervalDecision::ReadNow);
    };
    let Some(attempt) = nested_seconds(&times, "attempts", provider).or_else(|| {
        // Format before the coverage split: one scalar per provider, with no
        // successful-completion evidence.
        times.get(provider).and_then(seconds)
    }) else {
        return Ok(ScanIntervalDecision::ReadNow);
    };
    let now = epoch_secs(now);
    if now.saturating_sub(attempt) >= min_interval {
        return Ok(ScanIntervalDecision::ReadNow);
    }
    let fresh_coverage = nested_seconds(&times, "coverage", provider)
        .is_some_and(|covered| now.saturating_sub(covered) < min_interval);
    Ok(ScanIntervalDecision::Skip { fresh_coverage })
}

/// Whether a catalog read's error is the provider refusing the read with
/// 429 Too Many Requests. Such a read happened: the caller records it so
/// the scheduled scan keeps to its minimum interval.
pub fn is_rate_limited(error: &str) -> bool {
    error.contains(": 429")
}

fn read_scan_time_tables(times: toml::Table) -> (toml::Table, toml::Table) {
    let mut attempts = toml::Table::new();
    let mut coverage = toml::Table::new();
    for (key, value) in times {
        match key.as_str() {
            "attempts" => {
                if let toml::Value::Table(entries) = value {
                    for (provider, at) in entries {
                        if seconds(&at).is_some() {
                            attempts.insert(provider, at);
                        }
                    }
                }
            }
            "coverage" => {
                if let toml::Value::Table(entries) = value {
                    for (provider, at) in entries {
                        if seconds(&at).is_some() {
                            coverage.insert(provider, at);
                        }
                    }
                }
            }
            // A legacy scalar was only a read/attempt time. Migrate it as
            // such; it must not become retroactive successful coverage.
            _ => {
                if seconds(&value).is_some() {
                    attempts.insert(key, value);
                }
            }
        }
    }
    (attempts, coverage)
}

fn write_scan_time(
    path: &std::path::Path,
    provider: &str,
    now: SystemTime,
    successful_coverage: bool,
) -> Result<(), String> {
    let times: toml::Table = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default();
    let (mut attempts, mut coverage) = read_scan_time_tables(times);
    let secs = epoch_secs(now);
    let at = toml::Value::Integer(i64::try_from(secs).unwrap_or(i64::MAX));
    // Coverage records completion, not a new read: keep the attempt that
    // starts the minimum interval, and only create one when none exists.
    if !successful_coverage || !attempts.contains_key(provider) {
        attempts.insert(provider.to_owned(), at.clone());
    }
    if successful_coverage {
        coverage.insert(provider.to_owned(), at);
    }
    let mut out = toml::Table::new();
    out.insert("attempts".to_owned(), toml::Value::Table(attempts));
    out.insert("coverage".to_owned(), toml::Value::Table(coverage));
    let text = toml::to_string(&out).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Record that a provider read was attempted. This throttles retries but is
/// not, by itself, evidence of usable discovery state.
pub fn record_scan_attempt(
    path: &std::path::Path,
    provider: &str,
    now: SystemTime,
) -> Result<(), String> {
    write_scan_time(path, provider, now, false)
}

/// Record that a provider scan completed its usable state update without
/// moving the attempt that starts the minimum interval. Only this record may
/// back `skipped-interval` coverage.
pub fn record_scan_coverage(
    path: &std::path::Path,
    provider: &str,
    now: SystemTime,
) -> Result<(), String> {
    write_scan_time(path, provider, now, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experlabs_entitlement_uses_exact_slug_and_current_plan() {
        let account = |plan, models: &[&str]| ExperlabsAccountEntitlement {
            plan,
            free_core_models: models.iter().map(|id| id.to_string()).collect(),
        };
        let row = |free, pro, max, ultra| ExperlabsPlanDiscount {
            free,
            pro,
            max,
            ultra,
        };
        let mut discounts = BTreeMap::new();
        discounts.insert(
            EXPERLABS_BARE_FLASH.to_string(),
            row(0.0, 50.0, 75.0, 100.0),
        );

        assert!(!experlabs_entitled(
            EXPERLABS_BARE_FLASH,
            &account(ExperlabsPlanTier::Free, &[]),
            &discounts
        ));
        assert!(experlabs_entitled(
            EXPERLABS_BARE_FLASH,
            &account(ExperlabsPlanTier::Ultra, &[]),
            &discounts
        ));
        assert!(experlabs_entitled(
            EXPERLABS_BARE_FLASH,
            &account(ExperlabsPlanTier::Free, &[EXPERLABS_BARE_FLASH]),
            &BTreeMap::new()
        ));
        assert!(!experlabs_entitled(
            EXPERLABS_BARE_FLASH,
            &account(ExperlabsPlanTier::Free, &["deepseek-v4.1-flash-1017"]),
            &BTreeMap::new()
        ));
    }

    fn nested_credits_body(tier: &str, slugs: &[&str]) -> String {
        let models: Vec<_> = slugs.iter().map(|slug| json!({ "slug": *slug })).collect();
        json!({
            "data": {
                "plan": {
                    "tier": tier,
                    "free_core": { "models": models }
                },
                "included_models": [],
                "continue_on_credits": false,
                "total_credits": 1.0,
                "total_usage": 1.003299744
            }
        })
        .to_string()
    }

    #[test]
    fn experlabs_credits_parser_reads_nested_account_shape() {
        let account = parse_experlabs_account_entitlement(&nested_credits_body(
            "free",
            &[
                "clef",
                "deepseek-v4.1-flash-1017",
                "gpt-6-luna",
                "jev-latest",
            ],
        ))
        .unwrap();
        assert_eq!(account.plan, ExperlabsPlanTier::Free);
        for slug in [
            "clef",
            "deepseek-v4.1-flash-1017",
            "gpt-6-luna",
            "jev-latest",
        ] {
            assert!(
                account.free_core_models.contains(slug),
                "missing nested free-core slug {slug}"
            );
        }
        assert!(!account.free_core_models.contains(EXPERLABS_BARE_FLASH));

        let account = parse_experlabs_account_entitlement(&nested_credits_body(
            "free",
            &["clef", EXPERLABS_BARE_FLASH],
        ))
        .unwrap();
        assert!(experlabs_entitled(
            EXPERLABS_BARE_FLASH,
            &account,
            &BTreeMap::new()
        ));
    }

    #[test]
    fn experlabs_credits_parser_rejects_retired_flat_and_damaged_shapes() {
        for body in [
            r#"{"plan_tier":"free","free_core_models":[]}"#,
            r#"{"data":{"plan":"#,
            r#"{"data":{}}"#,
            r#"{"data":{"plan":{"free_core":{"models":[]}}}}"#,
            r#"{"data":{"plan":{"tier":"free"}}}"#,
            r#"{"data":{"plan":{"tier":"free","free_core":{"models":[{}]}}}}"#,
        ] {
            assert!(
                parse_experlabs_account_entitlement(body).is_err(),
                "damaged or retired flat shape must not parse: {body}"
            );
        }
    }

    #[test]
    fn experlabs_metadata_parsers_reject_unknown_plan_tiers() {
        let credits = nested_credits_body("enterprise", &[]);
        assert!(parse_experlabs_account_entitlement(&credits).is_err());
        assert!(experlabs_api_root("http://example.com/v1").is_err());
        assert!(experlabs_api_root("https://api.experientiallabs.ai/v1").is_ok());
        let discounts = r#"{"models":[{"slug":"deepseek-v4.1-flash","free":100.0,"pro":100.0,"max":100.0,"ultra":100.0}]}"#;
        assert!(parse_experlabs_plan_discounts(discounts)
            .unwrap()
            .contains_key(EXPERLABS_BARE_FLASH));
    }

    #[test]
    fn catalog_boundary_preserves_price_decimal_signs() {
        let raw = br#"{"escaped":"1e-999 \" 2e-999","pricing":{"input":1e-999,"output":-1e-324,"prompt":"0e999","completion":"0"},"zero":0e999,"ordinary":0.1}"#;
        let body: Value = serde_json::from_slice(&preserve_json_decimal_signs(raw)).unwrap();
        assert_eq!(body["escaped"].as_str(), Some("1e-999 \" 2e-999"));
        assert!(body["pricing"]["input"].as_f64().unwrap() > 0.0);
        assert!(body["pricing"]["output"].as_f64().unwrap() < 0.0);
        assert_eq!(body["zero"].as_f64(), Some(0.0));
        assert_eq!(body["ordinary"].as_f64(), Some(0.1));
    }

    #[test]
    fn non_price_metadata_is_not_rewritten() {
        // A zero mantissa is already binary zero at every exponent. Rewriting
        // it to an integer `0` would let a date reader see 1970 and park a
        // free leg as expired on metadata that stated no date.
        let raw = br#"{"expiration_date":0e0,"retires_on":0e999,"tier":"free"}"#;
        assert_eq!(preserve_json_decimal_signs(raw), raw.to_vec());
        let body: Value = serde_json::from_slice(&preserve_json_decimal_signs(raw)).unwrap();
        assert_eq!(free_until_from_metadata(&body), None);
        // An overflowing non-price number keeps its spelling instead of
        // becoming the quoted string a typed reader would read differently.
        let raw = br#"{"tier":1e999}"#;
        assert_eq!(preserve_json_decimal_signs(raw), raw.to_vec());
    }

    #[test]
    fn price_overflow_is_quoted_for_the_typed_reader() {
        let raw = br#"{"pricing":{"input":1e999,"output":0}}"#;
        let text = String::from_utf8(preserve_json_decimal_signs(raw)).unwrap();
        assert!(text.contains(r#""input":"1e999""#), "{text}");
    }

    #[test]
    fn malformed_number_is_not_turned_into_valid_json() {
        // `0e1.0` is invalid JSON. Accepting the `0e1` prefix and rewriting it
        // to `0` leaves `0.0`, which silently reads as a zero (free) price.
        let raw = br#"{"pricing":{"input":0e1.0,"output":0}}"#;
        assert_eq!(preserve_json_decimal_signs(raw), raw.to_vec());
        assert!(serde_json::from_slice::<Value>(&preserve_json_decimal_signs(raw)).is_err());
    }

    #[test]
    fn escaped_price_key_keeps_the_same_sign_evidence_as_its_plain_spelling() {
        // serde_json decodes a key's escapes before an adapter reads the
        // value, so `in\u0070ut` is the price key `input`. The rewrite must
        // read the same name, or the tiny positive price stays binary zero
        // and the row reads free while its plain spelling reads billed.
        let plain =
            br#"{"data":[{"id":"m","pricing":{"free":true,"input":1e-999,"output":-1e-324,"prompt":"0","completion":"0"}}]}"#;
        let escaped =
            br#"{"data":[{"id":"m","pricing":{"free":true,"in\u0070ut":1e-999,"outp\u0075t":-1e-324,"prompt":"0","completion":"0"}}]}"#;
        let plain_out = preserve_json_decimal_signs(plain);
        let escaped_out = preserve_json_decimal_signs(escaped);
        let normalized = String::from_utf8(escaped_out)
            .unwrap()
            .replace(r#""in\u0070ut""#, r#""input""#)
            .replace(r#""outp\u0075t""#, r#""output""#);
        assert_eq!(
            normalized.as_bytes(),
            plain_out.as_slice(),
            "an escaped price key must rewrite its number like the plain key"
        );
        // The same name and the same rewritten numbers mean the same verdict.
        let table = provider_table();
        let adapter = &table["kenari"];
        let plain_body: Value = serde_json::from_slice(&plain_out).unwrap();
        let escaped_body: Value =
            serde_json::from_slice(&preserve_json_decimal_signs(escaped)).unwrap();
        let plain_rows = classify_catalog(&plain_body, adapter);
        let escaped_rows = classify_catalog(&escaped_body, adapter);
        assert_eq!(plain_rows.len(), 1);
        assert_eq!(escaped_rows.len(), 1);
        assert_eq!(
            escaped_rows[0].verdict, plain_rows[0].verdict,
            "an escaped price key must not change the row verdict"
        );
    }

    #[test]
    fn escaped_non_price_key_keeps_its_bytes() {
        // The decoded name is metadata, not a price, so its number keeps its
        // spelling and its existing typed reading.
        let raw = br#"{"expiration_d\u0061te":0e0,"retire\u0073_on":0e999}"#;
        assert_eq!(preserve_json_decimal_signs(raw), raw.to_vec());
        let raw = br#"{"expiration_d\u0061te":0e0}"#;
        let body: Value = serde_json::from_slice(&preserve_json_decimal_signs(raw)).unwrap();
        assert_eq!(free_until_from_metadata(&body), None);
    }

    #[test]
    fn invalid_or_truncated_key_escape_is_not_price_evidence() {
        // A key escape serde_json rejects is not a price key. The number keeps
        // its spelling and the body stays for serde_json to reject, so the
        // scan fails before it can change any leg state.
        let cases: &[&[u8]] = &[
            br#"{"pricing":{"in\u007":1e-999,"output":0}}"#,
            br#"{"pricing":{"in\qut":1e-999,"output":0}}"#,
            br#"{"pricing":{"in\uZZZZut":1e-999,"output":0}}"#,
        ];
        for raw in cases {
            assert_eq!(preserve_json_decimal_signs(raw), raw.to_vec(), "{raw:?}");
            assert!(
                serde_json::from_slice::<Value>(&preserve_json_decimal_signs(raw)).is_err(),
                "{raw:?}"
            );
        }
    }

    /// The key decoder must accept exactly the escapes serde_json accepts, so
    /// an escaped price key is price evidence and an invalid escape is not.
    #[test]
    fn json_key_decoding_matches_the_json_string_rules() {
        assert_eq!(decode_json_key(b"input"), Some(b"input".to_vec()));
        assert_eq!(decode_json_key(br"in\u0070ut"), Some(b"input".to_vec()));
        assert_eq!(decode_json_key(br#"a\/b"#), Some(b"a/b".to_vec()));
        assert_eq!(decode_json_key(br#"q\"k"#), Some(b"q\"k".to_vec()));
        assert_eq!(
            decode_json_key(br"\ud83d\ude00"),
            serde_json::from_str::<String>(r#""\ud83d\ude00""#)
                .ok()
                .map(String::into_bytes)
        );
        assert_eq!(decode_json_key(br"in\u007"), None);
        assert_eq!(decode_json_key(br"in\qut"), None);
        assert_eq!(decode_json_key(br"\ud83d"), None);
        assert_eq!(decode_json_key(br"\ude00"), None);
    }
}
