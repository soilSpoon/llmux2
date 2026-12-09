use llmux_config::{ConfigInventory, DeploymentInventory, ModelInventory};
use llmux_types::{Billing, FixedUnit, QuotaSpec};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub struct ExportOptions {
    pub config: PathBuf,
    pub request_log: Option<PathBuf>,
    pub runtime_deployments: Option<PathBuf>,
    pub traffic_classes: Option<PathBuf>,
    pub now: Option<String>,
    pub snapshot_at: Option<String>,
    pub no_request_log: bool,
}

pub fn run(options: ExportOptions) -> Result<String, String> {
    let config_input = input_provenance(&options.config);
    let inventory = ConfigInventory::load(&options.config)
        .map_err(|err| format!("loading config inventory failed: {err}"))?;
    let now = match options.now.as_deref() {
        Some(text) => OffsetDateTime::parse(text, &Rfc3339)
            .map_err(|err| format!("--now must be RFC 3339: {err}"))?,
        None => OffsetDateTime::now_utc(),
    };
    let snapshot_at = options
        .snapshot_at
        .as_deref()
        .map(|text| {
            OffsetDateTime::parse(text, &Rfc3339)
                .map_err(|err| format!("--snapshot-at must be RFC 3339: {err}"))
        })
        .transpose()?;
    // Runtime state captured after `--now` did not exist at the reported
    // instant, and the snapshot cannot say when it began.
    if snapshot_at.is_some_and(|at| at > now) {
        return Err("--snapshot-at must not be later than --now".into());
    }
    let explicit_log = options.request_log.is_some();
    let log_path = if options.no_request_log {
        None
    } else {
        options
            .request_log
            .clone()
            .or_else(|| inventory.request_log.clone())
    };
    let request_log_state = if options.no_request_log {
        "disabled_by_flag"
    } else if explicit_log {
        "provided"
    } else if log_path.is_some() {
        "configured_default"
    } else {
        "not_configured"
    };
    let request_log_input = log_path.as_ref().map(input_provenance);
    let traffic_input = options.traffic_classes.as_ref().map(input_provenance);
    let traffic_classes = match &options.traffic_classes {
        Some(path) => read_traffic_classes(path)?,
        None => HashMap::new(),
    };
    let log = match log_path {
        Some(path) => Some(read_request_log(
            &path,
            unix_ms(now),
            &traffic_classes,
            demand_models(&inventory),
            UsagePlan::new(&inventory, now),
        )?),
        None => None,
    };
    let runtime_input = options.runtime_deployments.as_ref().map(input_provenance);
    let runtime = match &options.runtime_deployments {
        Some(path) => Some(read_runtime_deployments(path)?),
        None => None,
    };
    let inputs = ExportInputs {
        config: config_input,
        request_log: request_log_input,
        request_log_state,
        runtime_deployments: runtime_input,
        runtime_snapshot_at: snapshot_at.map(|at| format_time(system_time(at))),
        traffic_classes: traffic_input,
    };
    let runtime = RuntimeView {
        by_id: runtime
            .as_ref()
            .map(|runtime| {
                runtime
                    .deployments
                    .iter()
                    .map(|deployment| (deployment.id.as_str(), deployment))
                    .collect()
            })
            .unwrap_or_default(),
        captured_at: snapshot_at,
    };
    let export = build_export(&inventory, log.as_ref(), &runtime, now, inputs);
    serde_json::to_string_pretty(&export).map_err(|err| format!("serializing export failed: {err}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamExport {
    generated_at: String,
    source: &'static str,
    inputs: ExportInputs,
    rows: Vec<UpstreamRow>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportInputs {
    config: InputProvenance,
    request_log: Option<InputProvenance>,
    request_log_state: &'static str,
    runtime_deployments: Option<InputProvenance>,
    runtime_snapshot_at: Option<String>,
    traffic_classes: Option<InputProvenance>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InputProvenance {
    path: String,
    modified_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamRow {
    model: String,
    provider_model_id: Option<String>,
    legs: Vec<ExportLeg>,
    free_or_membership: Option<&'static str>,
    quota_windows: Vec<QuotaWindowOut>,
    remaining_units: Option<u64>,
    reset_at: Option<String>,
    marginal_cost_per1k_req: Option<f64>,
    parked: Option<bool>,
    recent429: Option<Vec<Recent429>>,
    attempted_units1h: Option<u64>,
    attempted_units24h: Option<u64>,
    served_units1h: Option<u64>,
    served_units24h: Option<u64>,
    zero_candidate_units1h: Option<u64>,
    zero_candidate_units24h: Option<u64>,
    capacity_units_per_window: Option<u64>,
    capacity_saturation: Option<f64>,
    last_error_kind: Option<String>,
    median_failure_latency_ms: Option<u64>,
    traffic_class: Option<&'static str>,
    client_key_fingerprint: Option<String>,
    traffic_breakdown: Option<Vec<TrafficBreakdownOut>>,
    availability: BTreeMap<String, String>,
    field_sources: BTreeMap<String, String>,
    source: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportLeg {
    id: String,
    credential_id: Option<String>,
    provider: String,
    upstream_model: String,
    priority: i32,
    billing_declared: &'static str,
    free_or_membership: Option<&'static str>,
    classification_source: &'static str,
    classification_confidence: &'static str,
    host: Option<String>,
    shared_quota: Option<String>,
    parked: Option<bool>,
    park_reasons: Vec<&'static str>,
    reset_at: Option<String>,
    remaining_units: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct QuotaWindowOut {
    unit: &'static str,
    max: u64,
    span_secs: u64,
    kind: &'static str,
    scope: String,
    scope_id: String,
    anchor: Option<String>,
    /// Cents per million input and output tokens, for a `usd_cents` window.
    price: Option<PriceOut>,
    reset_at: Option<String>,
    used_units: Option<u64>,
    remaining_units: Option<u64>,
    source: &'static str,
    usage_source: Option<&'static str>,
    confidence: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Recent429 {
    at: String,
    count: u64,
    kind: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrafficBreakdownOut {
    traffic_class: String,
    client_key_fingerprint: Option<String>,
    classification_source: Option<String>,
    classification_confidence: Option<String>,
    attempted_units1h: u64,
    attempted_units24h: u64,
    served_units1h: u64,
    served_units24h: u64,
    zero_candidate_units1h: u64,
    zero_candidate_units24h: u64,
}

#[derive(Clone)]
struct TrafficClassRule {
    traffic_class: &'static str,
    source: Option<String>,
    confidence: Option<String>,
}

#[derive(Deserialize)]
struct RuntimeDeployments {
    deployments: Vec<RuntimeDeployment>,
}

/// An `/admin/deployments` snapshot. Its `cooldown_ms` is the remaining
/// cooldown when the snapshot was captured, which the payload does not
/// record, so `captured_at` comes only from `--snapshot-at`.
struct RuntimeView<'a> {
    by_id: HashMap<&'a str, &'a RuntimeDeployment>,
    captured_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct RuntimeDeployment {
    id: String,
    disabled: Option<bool>,
    not_provisioned: Option<bool>,
    expired: Option<bool>,
    cooldown_ms: Option<u64>,
}

#[derive(Deserialize)]
struct LogRecord {
    ts_ms: u64,
    model: String,
    client_key: Option<String>,
    outcome: String,
    error_kind: Option<String>,
    latency_ms: u64,
    attempts: u64,
    #[serde(default)]
    legs: Vec<LogLeg>,
}

#[derive(Deserialize)]
struct LogLeg {
    deployment: String,
    outcome: String,
}

struct LogData {
    models: HashMap<String, ModelLog>,
    usage: UsagePlan,
}

/// Request-unit quota windows the log can reconstruct, fixed before the log
/// is read so each leg send only bumps counters: memory scales with the
/// configured windows, not with the log's history.
#[derive(Default)]
struct UsagePlan {
    slots: HashMap<UsageKey, usize>,
    counters: Vec<ScopeUsage>,
    by_deployment: HashMap<String, Vec<usize>>,
}

#[derive(PartialEq, Eq, Hash)]
struct UsageKey {
    scope: String,
    scope_id: String,
    start_ms: u64,
    end_ms: u64,
    cutoff_ms: u64,
}

struct ScopeUsage {
    start_ms: u64,
    end_ms: u64,
    /// The window's unshifted start: coverage needs a send at or before it,
    /// even though a sliding window counts only from the next millisecond.
    cutoff_ms: u64,
    used: u64,
    /// Earliest leg send by any deployment drawing on the scope: the log
    /// covers the window for this scope only when it predates the start.
    first_ts: Option<u64>,
}

impl UsagePlan {
    fn new(inventory: &ConfigInventory, now: OffsetDateTime) -> Self {
        let mut plan = Self::default();
        let deployments = inventory.models.iter().flat_map(|model| &model.deployments);
        for deployment in deployments {
            for window in effective_windows(inventory, deployment) {
                if window.unit != "requests" {
                    continue;
                }
                let Some(key) = usage_key(&window, now) else {
                    continue;
                };
                if plan.slots.contains_key(&key) {
                    continue;
                }
                let slot = plan.counters.len();
                plan.counters.push(ScopeUsage {
                    start_ms: key.start_ms,
                    end_ms: key.end_ms,
                    cutoff_ms: key.cutoff_ms,
                    used: 0,
                    first_ts: None,
                });
                for id in scope_members(inventory, &window.scope, &window.scope_id) {
                    plan.by_deployment.entry(id).or_default().push(slot);
                }
                plan.slots.insert(key, slot);
            }
        }
        plan
    }

    fn record(&mut self, deployment: &str, ts_ms: u64) {
        let Some(slots) = self.by_deployment.get(deployment) else {
            return;
        };
        for &slot in slots {
            let usage = &mut self.counters[slot];
            usage.first_ts = Some(usage.first_ts.map_or(ts_ms, |first| first.min(ts_ms)));
            if (usage.start_ms..usage.end_ms).contains(&ts_ms) {
                usage.used += 1;
            }
        }
    }

    fn get(&self, window: &QuotaWindowOut, now: OffsetDateTime) -> Option<&ScopeUsage> {
        let slot = self.slots.get(&usage_key(window, now)?)?;
        self.counters.get(*slot)
    }
}

#[derive(Default)]
struct ModelLog {
    traffic: BTreeMap<TrafficKey, TrafficBucket>,
    attempted1h: u64,
    attempted24h: u64,
    served1h: u64,
    served24h: u64,
    zero1h: u64,
    zero24h: u64,
    failure_latencies24h: LatencyHistogram,
    last_error24h: Option<(u64, &'static str)>,
    recent429: BTreeMap<String, (u64, u64)>,
    /// Fingerprint buckets per traffic class, capped at `FINGERPRINT_BUCKETS`.
    keyed_buckets: HashMap<&'static str, usize>,
}

/// Distinct fingerprints kept per model name and traffic class; later new
/// fingerprints fold into one `other` bucket so memory and output stay
/// bounded however many keys the log holds. First-seen in log order wins.
const FINGERPRINT_BUCKETS: usize = 64;

/// Classes a traffic-class mapping may assign; anything else is rejected.
const TRAFFIC_CLASSES: [&str; 4] = ["ci_buyer_shaped", "synthetic_probe", "internal", "unknown"];

/// The request log's `error_kind` vocabulary (`error_kind` and
/// `upstream_error_kind` in `llmux-core`'s request log). Any other value is
/// exported as `unknown`, so out-of-contract log text never reaches output.
const LOG_ERROR_KINDS: [&str; 16] = [
    "unknown_model",
    "unsupported_stream",
    "invalid_request",
    "context_length_exceeded",
    "all_candidates_exhausted",
    "internal",
    "rate_limited",
    "quota_exhausted",
    "not_provisioned",
    "auth",
    "bad_request",
    "context_length",
    "server_error",
    "timeout",
    "connect_error",
    "stream_broken",
];

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct TrafficKey {
    traffic_class: &'static str,
    fingerprint: Fingerprint,
}

/// A log `client_key` as exported. Only the gateway's `key_<16 lowercase
/// hex>` form is echoed; anything else is redacted to `invalid`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Fingerprint {
    Absent,
    Key(String),
    Invalid,
    Other,
}

impl Fingerprint {
    fn parse(client_key: Option<&str>) -> Self {
        match client_key {
            None => Self::Absent,
            Some(key) if is_fingerprint(key) => Self::Key(key.to_string()),
            Some(_) => Self::Invalid,
        }
    }

    fn exported(&self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Key(key) => Some(key.clone()),
            Self::Invalid => Some("invalid".into()),
            Self::Other => Some("other".into()),
        }
    }
}

fn is_fingerprint(key: &str) -> bool {
    key.strip_prefix("key_").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// A JSON error without serde's message, which can quote the offending value.
fn json_error(err: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        err.classify(),
        err.line(),
        err.column()
    )
}

#[derive(Default)]
struct TrafficBucket {
    source: Option<String>,
    confidence: Option<String>,
    attempted1h: u64,
    attempted24h: u64,
    served1h: u64,
    served24h: u64,
    zero1h: u64,
    zero24h: u64,
}

impl TrafficBucket {
    fn ingest(&mut self, record: &LogRecord, in_hour: bool) {
        self.attempted24h += 1;
        self.attempted1h += u64::from(in_hour);
        if record.outcome == "routed" {
            self.served24h += 1;
            self.served1h += u64::from(in_hour);
        }
        if record.attempts == 0 {
            self.zero24h += 1;
            self.zero1h += u64::from(in_hour);
        }
    }
}

fn input_provenance(path: &PathBuf) -> InputProvenance {
    let modified_at = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(format_time);
    InputProvenance {
        path: path.display().to_string(),
        modified_at,
    }
}

fn read_traffic_classes(path: &PathBuf) -> Result<HashMap<String, TrafficClassRule>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("reading traffic classes {} failed: {err}", path.display()))?;
    let raw: HashMap<String, serde_json::Value> = serde_json::from_str(&text).map_err(|err| {
        format!(
            "traffic classes {} is invalid JSON: {}",
            path.display(),
            json_error(&err)
        )
    })?;
    // Mapping keys and values are never echoed: a malformed key may be key
    // material rather than a fingerprint.
    let mut rules = HashMap::new();
    for (fingerprint, value) in raw {
        if !is_fingerprint(&fingerprint) {
            return Err(
                "a traffic class mapping key is not a key_<16 lowercase hex> fingerprint".into(),
            );
        }
        let (class, source, confidence) = match value {
            serde_json::Value::String(class) => (class, None, None),
            serde_json::Value::Object(object) => {
                let get = |keys: &[&str]| {
                    keys.iter()
                        .find_map(|key| object.get(*key)?.as_str().map(str::to_string))
                };
                (
                    get(&["trafficClass", "traffic_class", "class"])
                        .ok_or("a traffic class mapping entry is missing trafficClass")?,
                    get(&["source", "classificationSource"]),
                    get(&["confidence", "classificationConfidence"]),
                )
            }
            _ => return Err("a traffic class mapping entry must be a string or object".into()),
        };
        let traffic_class = TRAFFIC_CLASSES
            .into_iter()
            .find(|known| *known == class)
            .ok_or("a traffic class mapping entry names an unknown trafficClass")?;
        rules.insert(
            fingerprint,
            TrafficClassRule {
                traffic_class,
                source,
                confidence,
            },
        );
    }
    Ok(rules)
}

fn read_request_log(
    path: &PathBuf,
    now_ms: u64,
    traffic_classes: &HashMap<String, TrafficClassRule>,
    demand_models: HashSet<String>,
    usage: UsagePlan,
) -> Result<LogData, String> {
    let day_start = now_ms.saturating_sub(86_400_000);
    let file = File::open(path)
        .map_err(|err| format!("reading request log {} failed: {err}", path.display()))?;
    let mut data = LogData {
        models: HashMap::new(),
        usage,
    };
    for (line_no, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|err| {
            format!(
                "reading request log {} line {} failed: {err}",
                path.display(),
                line_no + 1
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let record: LogRecord = serde_json::from_str(&line).map_err(|err| {
            format!(
                "request log {} line {} is invalid JSON: {}",
                path.display(),
                line_no + 1,
                json_error(&err)
            )
        })?;
        // `ts_ms` is written when routing finishes and `latency_ms` measures
        // from when it started, so quota (charged at admission) is attributed
        // to the start; the log keeps no per-leg send time, so a failover leg
        // admitted later in the same request is attributed to the start too.
        let sent_ms = record.ts_ms.saturating_sub(record.latency_ms);
        // A historical `--now` describes that instant: sends admitted later
        // must not reach quota windows, nor outcomes completed later demand.
        if sent_ms > now_ms {
            continue;
        }
        for leg in &record.legs {
            data.usage.record(&leg.deployment, sent_ms);
        }
        // Only configured names inside the demand day can reach a row, so
        // nothing else is retained however long the log is.
        if record.ts_ms <= now_ms
            && record.ts_ms >= day_start
            && demand_models.contains(&record.model)
        {
            let model = data.models.entry(record.model.clone()).or_default();
            model.ingest(&record, now_ms, traffic_classes);
        }
    }
    Ok(data)
}

impl ModelLog {
    fn ingest(
        &mut self,
        record: &LogRecord,
        now_ms: u64,
        traffic_classes: &HashMap<String, TrafficClassRule>,
    ) {
        let hour_start = now_ms.saturating_sub(3_600_000);
        let in_hour = record.ts_ms >= hour_start;
        let mut fingerprint = Fingerprint::parse(record.client_key.as_deref());
        let rule = match &fingerprint {
            Fingerprint::Key(key) => traffic_classes.get(key),
            _ => None,
        };
        let traffic_class = rule.map_or("unknown", |rule| rule.traffic_class);
        if let Fingerprint::Key(_) = fingerprint {
            let known = self.traffic.contains_key(&TrafficKey {
                traffic_class,
                fingerprint: fingerprint.clone(),
            });
            let keyed = self.keyed_buckets.entry(traffic_class).or_default();
            if !known {
                if *keyed < FINGERPRINT_BUCKETS {
                    *keyed += 1;
                } else {
                    fingerprint = Fingerprint::Other;
                }
            }
        }
        let bucket = self
            .traffic
            .entry(TrafficKey {
                traffic_class,
                fingerprint,
            })
            .or_default();
        bucket.source = rule.and_then(|rule| rule.source.clone());
        bucket.confidence = rule.and_then(|rule| rule.confidence.clone());
        bucket.ingest(record, in_hour);
        self.attempted24h += 1;
        self.attempted1h += u64::from(in_hour);
        if record.outcome == "routed" {
            self.served24h += 1;
            self.served1h += u64::from(in_hour);
        }
        if record.attempts == 0 {
            self.zero24h += 1;
            self.zero1h += u64::from(in_hour);
        }
        if record.outcome == "error" {
            self.failure_latencies24h.record(record.latency_ms);
            if let Some(kind) = &record.error_kind {
                let kind = LOG_ERROR_KINDS
                    .into_iter()
                    .find(|known| known == kind)
                    .unwrap_or("unknown");
                match self.last_error24h {
                    Some((at, _)) if at > record.ts_ms => {}
                    _ => self.last_error24h = Some((record.ts_ms, kind)),
                }
            }
        }
        let mut saw_leg_limit = false;
        for leg in &record.legs {
            if matches!(leg.outcome.as_str(), "rate_limited" | "quota_exhausted") {
                saw_leg_limit = true;
                let entry = self.recent429.entry(leg.outcome.clone()).or_default();
                entry.0 += 1;
                entry.1 = entry.1.max(record.ts_ms);
            }
        }
        if !saw_leg_limit && record.legs.is_empty() && record.outcome == "error" {
            if let Some(kind) = &record.error_kind {
                if matches!(kind.as_str(), "rate_limited" | "quota_exhausted") {
                    let entry = self.recent429.entry(kind.clone()).or_default();
                    entry.0 += 1;
                    entry.1 = entry.1.max(record.ts_ms);
                }
            }
        }
    }
}

fn read_runtime_deployments(path: &PathBuf) -> Result<RuntimeDeployments, String> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        format!(
            "reading runtime deployments {} failed: {err}",
            path.display()
        )
    })?;
    serde_json::from_str(&text).map_err(|err| {
        format!(
            "runtime deployments {} is invalid JSON: {}",
            path.display(),
            json_error(&err)
        )
    })
}

fn build_export(
    inventory: &ConfigInventory,
    log: Option<&LogData>,
    runtime: &RuntimeView,
    now: OffsetDateTime,
    inputs: ExportInputs,
) -> UpstreamExport {
    let rows = inventory
        .models
        .iter()
        .filter(|model| model.name.as_ref() != "*")
        .map(|model| build_row(inventory, model, log, runtime, now))
        .collect();
    UpstreamExport {
        generated_at: format_time(system_time(now)),
        source: "llmux2",
        inputs,
        rows,
    }
}

fn build_row(
    inventory: &ConfigInventory,
    model: &ModelInventory,
    log: Option<&LogData>,
    runtime: &RuntimeView,
    now: OffsetDateTime,
) -> UpstreamRow {
    let mut built_legs = Vec::new();
    let mut all_windows = Vec::new();
    for deployment in &model.deployments {
        let built = build_leg(inventory, deployment, log, runtime, now);
        all_windows.extend(built.windows.clone());
        built_legs.push(built);
    }
    let cooldown_unknown = built_legs.iter().any(|built| built.cooldown_unknown);
    // The gateway skips parked legs, so their quota cannot serve the row.
    let capacity_leg = built_legs
        .iter()
        .filter(|built| built.leg.parked != Some(true))
        .filter_map(|built| {
            built
                .leg
                .remaining_units
                .map(|remaining| (remaining, built))
        })
        .max_by_key(|(remaining, _)| *remaining)
        .map(|(_, built)| built);
    let (remaining_units, capacity) = capacity_leg
        .map(|built| {
            let capacity = built
                .windows
                .iter()
                .filter(|window| window.unit == "requests" && window.remaining_units.is_some())
                .max_by_key(|window| window.span_secs)
                .and_then(|window| {
                    window.used_units.map(|used| {
                        (
                            window.max,
                            if window.max == 0 {
                                None
                            } else {
                                Some(used as f64 / window.max as f64)
                            },
                        )
                    })
                });
            (built.leg.remaining_units, capacity)
        })
        .unwrap_or((None, None));
    let mut legs: Vec<_> = built_legs.into_iter().map(|built| built.leg).collect();
    legs.sort_by_key(|leg| leg.priority);

    let mut deduped = BTreeMap::new();
    for window in all_windows {
        // Fixed windows differing only in anchor phase are enforced
        // separately by the executor, so the anchor is part of the identity.
        let key = (
            window.scope.clone(),
            window.scope_id.clone(),
            window.unit,
            window.max,
            window.span_secs,
            window.kind,
            window.anchor.clone(),
        );
        deduped.entry(key).or_insert(window);
    }
    let quota_windows: Vec<_> = deduped.into_values().collect();

    let mut combined = CombinedLog::default();
    if let Some(log) = log {
        for name in
            std::iter::once(model.name.as_ref()).chain(model.aliases.iter().map(Arc::as_ref))
        {
            if let Some(model_log) = log.models.get(name) {
                combined.add(model_log);
            }
        }
    }

    // Leg resets carry runtime cooldown expiry as well as their windows. An
    // unplaceable cooldown may end before any of them, so none is earliest.
    let reset_at = if cooldown_unknown {
        None
    } else {
        earliest(
            quota_windows
                .iter()
                .map(|window| &window.reset_at)
                .chain(legs.iter().map(|leg| &leg.reset_at)),
        )
    };
    let classes: Vec<_> = legs.iter().map(|leg| leg.free_or_membership).collect();
    let free_or_membership = if classes.is_empty() || classes.iter().any(Option::is_none) {
        None
    } else if classes.iter().all(|class| *class == Some("free")) {
        Some("free")
    } else if classes.iter().all(|class| *class == Some("membership")) {
        Some("membership")
    } else {
        Some("mixed")
    };
    let marginal_cost = None;
    let parked = if !legs.is_empty() && legs.iter().all(|leg| leg.parked == Some(true)) {
        Some(true)
    } else if legs.iter().any(|leg| leg.parked == Some(false)) {
        Some(false)
    } else {
        None
    };

    let mut availability = BTreeMap::new();
    if remaining_units.is_none() {
        availability.insert(
            "remainingUnits".into(),
            "no leg has a fully reconstructable request-denominated remaining window; token windows cannot be converted to requests".into()
        );
    }
    if marginal_cost.is_none() {
        availability.insert(
            "marginalCostPer1kReq".into(),
            "direct paid prices are not present in llmux2 config, and the free/membership opportunity cost requires cross-model demand and value data outside this export".into(),
        );
    }
    if cooldown_unknown {
        availability.insert(
            "resetAt".into(),
            "the runtime snapshot reports cooldown_ms remaining at capture but not its capture time; pass --snapshot-at RFC3339 to place the cooldown expiry".into(),
        );
    }
    if parked.is_none() {
        availability.insert(
            "parked".into(),
            if cooldown_unknown {
                "a leg's cooldown may have ended since the snapshot; its capture time is unknown"
            } else {
                "live runtime disable/cooldown state was not supplied"
            }
            .into(),
        );
    }
    if log.is_none() {
        for field in [
            "recent429",
            "attemptedUnits1h",
            "attemptedUnits24h",
            "servedUnits1h",
            "servedUnits24h",
            "zeroCandidateUnits1h",
            "zeroCandidateUnits24h",
            "lastErrorKind",
            "medianFailureLatencyMs",
        ] {
            availability.insert(field.into(), "request_log was not provided".into());
        }
    }
    if capacity.is_none() {
        availability.insert(
            "capacityUnitsPerWindow".into(),
            "no request-denominated configured window has full-log coverage".into(),
        );
        availability.insert(
            "capacitySaturation".into(),
            "capacity usage is unknown without full-window request-log coverage".into(),
        );
    }
    let mut field_sources = BTreeMap::new();
    field_sources.insert("legs".into(), "config".into());
    field_sources.insert(
        "quotaWindows".into(),
        "config; usage reconstructed from request_log when coverage is complete".into(),
    );
    field_sources.insert(
        "remainingUnits".into(),
        "conservative single-leg lower bound; overlapping shared quota scopes are not summed"
            .into(),
    );
    field_sources.insert(
        "parked".into(),
        if runtime.by_id.is_empty() {
            "config disabled only; live runtime missing".into()
        } else {
            "runtime deployments plus config".into()
        },
    );
    if log.is_some() {
        field_sources.insert("demandAndFailureFields".into(), "request_log".into());
        field_sources.insert(
            "medianFailureLatencyMs".into(),
            "request_log; exact when below 128 ms, otherwise a log-linear histogram bucket midpoint within 1/128".into(),
        );
    }

    let (capacity_units, capacity_saturation) = match capacity {
        Some((units, saturation)) => (Some(units), saturation),
        None => (None, None),
    };
    let traffic_breakdown = log.map(|_| combined.traffic_breakdown());
    let traffic_class = traffic_breakdown.as_ref().and_then(|rows| {
        if rows.is_empty() {
            None
        } else if rows
            .iter()
            .all(|row| row.traffic_class == rows[0].traffic_class)
        {
            match rows[0].traffic_class.as_str() {
                "ci_buyer_shaped" => Some("ci_buyer_shaped"),
                "synthetic_probe" => Some("synthetic_probe"),
                "internal" => Some("internal"),
                _ => Some("unknown"),
            }
        } else {
            Some("mixed")
        }
    });
    let client_key_fingerprint = traffic_breakdown.as_ref().and_then(|rows| {
        (rows.len() == 1)
            .then(|| rows[0].client_key_fingerprint.clone())
            .flatten()
    });
    let recent429 = log.map(|_| combined.recent429());
    UpstreamRow {
        model: model.name.to_string(),
        provider_model_id: single_provider_model(model),
        legs,
        free_or_membership,
        quota_windows,
        remaining_units,
        reset_at,
        marginal_cost_per1k_req: marginal_cost,
        parked,
        recent429,
        attempted_units1h: log.map(|_| combined.attempted1h),
        attempted_units24h: log.map(|_| combined.attempted24h),
        served_units1h: log.map(|_| combined.served1h),
        served_units24h: log.map(|_| combined.served24h),
        zero_candidate_units1h: log.map(|_| combined.zero1h),
        zero_candidate_units24h: log.map(|_| combined.zero24h),
        capacity_units_per_window: capacity_units,
        capacity_saturation,
        last_error_kind: combined.last_error.clone(),
        median_failure_latency_ms: combined.median_failure_latency(),
        traffic_class,
        client_key_fingerprint,
        traffic_breakdown,
        availability,
        field_sources,
        source: "llmux2",
    }
}

struct BuiltLeg {
    leg: ExportLeg,
    windows: Vec<QuotaWindowOut>,
    /// A snapshot cooldown whose expiry cannot be placed without a capture time.
    cooldown_unknown: bool,
}

fn build_leg(
    inventory: &ConfigInventory,
    deployment: &DeploymentInventory,
    log: Option<&LogData>,
    runtime_view: &RuntimeView,
    now: OffsetDateTime,
) -> BuiltLeg {
    let runtime = runtime_view.by_id.get(deployment.id.as_ref()).copied();
    let mut windows = effective_windows(inventory, deployment);
    for window in &mut windows {
        fill_window_usage(window, log, now);
    }
    let expired = deployment
        .expires_at
        .is_some_and(|end| system_time(now) >= end)
        || runtime.and_then(|state| state.expired).unwrap_or(false);
    let mut reasons = Vec::new();
    // The admin API replaces the routing flag, so a snapshot's `disabled`
    // supersedes the config default it was initialised from.
    match runtime.and_then(|state| state.disabled) {
        Some(true) => reasons.push("disabled_at_runtime"),
        Some(false) => {}
        None => {
            if deployment
                .credential
                .as_ref()
                .and_then(|id| inventory.credentials.get(id))
                .is_some_and(|credential| credential.disabled)
            {
                reasons.push("credential_disabled_in_config");
            }
        }
    }
    if runtime
        .and_then(|state| state.not_provisioned)
        .unwrap_or(false)
    {
        reasons.push("not_provisioned");
    }
    if expired {
        reasons.push("expired");
    }
    let mut cooldown_unknown = false;
    let mut runtime_reset = None;
    if let Some(ms) = runtime.and_then(|state| state.cooldown_ms) {
        let expiry = runtime_view
            .captured_at
            .and_then(|at| at.checked_add(time::Duration::milliseconds(i64::try_from(ms).ok()?)));
        match expiry {
            Some(expiry) if expiry > now => {
                reasons.push("cooldown");
                runtime_reset = Some(format_time(system_time(expiry)));
            }
            Some(_) => {}
            None => cooldown_unknown = true,
        }
    }
    let parked = if !reasons.is_empty() {
        Some(true)
    } else if runtime.is_some() && !cooldown_unknown {
        Some(false)
    } else {
        None
    };
    // Window resets stay in `quotaWindows`; the combined reset is unknown
    // while an unplaceable cooldown may end first.
    let reset_at = if cooldown_unknown {
        None
    } else {
        earliest(
            windows
                .iter()
                .map(|window| &window.reset_at)
                .chain([&runtime_reset]),
        )
    };
    let has_token_window = windows.iter().any(|window| window.unit == "tokens");
    let has_windows = !windows.is_empty();
    let remaining = if has_windows && !has_token_window {
        windows
            .iter()
            .try_fold(u64::MAX, |minimum, window| {
                window
                    .remaining_units
                    .map(|remaining| minimum.min(remaining))
            })
            .and_then(|value| (value != u64::MAX).then_some(value))
    } else {
        None
    };
    BuiltLeg {
        leg: ExportLeg {
            id: deployment.id.to_string(),
            credential_id: deployment.credential.as_ref().map(ToString::to_string),
            provider: deployment.provider.0.to_string(),
            upstream_model: deployment.upstream_model.to_string(),
            priority: deployment.priority,
            billing_declared: match deployment.billing {
                Billing::Free => "free",
                Billing::Billed => "billed",
                // A personal subscription is not free capacity, but it is not
                // paid supply either; report the declaration verbatim so the
                // inventory claims neither.
                Billing::OwnedSubscription => "owned_subscription",
                Billing::Included => "included",
            },
            free_or_membership: plan_classification(deployment).0,
            classification_source: plan_classification(deployment).1,
            classification_confidence: plan_classification(deployment).2,
            host: host_from_url(&deployment.base_url),
            shared_quota: deployment.shared_quota.as_ref().map(ToString::to_string),
            parked,
            park_reasons: reasons,
            reset_at,
            remaining_units: remaining,
        },
        windows,
        cooldown_unknown,
    }
}

fn plan_classification(
    deployment: &DeploymentInventory,
) -> (Option<&'static str>, &'static str, &'static str) {
    let antigravity_subscription = deployment.provider.0.as_ref() == "antigravity"
        || deployment
            .base_url
            .contains("daily-cloudcode-pa.googleapis.com");
    if antigravity_subscription {
        (
            Some("membership"),
            "wo104-revenue-analyst-correction",
            "inferred",
        )
    } else if deployment.billing == Billing::Free {
        (
            Some("free"),
            "config_billing_declared_unverified",
            "inferred",
        )
    } else {
        (None, "config_billing_declared_unverified", "unknown")
    }
}

fn host_from_url(url: &str) -> Option<String> {
    url.split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(rest).to_string())
        .or_else(|| url.split('/').next().map(str::to_string))
        .filter(|host| !host.is_empty())
}

#[derive(Clone)]
struct WindowKey {
    unit: &'static str,
    max: u64,
    span_secs: u64,
    kind: &'static str,
    scope: String,
    scope_id: String,
    anchor: Option<SystemTime>,
    price: Option<PriceOut>,
}

/// USD per million tokens, as a plain number, for a `usd_cents` window.
#[derive(Clone, Copy, serde::Serialize)]
struct PriceOut {
    input: u32,
    output: u32,
}

fn effective_windows(
    inventory: &ConfigInventory,
    deployment: &DeploymentInventory,
) -> Vec<QuotaWindowOut> {
    let mut windows = Vec::new();
    push_spec_windows(
        &mut windows,
        deployment.quota.clone(),
        "deployment",
        deployment.id.to_string(),
    );
    if let Some(credential_id) = &deployment.credential {
        if let Some(credential) = inventory.credentials.get(credential_id) {
            push_spec_windows(
                &mut windows,
                credential.quota.clone(),
                "credential",
                credential_id.to_string(),
            );
        }
    }
    if let Some(shared_name) = &deployment.shared_quota {
        if let (Some(spec), Some(scope_id)) = (
            inventory.shared_quotas.get(shared_name),
            shared_scope_id(deployment),
        ) {
            push_spec_windows(&mut windows, spec.clone(), "shared_quota", scope_id);
        }
    }
    windows
}

/// The executor's shared-quota scope: the credential, or provider plus base
/// URL for anonymous legs.
fn shared_scope_id(deployment: &DeploymentInventory) -> Option<String> {
    let name = deployment.shared_quota.as_ref()?;
    Some(match &deployment.credential {
        Some(credential) => format!("credential:{credential}:{name}"),
        None => format!(
            "anonymous:{}:{}:{name}",
            deployment.provider.0, deployment.base_url
        ),
    })
}

/// The executor's route-local equivalence (`same_local_route` in
/// `llmux-core`): such deployments draw on one route-local window set.
fn same_local_route(a: &DeploymentInventory, b: &DeploymentInventory) -> bool {
    a.provider == b.provider
        && a.credential == b.credential
        && a.base_url == b.base_url
        && a.upstream_model == b.upstream_model
        && a.quota == b.quota
}

fn push_spec_windows(
    windows: &mut Vec<QuotaWindowOut>,
    spec: QuotaSpec,
    scope: &str,
    scope_id: String,
) {
    for (max, span, unit) in [
        (spec.rpm, 60, "requests"),
        (spec.rpd, 86_400, "requests"),
        (spec.tpm, 60, "tokens"),
        (spec.tpd, 86_400, "tokens"),
    ] {
        if let Some(max) = max {
            windows.push(window_out(WindowKey {
                unit,
                max: u64::from(max),
                span_secs: span,
                kind: "sliding",
                scope: scope.to_string(),
                scope_id: scope_id.clone(),
                anchor: None,
                price: None,
            }));
        }
    }
    for fixed in spec.fixed {
        windows.push(window_out(WindowKey {
            unit: match fixed.unit {
                FixedUnit::Requests => "requests",
                FixedUnit::Tokens => "tokens",
                FixedUnit::UsdCents => "usd_cents",
            },
            max: u64::from(fixed.max),
            span_secs: u64::from(fixed.span_secs),
            kind: "fixed",
            scope: scope.to_string(),
            scope_id: scope_id.clone(),
            anchor: Some(fixed.anchor),
            price: fixed.price.map(|price| PriceOut {
                input: price.input,
                output: price.output,
            }),
        }));
    }
}

fn window_out(key: WindowKey) -> QuotaWindowOut {
    QuotaWindowOut {
        unit: key.unit,
        max: key.max,
        span_secs: key.span_secs,
        kind: key.kind,
        scope: key.scope,
        scope_id: key.scope_id,
        anchor: key.anchor.map(format_time),
        price: key.price,
        reset_at: None,
        used_units: None,
        remaining_units: None,
        source: "config",
        usage_source: None,
        confidence: "configured_limit; usage unknown".into(),
    }
}

fn fill_window_usage(window: &mut QuotaWindowOut, log: Option<&LogData>, now: OffsetDateTime) {
    if window.kind == "fixed" {
        if let Some((_, end)) = window_bounds(window, now) {
            window.reset_at = Some(format_time(system_time(end)));
        }
    }
    if window.unit == "tokens" {
        window.confidence =
            "configured_limit; token usage cannot be reconstructed from the request-log contract"
                .into();
        return;
    }
    // The plan counts request sends only. A spend window sharing a request
    // window's scope and bounds would read that counter as cents spent.
    if window.unit != "requests" {
        window.confidence =
            "configured_limit; spend usage cannot be reconstructed from the request-log contract"
                .into();
        return;
    }
    let Some(log) = log else {
        window.confidence = "configured_limit; request_log not provided".into();
        return;
    };
    let Some(usage) = log.usage.get(window, now) else {
        return;
    };
    window.used_units = Some(usage.used);
    window.usage_source = Some("request_log");
    let full_coverage = usage.first_ts.is_some_and(|first| first <= usage.cutoff_ms);
    if full_coverage {
        window.remaining_units = Some(window.max.saturating_sub(usage.used));
        window.confidence = "configured_limit; request-unit usage reconstructed from a full window of request_log, assuming no writer drops".into();
    } else {
        window.confidence = "configured_limit; request_log has no send for this scope before the window start, so remainingUnits is unknown rather than overestimated".into();
    }
}

/// Millisecond counting bounds as a half-open `[start, end)` range. A sliding
/// window ending at `--now` covers `(now - span, now]`, so a send admitted
/// exactly at `--now` counts; a fixed window is `[start, reset)`.
fn usage_key(window: &QuotaWindowOut, now: OffsetDateTime) -> Option<UsageKey> {
    let (start, end) = window_bounds(window, now)?;
    let shift = u64::from(window.kind == "sliding");
    Some(UsageKey {
        scope: window.scope.clone(),
        scope_id: window.scope_id.clone(),
        start_ms: unix_ms(start).saturating_add(shift),
        end_ms: unix_ms(end).saturating_add(shift),
        cutoff_ms: unix_ms(start),
    })
}

fn window_bounds(
    window: &QuotaWindowOut,
    now: OffsetDateTime,
) -> Option<(OffsetDateTime, OffsetDateTime)> {
    let span = time::Duration::seconds(i64::try_from(window.span_secs).ok()?);
    if window.kind == "sliding" {
        return Some((now.checked_sub(span)?, now));
    }
    let anchor = OffsetDateTime::parse(window.anchor.as_deref()?, &Rfc3339).ok()?;
    fixed_bounds(anchor, window.span_secs, now)
}

/// Mirrors `Window::fixed_index` in `llmux-core`: the signed offset from the
/// anchor at nanosecond precision, floored by Euclidean division, so a
/// fractional-second anchor rolls over exactly at its boundary.
fn fixed_bounds(
    anchor: OffsetDateTime,
    span_secs: u64,
    now: OffsetDateTime,
) -> Option<(OffsetDateTime, OffsetDateTime)> {
    let span_secs = i64::try_from(span_secs.max(1)).ok()?;
    let span_nanos = i128::from(span_secs) * 1_000_000_000;
    let index = i64::try_from((now - anchor).whole_nanoseconds().div_euclid(span_nanos)).ok()?;
    let start = anchor.checked_add(time::Duration::seconds(index.checked_mul(span_secs)?))?;
    Some((
        start,
        start.checked_add(time::Duration::seconds(span_secs))?,
    ))
}

/// Inventory deployments that draw on a window scope, matching how the
/// executor shares windows: route-local windows across route-equivalent
/// deployments, credential windows per credential, and shared-quota windows
/// per shared scope.
fn scope_members(inventory: &ConfigInventory, scope: &str, scope_id: &str) -> BTreeSet<String> {
    let deployments = || inventory.models.iter().flat_map(|model| &model.deployments);
    let owner = deployments().find(|deployment| deployment.id.as_ref() == scope_id);
    deployments()
        .filter(|deployment| match scope {
            "deployment" => owner.is_some_and(|owner| same_local_route(owner, deployment)),
            "credential" => deployment.credential.as_deref() == Some(scope_id),
            "shared_quota" => shared_scope_id(deployment).as_deref() == Some(scope_id),
            _ => false,
        })
        .map(|deployment| deployment.id.to_string())
        .collect()
}

#[derive(Default)]
struct CombinedLog {
    traffic: BTreeMap<TrafficKey, TrafficBucket>,
    attempted1h: u64,
    attempted24h: u64,
    served1h: u64,
    served24h: u64,
    zero1h: u64,
    zero24h: u64,
    failure_latencies24h: LatencyHistogram,
    last_error: Option<String>,
    last_error_ts: u64,
    recent: BTreeMap<String, (u64, u64)>,
}

impl CombinedLog {
    fn add(&mut self, model: &ModelLog) {
        for (key, bucket) in &model.traffic {
            let out = self.traffic.entry(key.clone()).or_default();
            out.source = bucket.source.clone();
            out.confidence = bucket.confidence.clone();
            out.attempted1h += bucket.attempted1h;
            out.attempted24h += bucket.attempted24h;
            out.served1h += bucket.served1h;
            out.served24h += bucket.served24h;
            out.zero1h += bucket.zero1h;
            out.zero24h += bucket.zero24h;
        }
        self.attempted1h += model.attempted1h;
        self.attempted24h += model.attempted24h;
        self.served1h += model.served1h;
        self.served24h += model.served24h;
        self.zero1h += model.zero1h;
        self.zero24h += model.zero24h;
        self.failure_latencies24h.merge(&model.failure_latencies24h);
        if let Some((ts, kind)) = &model.last_error24h {
            if *ts >= self.last_error_ts {
                self.last_error_ts = *ts;
                self.last_error = Some((*kind).to_string());
            }
        }
        for (kind, (count, at)) in &model.recent429 {
            let entry = self.recent.entry(kind.clone()).or_default();
            entry.0 += count;
            entry.1 = entry.1.max(*at);
        }
    }

    fn traffic_breakdown(&self) -> Vec<TrafficBreakdownOut> {
        self.traffic
            .iter()
            .map(|(key, bucket)| TrafficBreakdownOut {
                traffic_class: key.traffic_class.to_string(),
                client_key_fingerprint: key.fingerprint.exported(),
                classification_source: bucket.source.clone(),
                classification_confidence: bucket.confidence.clone(),
                attempted_units1h: bucket.attempted1h,
                attempted_units24h: bucket.attempted24h,
                served_units1h: bucket.served1h,
                served_units24h: bucket.served24h,
                zero_candidate_units1h: bucket.zero1h,
                zero_candidate_units24h: bucket.zero24h,
            })
            .collect()
    }

    fn median_failure_latency(&self) -> Option<u64> {
        self.failure_latencies24h.median()
    }

    fn recent429(&self) -> Vec<Recent429> {
        self.recent
            .iter()
            .map(|(kind, (count, at))| Recent429 {
                at: format_time(SystemTime::UNIX_EPOCH + Duration::from_millis(*at)),
                count: *count,
                kind: kind.clone(),
            })
            .collect()
    }
}

/// Names whose demand can reach an exported row: configured models and aliases.
fn demand_models(inventory: &ConfigInventory) -> HashSet<String> {
    inventory
        .models
        .iter()
        .flat_map(|model| std::iter::once(&model.name).chain(&model.aliases))
        .map(ToString::to_string)
        .collect()
}

/// Failure latencies in log-linear buckets: 1 ms buckets through 255 ms, then
/// 64 buckets per power of two. Memory stays under ~3.9k buckets however many
/// failures the log holds. A median below 128 ms is exact, since neither middle
/// observation can then exceed 255 ms; otherwise a value is a bucket midpoint
/// within 1/128 of the observation.
#[derive(Default)]
struct LatencyHistogram {
    buckets: BTreeMap<u64, u64>,
    count: u64,
}

impl LatencyHistogram {
    /// Lower bound and width of the bucket holding `value`.
    fn bucket(value: u64) -> (u64, u64) {
        let shift = if value < 256 {
            0
        } else {
            (u64::BITS - value.leading_zeros()).saturating_sub(7)
        };
        ((value >> shift) << shift, 1 << shift)
    }

    fn record(&mut self, value: u64) {
        *self.buckets.entry(Self::bucket(value).0).or_default() += 1;
        self.count += 1;
    }

    fn merge(&mut self, other: &Self) {
        for (lower, count) in &other.buckets {
            *self.buckets.entry(*lower).or_default() += count;
        }
        self.count += other.count;
    }

    /// The bucket midpoint of the observation at 0-based `rank`.
    fn at_rank(&self, rank: u64) -> Option<u64> {
        let mut seen = 0;
        for (lower, count) in &self.buckets {
            seen += count;
            if rank < seen {
                return Some(lower + Self::bucket(*lower).1 / 2);
            }
        }
        None
    }

    fn median(&self) -> Option<u64> {
        match self.count {
            0 => None,
            count if count % 2 == 1 => self.at_rank(count / 2),
            count => {
                let low = u128::from(self.at_rank(count / 2 - 1)?);
                let high = u128::from(self.at_rank(count / 2)?);
                u64::try_from((low + high) / 2).ok()
            }
        }
    }
}

fn single_provider_model(model: &ModelInventory) -> Option<String> {
    let mut ids = model
        .deployments
        .iter()
        .map(|deployment| deployment.upstream_model.as_ref());
    let first = ids.next()?;
    ids.all(|id| id == first).then(|| first.to_string())
}

fn unix_ms(time: OffsetDateTime) -> u64 {
    u64::try_from(time.unix_timestamp_nanos() / 1_000_000).unwrap_or(u64::MAX)
}

fn system_time(time: OffsetDateTime) -> SystemTime {
    SystemTime::UNIX_EPOCH
        + Duration::from_nanos(u64::try_from(time.unix_timestamp_nanos()).unwrap_or(0))
}

/// The earliest of RFC 3339 instants, compared as times: lexical order
/// misplaces fractional seconds (`...00.5Z` sorts before `...00Z`).
fn earliest<'a>(times: impl IntoIterator<Item = &'a Option<String>>) -> Option<String> {
    times
        .into_iter()
        .flatten()
        .filter_map(|text| Some((OffsetDateTime::parse(text, &Rfc3339).ok()?, text)))
        .min_by_key(|(time, _)| *time)
        .map(|(_, text)| text.clone())
}

fn format_time(time: SystemTime) -> String {
    OffsetDateTime::from(time)
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

#[cfg(test)]
mod tests {
    use super::LatencyHistogram;

    #[test]
    fn failure_latency_histogram_is_bounded_and_close() {
        let mut small = LatencyHistogram::default();
        for value in [0, 20, 127] {
            small.record(value);
        }
        assert_eq!(small.median(), Some(20));

        let mut wide = LatencyHistogram::default();
        for value in 1..=1_000_000 {
            wide.record(value);
        }
        assert!(wide.buckets.len() < 4_000, "{} buckets", wide.buckets.len());
        let median = wide.median().unwrap();
        assert!(
            median.abs_diff(500_000) <= 500_000 / 128,
            "median {median} too far from 500000"
        );

        let mut merged = LatencyHistogram::default();
        merged.merge(&small);
        merged.merge(&small);
        assert_eq!(merged.median(), Some(20));
        assert_eq!(LatencyHistogram::default().median(), None);
    }

    #[test]
    fn failure_latency_median_below_128_ms_is_exact_across_the_boundary() {
        let mut straddling = LatencyHistogram::default();
        straddling.record(27);
        straddling.record(128);
        assert_eq!(straddling.median(), Some(77));
    }
}
