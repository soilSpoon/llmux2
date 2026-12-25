//! Lifecycle verification for legs the config currently marks free.
//!
//! Verification is cost-aware. Buyer-traffic evidence from the gateway
//! request log is the preferred signal, free metadata is the fallback, and a
//! chat-completion probe runs only inside an explicit per-run budget because
//! even one token can spend a scarce free quota. Evidence is judged once per
//! exact upstream capacity ref (upstream host, upstream model, credential
//! scope), never per canonical row. Reports carry normalized evidence, never
//! credential material.

use crate::discovery::{self, ProbeOutcome};
use bytes::Bytes;
use http::{Request, Uri};
use http_body_util::{BodyExt, Full, Limited};
use llmux_config::RuntimeConfig;
use llmux_types::{
    is_https_or_loopback_http, provider, Billing, Deployment, DeploymentIdx, HttpClient,
    LedgerView, LegFact,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_METADATA_BODY: usize = 1024 * 1024;
/// Buyer observations older than this say nothing about today's offer.
const PASSIVE_WINDOW: Duration = Duration::from_secs(24 * 3600);
/// Only the request-log tail is read; the window above is far shorter than
/// the traffic this many bytes holds.
const MAX_REQUEST_LOG_TAIL: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    StillFree,
    PromoEnded,
    QuotaDrained,
    Unknown,
    PromoExtended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    PassiveBuyer,
    FreeMetadata,
    ActiveProbe,
    None,
}

/// The unit lifecycle decisions apply to: one upstream offer as one account
/// sees it. Aliases of the same capacity share one verdict; the same model
/// under another credential is separate capacity.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct CapacityRef {
    /// Upstream authority (`host` or `host:port`).
    pub base_url_host: String,
    pub upstream_model: String,
    /// Credential id, or `anonymous` for keyless deployments.
    pub credential_scope: String,
}

#[derive(Debug, Serialize)]
pub struct VerifyRow {
    pub leg_id: String,
    pub canonical_model: String,
    pub provider: String,
    pub capacity_ref: CapacityRef,
    pub classification: Classification,
    /// `promo_ended` only. A tombstone suppresses publication (routing,
    /// advertising, regen); it never deletes the config row, and a later
    /// `still_free` or `promo_extended` verdict for the same capacity ref
    /// clears it.
    pub tombstone_candidate: bool,
    pub evidence_source: EvidenceSource,
    pub probed: bool,
    pub cost: Option<f64>,
    pub error_class: Option<String>,
    pub http_status: Option<u16>,
    pub observed_at: Option<String>,
    pub probed_at: Option<String>,
    pub expires_at: Option<String>,
    /// When the provider said this free offer ends, and the metadata field
    /// it came from. `None` is unknown: the provider gave no date.
    pub free_until: Option<String>,
    pub free_until_source: Option<String>,
    /// `ok` when the offer is open; `unknown` when no end is recorded.
    /// `free_expired_still_active` when the provider-announced `free_until`
    /// has passed and the config still enables the leg, which fails the run.
    /// A past configured `expires_at` alone is not this status: a leg still
    /// serving free past it is the `promo_extended` case.
    pub free_status: FreeStatus,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FreeStatus {
    Ok,
    FreeExpiredStillActive,
    Unknown,
}

/// Evidence for one capacity ref, shared by every row on it.
#[derive(Clone, Debug)]
struct Evidence {
    classification: Classification,
    evidence_source: EvidenceSource,
    probed: bool,
    cost: Option<f64>,
    error_class: Option<String>,
    http_status: Option<u16>,
    observed_at: Option<SystemTime>,
    probed_at: Option<SystemTime>,
    reason: Option<String>,
}

impl Evidence {
    fn unknown(evidence_source: EvidenceSource, reason: String) -> Self {
        Self {
            classification: Classification::Unknown,
            evidence_source,
            probed: false,
            cost: None,
            error_class: None,
            http_status: None,
            observed_at: None,
            probed_at: None,
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub generated_at: String,
    pub legs: Vec<VerifyRow>,
    /// The free-limit ledger table (G6): one row per `[[ledger]]` row of the
    /// leg state file, with the legs it meters and any leg past 90% of its
    /// cap that is still active. `None` when the state file has no ledger
    /// rows or cannot be read (the error is in `ledger_error`).
    pub ledgers: Vec<LedgerView>,
    /// Set when the ledger table could not be built; the report is still
    /// printed so the free legs are checked.
    pub ledger_error: Option<String>,
    /// True when a ledger is past 90% of its cap and one of its legs is
    /// still active: `--verify-free` exits non-zero.
    pub ledger_overrun: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VerifyOptions {
    /// Most one-token chat probes this run may send, counted per capacity
    /// ref. Zero, the default, sends none. Probes run only after passive and
    /// metadata evidence are inconclusive; request-capped free tiers count
    /// even tiny probes against the same quota as buyer traffic.
    pub probe_budget: u32,
}

/// Latest conclusive buyer outcome per leg id from the gateway request log.
#[derive(Clone, Debug, Default)]
pub struct PassiveEvidence {
    latest: HashMap<String, Observation>,
    not_before: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug)]
struct Observation {
    at: SystemTime,
    kind: ObservationKind,
    status: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObservationKind {
    Routed,
    RateLimited,
    QuotaExhausted,
}

impl ObservationKind {
    /// Only outcomes that say something about the offer itself. Network,
    /// 5xx, timeout, auth and not-found outcomes are not lifecycle evidence
    /// from buyer traffic: they fall through to metadata.
    fn parse(outcome: &str) -> Option<Self> {
        match outcome {
            "routed" => Some(Self::Routed),
            "rate_limited" => Some(Self::RateLimited),
            "quota_exhausted" => Some(Self::QuotaExhausted),
            _ => None,
        }
    }
}

impl PassiveEvidence {
    /// Read the tail of a gateway request log. Records from synthetic
    /// probes are not buyer evidence and are skipped; malformed lines are
    /// ignored because the writer may be mid-line.
    /// `not_before` is when the current config took effect: leg ids are
    /// assigned by import position, so an earlier record may describe the
    /// capacity an older import gave the same id.
    pub fn from_request_log(path: &Path, not_before: SystemTime) -> Result<Self, String> {
        let mut file = File::open(path)
            .map_err(|error| format!("could not open --verify-free-request-log: {error}"))?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let start = len.saturating_sub(MAX_REQUEST_LOG_TAIL);
        file.seek(SeekFrom::Start(start))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(file.take(MAX_REQUEST_LOG_TAIL));
        if start > 0 {
            let mut partial = Vec::new();
            reader
                .read_until(b'\n', &mut partial)
                .map_err(|e| e.to_string())?;
        }
        let mut evidence = Self {
            latest: HashMap::new(),
            not_before: Some(not_before),
        };
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?
                == 0
            {
                break;
            }
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                evidence.observe(&record);
            }
        }
        Ok(evidence)
    }

    fn observe(&mut self, record: &Value) {
        if record["traffic_class"].as_str() == Some("synthetic_probe") {
            return;
        }
        let Some(ts_ms) = record["ts_ms"].as_u64() else {
            return;
        };
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(ts_ms);
        if self.not_before.is_some_and(|floor| at < floor) {
            return;
        }
        let Some(legs) = record["legs"].as_array() else {
            return;
        };
        for leg in legs {
            let (Some(id), Some(kind)) = (
                leg["deployment"].as_str(),
                leg["outcome"].as_str().and_then(ObservationKind::parse),
            ) else {
                continue;
            };
            let status = leg["status"].as_u64().and_then(|s| u16::try_from(s).ok());
            let entry =
                self.latest
                    .entry(id.to_string())
                    .or_insert(Observation { at, kind, status });
            if at >= entry.at {
                *entry = Observation { at, kind, status };
            }
        }
    }

    /// Newest conclusive observation within the window across the legs of
    /// one capacity ref. Once a leg's promo has expired, only traffic after
    /// the expiry can say whether the offer still serves free.
    fn latest_for(&self, legs: &[&Deployment], now: SystemTime) -> Option<Observation> {
        let expired_at = legs
            .iter()
            .filter_map(|leg| leg.expires_at)
            .filter(|expires| now >= *expires)
            .max();
        legs.iter()
            .filter_map(|leg| self.latest.get(leg.id.as_ref()).copied())
            .filter(|seen| {
                now.duration_since(seen.at)
                    .map_or(true, |age| age <= PASSIVE_WINDOW)
            })
            .filter(|seen| expired_at.is_none_or(|expired| seen.at >= expired))
            .max_by_key(|seen| seen.at)
    }
}

/// Verify every `billing = "free"` deployment in a parsed config. Free is the
/// explicit marker only: the gateway's own sweep and free-only routing treat a
/// missing marker as billed, so quota or expiry metadata alone never admits a
/// leg into verification.
pub async fn verify_runtime_config(
    config: &RuntimeConfig,
    client: &HttpClient,
    options: VerifyOptions,
    passive: &PassiveEvidence,
    leg_state: Option<&llmux_types::LegStateFile>,
) -> VerifyReport {
    let now = SystemTime::now();
    let canonical = canonical_names(config);
    let free: Vec<&Deployment> = config
        .deployments
        .iter()
        .filter(|deployment| deployment.billing == Billing::Free)
        .collect();
    let mut groups: HashMap<GroupKey, Vec<&Deployment>> = HashMap::new();
    for deployment in &free {
        groups
            .entry(group_key(deployment))
            .or_default()
            .push(deployment);
    }
    let mut judged: HashMap<GroupKey, Evidence> = HashMap::new();
    let mut budget = ProbeBudget {
        granted: options.probe_budget,
        left: options.probe_budget,
    };
    let mut legs = Vec::new();
    for deployment in free {
        let key = group_key(deployment);
        let evidence = match judged.get(&key) {
            Some(evidence) => evidence.clone(),
            None => {
                let observation = passive.latest_for(&groups[&key], now);
                let evidence = judge(config, client, deployment, observation, &mut budget).await;
                judged.insert(key, evidence.clone());
                evidence
            }
        };
        let canonical = canonical.get(&deployment.idx).cloned().unwrap_or_default();
        let from_state = leg_state.and_then(|state| state.leg(deployment.id.as_ref()));
        legs.push(row(deployment, canonical, evidence, now, from_state));
    }
    VerifyReport {
        generated_at: rfc3339(now),
        legs,
        ledgers: Vec::new(),
        ledger_error: None,
        ledger_overrun: false,
    }
}

/// Load and verify a config file. Secret references resolve only inside the
/// verifier process; report rows never carry the resolved values.
pub async fn verify_config(
    path: &Path,
    request_log: Option<&Path>,
    options: VerifyOptions,
) -> Result<VerifyReport, String> {
    let config = RuntimeConfig::load(path)
        .map_err(|error| format!("could not load config for --verify-free: {error}"))?;
    let passive = match request_log {
        Some(log) => {
            let loaded_at = std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .map_err(|error| format!("could not stat config for --verify-free: {error}"))?;
            PassiveEvidence::from_request_log(log, loaded_at)?
        }
        None => PassiveEvidence::default(),
    };
    let client = discovery::client()?;
    // The leg state file, when there is one: its rows carry the free
    // offer's end the discovery overlay wrote, and the doctor must show
    // the same instant the gateway closes the leg at.
    let leg_state = read_leg_state(&config.leg_state_path(Some(path)));
    let mut report =
        verify_runtime_config(&config, &client, options, &passive, leg_state.as_ref()).await;
    build_ledger_table(&mut report, &config, Some(path));
    Ok(report)
}

/// The leg state file for the doctor, read once. A missing file is no
/// state; an unreadable one is reported by `build_ledger_table`, so here it
/// is simply absent.
fn read_leg_state(path: &Path) -> Option<llmux_types::LegStateFile> {
    llmux_types::LegStateFile::read_strict(path)
        .ok()
        .map(|(state, _)| state)
}

/// Fill the report's free-limit ledger table from the leg state file: one
/// view per `[[ledger]]` row. The legs' facts come from the config (which
/// credential and `shared_quota` family each draws on, whether it is
/// disabled) and from the file's `[[leg]]` rows (whether it is parked). A
/// ledger past 90% with a still-active leg sets `ledger_overrun`, which
/// makes `--verify-free` exit non-zero. An unreadable file is reported in
/// `ledger_error`, never guessed around.
pub(crate) fn build_ledger_table(
    report: &mut VerifyReport,
    config: &RuntimeConfig,
    config_path: Option<&Path>,
) {
    let path = config.leg_state_path(config_path);
    let state = match llmux_types::LegStateFile::read_strict(&path) {
        // Unknown keys are tolerated; the report has no field for them.
        Ok((state, _unknown_keys)) => state,
        Err(error) => {
            report.ledger_error = Some(error);
            return;
        }
    };
    if state.ledger.is_empty() {
        return;
    }
    // One owned fact per deployment.
    let facts: Vec<LegFact> = config
        .deployments
        .iter()
        .map(|dep| {
            let id = dep.id.to_string();
            let credential = Some(dep.credential.to_string());
            let shared_quota = dep.shared_quota.as_ref().map(|family| family.to_string());
            let parked = state
                .leg
                .iter()
                .any(|row| row.id == dep.id.as_ref() && row.state == llmux_types::LegState::Parked);
            LegFact {
                id,
                credential,
                shared_quota,
                config_disabled: config.credential_disabled.contains(&dep.credential),
                parked,
            }
        })
        .collect();
    report.ledgers = llmux_types::ledger_views(&state.ledger, &facts, SystemTime::now());
    report.ledger_overrun = report
        .ledgers
        .iter()
        .any(|view| !view.active_past_threshold.is_empty());
}

/// Capacity ref plus the base path and configured headers. A path can name
/// another account or provider on one host, and headers can select another
/// organization on one key, so both only ever split a capacity ref, never
/// merge two.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GroupKey {
    capacity: CapacityRef,
    base_path: String,
    headers: Vec<(String, Vec<u8>)>,
}

fn capacity_ref(deployment: &Deployment) -> CapacityRef {
    let base = &deployment.base_url;
    CapacityRef {
        base_url_host: base
            .authority()
            .map(|authority| authority.as_str().to_string())
            .unwrap_or_default(),
        upstream_model: deployment.upstream_model.to_string(),
        credential_scope: if deployment.credential.is_empty() {
            "anonymous".to_string()
        } else {
            deployment.credential.to_string()
        },
    }
}

fn group_key(deployment: &Deployment) -> GroupKey {
    let mut headers: Vec<_> = deployment
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
        .collect();
    headers.sort();
    GroupKey {
        capacity: capacity_ref(deployment),
        base_path: deployment.base_url.path().trim_end_matches('/').to_string(),
        headers,
    }
}

fn canonical_names(config: &RuntimeConfig) -> HashMap<DeploymentIdx, Arc<str>> {
    let mut names = HashMap::new();
    for model in &config.models {
        for idx in &model.deployments {
            names.insert(*idx, model.name.clone());
        }
    }
    names
}

enum ProbeAuth<'a> {
    Anonymous,
    Bearer(&'a str),
}

fn probe_auth<'a>(
    config: &'a RuntimeConfig,
    deployment: &Deployment,
) -> Result<ProbeAuth<'a>, String> {
    if !matches!(
        deployment.provider.0.as_ref(),
        provider::OPENAI | provider::OPENAI_COMPAT
    ) {
        return Err(format!(
            "provider kind {} does not use the OpenAI chat-completions bearer probe",
            deployment.provider.0
        ));
    }
    if deployment.credential.is_empty() {
        return Ok(ProbeAuth::Anonymous);
    }
    config
        .api_keys
        .get(&deployment.credential)
        .map(|key| ProbeAuth::Bearer(key.key.as_ref()))
        .ok_or_else(|| "credential kind cannot supply a static API key for the probe".to_string())
}

fn host_is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether a probe to this host provably cannot be charged. Only loopback
/// test fixtures qualify today. A provider that fails closed for a
/// zero-balance account (Experiential) still charges a funded account the
/// moment a discount ends, and the verifier cannot see the balance; a free
/// allowance returning 402 does not prove paid-only models fail closed
/// either. A real host joins only with per-account evidence that a probe
/// cannot spend money.
fn probe_policy(host: &str) -> Result<(), String> {
    if host_is_loopback(host) {
        Ok(())
    } else {
        Err(format!(
            "probe policy unknown for upstream host {host}; not probing"
        ))
    }
}

/// Whether catalog absence is meaningful for this host. Loopback is the test
/// double. Experiential is explicitly excluded because its `/v1/models` omits
/// `:free` ids even while they remain servable. Other providers need a
/// reviewed adapter before absence can become removal evidence.
fn metadata_policy(host: &str) -> Result<(), String> {
    if host_is_loopback(host) {
        Ok(())
    } else if host.eq_ignore_ascii_case("api.experientiallabs.ai") {
        Err("metadata catalog does not list Experiential free ids".to_string())
    } else {
        Err(format!(
            "metadata catalog policy unknown for upstream host {host}"
        ))
    }
}

struct MetadataEvidence {
    listed: Option<bool>,
    error_class: Option<&'static str>,
    http_status: Option<u16>,
    reason: String,
}

async fn metadata_evidence(
    client: &HttpClient,
    deployment: &Deployment,
    key: Option<&str>,
    host: &str,
) -> MetadataEvidence {
    let base_url = deployment.base_url.to_string();
    let model = deployment.upstream_model.as_ref();
    if let Err(reason) = metadata_policy(host) {
        return MetadataEvidence {
            listed: None,
            error_class: Some("metadata_policy_unavailable"),
            http_status: None,
            reason,
        };
    }
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    match url.parse::<Uri>() {
        Ok(uri) if is_https_or_loopback_http(&uri) => {}
        _ => {
            return MetadataEvidence {
                listed: None,
                error_class: Some("invalid_metadata_base"),
                http_status: None,
                reason: "metadata base must be https or loopback http".to_string(),
            };
        }
    }
    let request = match discovery::with_headers(
        Request::get(&url),
        &deployment.headers,
        key,
        Full::new(Bytes::new()),
    ) {
        Ok(request) => request,
        Err(_) => {
            return MetadataEvidence {
                listed: None,
                error_class: Some("invalid_metadata_request"),
                http_status: None,
                reason: "could not build metadata request".to_string(),
            };
        }
    };
    let exchange = async {
        let response = client.request(request).await.map_err(|e| e.to_string())?;
        let status = response.status();
        let bytes = Limited::new(response.into_body(), MAX_METADATA_BODY)
            .collect()
            .await
            .map(|c| c.to_bytes())
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((status, bytes))
    };
    let (status, bytes) = match tokio::time::timeout(METADATA_TIMEOUT, exchange).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            return MetadataEvidence {
                listed: None,
                error_class: Some("metadata_transport_error"),
                http_status: None,
                reason: "metadata request failed".to_string(),
            };
        }
        Err(_) => {
            return MetadataEvidence {
                listed: None,
                error_class: Some("metadata_timeout"),
                http_status: None,
                reason: "metadata request timed out".to_string(),
            };
        }
    };
    if !status.is_success() {
        return MetadataEvidence {
            listed: None,
            error_class: Some("metadata_http_error"),
            http_status: Some(status.as_u16()),
            reason: "metadata catalog returned an error".to_string(),
        };
    }
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(_) => {
            return MetadataEvidence {
                listed: None,
                error_class: Some("metadata_malformed"),
                http_status: Some(status.as_u16()),
                reason: "metadata catalog was not an OpenAI model list".to_string(),
            };
        }
    };
    let Some(ids) = body["data"].as_array() else {
        return MetadataEvidence {
            listed: None,
            error_class: Some("metadata_malformed"),
            http_status: Some(status.as_u16()),
            reason: "metadata catalog was not an OpenAI model list".to_string(),
        };
    };
    let listed = ids.iter().any(|row| row["id"].as_str() == Some(model));
    MetadataEvidence {
        listed: Some(listed),
        error_class: (!listed).then_some("model_absent_from_catalog"),
        http_status: Some(status.as_u16()),
        reason: if listed {
            "metadata lists the model, but a catalog listing does not prove servability".to_string()
        } else {
            "metadata catalog no longer lists the model".to_string()
        },
    }
}

struct ProbeBudget {
    granted: u32,
    left: u32,
}

/// Judge one capacity ref, cheapest evidence first.
async fn judge(
    config: &RuntimeConfig,
    client: &HttpClient,
    deployment: &Deployment,
    observation: Option<Observation>,
    budget: &mut ProbeBudget,
) -> Evidence {
    if deployment.upstream_model.as_ref() == "*" {
        return Evidence::unknown(
            EvidenceSource::None,
            "wildcard deployment substitutes the request's model; there is no fixed upstream model to verify".to_string(),
        );
    }
    if let Some(seen) = observation {
        return passive_evidence(seen);
    }
    let key = match probe_auth(config, deployment) {
        Ok(ProbeAuth::Anonymous) => None,
        Ok(ProbeAuth::Bearer(key)) => Some(key),
        Err(reason) => return Evidence::unknown(EvidenceSource::None, reason),
    };
    let host = deployment.base_url.host().unwrap_or("").to_string();
    let metadata = metadata_evidence(client, deployment, key, &host).await;
    let mut evidence = Evidence::unknown(EvidenceSource::FreeMetadata, metadata.reason.clone());
    evidence.error_class = metadata.error_class.map(str::to_string);
    evidence.http_status = metadata.http_status;
    if metadata.listed == Some(false) {
        evidence.classification = Classification::PromoEnded;
        return evidence;
    }
    if budget.left == 0 {
        evidence.reason = Some(format!(
            "no buyer observation in the request log; {}; {}",
            metadata.reason,
            if budget.granted == 0 {
                "active probe not authorized"
            } else {
                "probe budget exhausted"
            }
        ));
        return evidence;
    }
    if let Err(reason) = probe_policy(&host) {
        return Evidence::unknown(EvidenceSource::None, reason);
    }
    budget.left -= 1;
    let probed_at = SystemTime::now();
    let report = discovery::probe_model_detailed(
        client,
        &deployment.base_url.to_string(),
        key,
        deployment.upstream_model.as_ref(),
        &deployment.headers,
    )
    .await;
    let classification = match report.outcome {
        ProbeOutcome::Free => Classification::StillFree,
        ProbeOutcome::Billed | ProbeOutcome::Unavailable => Classification::PromoEnded,
        ProbeOutcome::Quota => Classification::QuotaDrained,
        ProbeOutcome::Unknown => Classification::Unknown,
    };
    Evidence {
        classification,
        evidence_source: EvidenceSource::ActiveProbe,
        probed: true,
        cost: report.cost,
        reason: (classification == Classification::Unknown).then(|| {
            format!(
                "probe inconclusive: {}",
                report.error_class.as_deref().unwrap_or("unclassified")
            )
        }),
        error_class: report.error_class,
        http_status: report.http_status,
        observed_at: None,
        probed_at: Some(probed_at),
    }
}

fn passive_evidence(seen: Observation) -> Evidence {
    let (classification, error_class) = match seen.kind {
        ObservationKind::Routed => (Classification::StillFree, None),
        ObservationKind::RateLimited => (Classification::QuotaDrained, Some("rate_limited")),
        ObservationKind::QuotaExhausted => (Classification::QuotaDrained, Some("quota_exhausted")),
    };
    Evidence {
        classification,
        evidence_source: EvidenceSource::PassiveBuyer,
        probed: false,
        cost: None,
        error_class: error_class.map(str::to_string),
        http_status: seen.status,
        observed_at: Some(seen.at),
        probed_at: None,
        reason: None,
    }
}

fn row(
    deployment: &Deployment,
    canonical_model: Arc<str>,
    evidence: Evidence,
    now: SystemTime,
    state_row: Option<&llmux_types::LegRow>,
) -> VerifyRow {
    // The leg state row's `free_until` is the offer's end when the config
    // states none: the same rule the gateway applies (`leg_free_until`).
    let free_until = llmux_types::leg_free_until(deployment, state_row);
    let free_until_source = if deployment.free_until.is_some() {
        deployment.free_until_source.as_deref().map(str::to_string)
    } else {
        state_row
            .and_then(|row| row.free_until_source.as_deref())
            .map(|source| format!("leg state: {source}"))
    };
    // The gateway closes a leg at `now >= end`; the verifier judges the
    // same instant the same way, so the two never disagree at the boundary.
    // Serving free after the configured expiry means the promotion was
    // extended or the expiry metadata is stale; either way, not an end.
    let expired = match (deployment.expires_at, free_until) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
    .is_some_and(|expires| now >= expires);
    let classification = match evidence.classification {
        Classification::StillFree if expired => Classification::PromoExtended,
        other => other,
    };
    // A leg whose configured `expires_at` has passed is closed by the
    // gateway on its own (routing spec: permanently ineligible), so it is
    // not active whatever its `free_until` says: no contradiction to raise.
    let closed_by_config = deployment.expires_at.is_some_and(|end| now >= end);
    let free_status = if deployment.billing == Billing::Free
        && !closed_by_config
        && free_until.is_some_and(|end| now >= end)
    {
        FreeStatus::FreeExpiredStillActive
    } else if free_until.is_none() && deployment.expires_at.is_none() {
        FreeStatus::Unknown
    } else {
        FreeStatus::Ok
    };
    VerifyRow {
        leg_id: deployment.id.to_string(),
        canonical_model: canonical_model.to_string(),
        provider: deployment.provider.0.to_string(),
        capacity_ref: capacity_ref(deployment),
        classification,
        tombstone_candidate: classification == Classification::PromoEnded,
        evidence_source: evidence.evidence_source,
        probed: evidence.probed,
        cost: evidence.cost,
        error_class: evidence.error_class,
        http_status: evidence.http_status,
        observed_at: evidence.observed_at.map(rfc3339),
        probed_at: evidence.probed_at.map(rfc3339),
        expires_at: deployment.expires_at.map(rfc3339),
        free_until: free_until.map(rfc3339),
        free_until_source,
        free_status,
        reason: evidence.reason,
    }
}

/// An instant as RFC 3339, the form every free-end date is reported in.
pub fn rfc3339(stamp: SystemTime) -> String {
    let nanos: i128 = match stamp.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .expect("config timestamp out of range")
        .format(&Rfc3339)
        .expect("RFC3339 formatting cannot fail")
}

#[cfg(test)]
mod tests {
    use super::{
        capacity_ref, probe_policy, row, Classification, Evidence, EvidenceSource, FreeStatus,
        Observation, ObservationKind, PassiveEvidence,
    };
    use llmux_types::{Billing, Deployment, DeploymentIdx, ProviderKind};
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    /// A fixed instant for the boundary tests. Not a `const`: `SystemTime +
    /// Duration` is not a const operation.
    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn leg(expires_at: Option<SystemTime>, free_until: Option<SystemTime>) -> Deployment {
        Deployment {
            headers: http::HeaderMap::new(),
            fallback: false,
            idx: DeploymentIdx(0),
            id: "leg".into(),
            provider: ProviderKind("test".into()),
            credential: "".into(),
            base_url: "http://127.0.0.1:9/".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            priority: 0,
            quota: Default::default(),
            shared_quota: None,
            timeout: Duration::from_secs(1),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at,
            free_until,
            free_until_source: free_until.map(|_| Arc::from("kilo:expiration_date")),
            priority_boost: None,
            priority_boost_until: None,
            billing: Billing::Free,
            balance_consuming: false,
        }
    }

    fn still_free() -> Evidence {
        Evidence {
            classification: Classification::StillFree,
            evidence_source: EvidenceSource::ActiveProbe,
            probed: true,
            cost: Some(0.0),
            error_class: None,
            http_status: Some(200),
            observed_at: Some(now()),
            probed_at: Some(now()),
            reason: None,
        }
    }

    /// The audit names the exact Kilo gateway host. This pure construction
    /// never probes it; it only pins what the capacity ref extracts from the
    /// production-shaped leg.
    #[test]
    fn kilo_404_capacity_ref_uses_the_exact_gateway_host_and_auth_scope() {
        let mut anonymous = leg(None, None);
        anonymous.base_url = "https://ai-gateway.kilo.ai/api/v1".parse().unwrap();
        anonymous.upstream_model = "recursive/flint-v1.0:free".into();
        anonymous.credential = "".into();
        let anonymous_ref = capacity_ref(&anonymous);
        assert_eq!(anonymous_ref.base_url_host, "ai-gateway.kilo.ai");
        assert_eq!(anonymous_ref.upstream_model, "recursive/flint-v1.0:free");
        assert_eq!(anonymous_ref.credential_scope, "anonymous");

        let mut keyed = leg(None, None);
        keyed.base_url = "https://ai-gateway.kilo.ai/api/v1".parse().unwrap();
        keyed.upstream_model = "inclusionai/ling-3.2-flash:free".into();
        keyed.credential = "kilo-external".into();
        let keyed_ref = capacity_ref(&keyed);
        assert_eq!(keyed_ref.base_url_host, "ai-gateway.kilo.ai");
        assert_eq!(keyed_ref.credential_scope, "kilo-external");
        assert_ne!(keyed_ref, anonymous_ref);

        let mut other_host = leg(None, None);
        other_host.base_url = "http://127.0.0.1:9/api/v1".parse().unwrap();
        other_host.upstream_model = keyed.upstream_model.clone();
        other_host.credential = keyed.credential.clone();
        assert_ne!(capacity_ref(&other_host), keyed_ref);
    }

    /// The gateway closes a leg at `now >= end`. The verifier judges the
    /// same instant the same way: a `free_until` that is exactly now is
    /// lapsed, not still open.
    #[test]
    fn free_until_equal_to_now_is_lapsed_like_the_gateway() {
        let leg = leg(None, Some(now()));
        let row = row(&leg, "m".into(), still_free(), now(), None);
        assert_eq!(row.free_status, FreeStatus::FreeExpiredStillActive);
        assert_eq!(row.classification, Classification::PromoExtended);
    }

    /// One instant before the end the offer is still open, on both sides.
    #[test]
    fn free_until_one_instant_ahead_is_still_open() {
        let leg = leg(None, Some(now() + Duration::from_secs(1)));
        let row = row(&leg, "m".into(), still_free(), now(), None);
        assert_eq!(row.free_status, FreeStatus::Ok);
        assert_eq!(row.classification, Classification::StillFree);
    }

    /// A leg the gateway already closed on its configured `expires_at` is
    /// not active, so a lapsed `free_until` on it is not a contradiction
    /// and must not raise `FREE_EXPIRED_STILL_ACTIVE`.
    #[test]
    fn free_until_lapsed_on_a_leg_closed_by_expires_at_is_not_still_active() {
        let leg = leg(
            Some(now() - Duration::from_secs(60)),
            Some(now() - Duration::from_secs(60)),
        );
        let row = row(&leg, "m".into(), still_free(), now(), None);
        assert_eq!(row.free_status, FreeStatus::Ok, "{row:?}");
    }

    /// The discovery overlay writes the provider's `expiration_date` into
    /// the leg state row, not the config. The doctor shows that instant as
    /// the leg's `free_until` and flags a lapsed one the same way it flags
    /// a config `free_until`: the two readers use one rule.
    #[test]
    fn a_leg_state_free_until_is_shown_as_the_leg_free_until() {
        let bare = leg(None, None);
        let row = llmux_types::LegRow {
            id: "leg".into(),
            state: llmux_types::LegState::Active,
            reason: None,
            park_cause: None,
            drift_cause: None,
            parked_until: None,
            free_until: Some(now() - Duration::from_secs(60)),
            free_until_source: Some("expiration_date".into()),
            upstream_model: None,
            credential: None,
            quarantine: false,
            missing_model_park: false,
            observed_at: now(),
        };
        let effective = llmux_types::leg_free_until(&bare, Some(&row));
        assert_eq!(effective, row.free_until);
        // The config's own date still wins over the row's.
        let configured = leg(None, Some(now() + Duration::from_secs(3_600)));
        assert_eq!(
            llmux_types::leg_free_until(&configured, Some(&row)),
            configured.free_until
        );
    }

    /// The boundary agrees with the gateway on `expires_at` too: at the
    /// instant itself the leg is closed and evidence of free service is an
    /// extension, not a clean `still_free`.
    #[test]
    fn expires_at_equal_to_now_is_expired_like_the_gateway() {
        let leg = leg(Some(now()), None);
        let row = row(&leg, "m".into(), still_free(), now(), None);
        assert_eq!(row.classification, Classification::PromoExtended);
    }

    /// The passive filter looks for an `expires_at` that has already passed.
    /// At the instant itself the leg is closed, so that expiry counts.
    #[test]
    fn latest_for_counts_an_expires_at_equal_to_now_as_passed() {
        let leg = leg(Some(now()), None);
        let mut passive = PassiveEvidence::default();
        let seen = Observation {
            at: now() - Duration::from_secs(60),
            kind: ObservationKind::Routed,
            status: Some(200),
        };
        passive.latest.insert("leg".into(), seen);
        // The leg expired at `now`, so a record from before it is ignored.
        assert!(passive.latest_for(&[&leg], now()).is_none());
        // One instant earlier the leg was still open and the record counts.
        let kept = passive.latest_for(&[&leg], now() - Duration::from_secs(1));
        assert!(matches!(kept, Some(Observation { at, status: Some(200), .. }) if at == seen.at));
    }

    #[test]
    fn probe_policy_admits_only_loopback_fixtures() {
        assert!(probe_policy("127.0.0.1").is_ok());
        assert!(probe_policy("localhost").is_ok());
        // A funded account is charged when a discount ends, so a reachable
        // billing error is not enough: no real host is probe-safe yet.
        for host in ["api.experientiallabs.ai", "freemodel.in", "openrouter.ai"] {
            assert!(probe_policy(host).is_err(), "{host} must not be probed");
        }
    }
}
