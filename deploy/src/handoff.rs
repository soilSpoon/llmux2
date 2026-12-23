use crate::{host::socket_address, probe, scoped_address_parts, ProbeModels, Result};
use llmux_config::{ConfigInventory, DeploymentInventory};
use llmux_types::{free_only_eligible, Billing, FixedUnit};
use serde_json::{json, Value};
use std::{
    cell::OnceCell,
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const INFERENCE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_FREE_PROBES: usize = 3;
const CLOUDFLARE_HOST: &str = "api.cloudflare.com";
const UTC_DAY_SECS: u32 = 86_400;
const WORKERS_RESERVE_PERCENT: u64 = 10;
const WORKERS_LOG_BYTES: u64 = 256 << 20;
const WORKERS_LOG_LINE_BYTES: u64 = 16 << 20;

struct Candidate {
    addr: SocketAddr,
    proc: PathBuf,
}

impl Candidate {
    fn new(listen: &str, pid: &str) -> Result<Self> {
        let (ip, scope, port) = scoped_address_parts(listen)?;
        let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
        let pid: u32 = pid.parse()?;
        if pid == 0 {
            return Err("missing candidate PID".into());
        }
        Ok(Self {
            addr: socket_address(ip, port, scope)?,
            proc: PathBuf::from(format!("/proc/{pid}")),
        })
    }

    fn connect(&self, deadline: Instant) -> io::Result<Option<TcpStream>> {
        let deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
        for _ in 0..60 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Ok(stream) = TcpStream::connect_timeout(&self.addr, remaining) else {
                return Ok(None);
            };
            let local = stream.local_addr()?;
            let remote = stream.peer_addr()?;
            // A SYN can complete before accept(2) gives the server an fd.
            let accept_deadline = deadline.min(Instant::now() + Duration::from_millis(100));
            loop {
                if let Some(inode) = accepted_inode(&self.proc, remote, local)? {
                    if owns_socket(&self.proc, &inode)? {
                        return Ok(Some(stream));
                    }
                    break;
                }
                if Instant::now() >= accept_deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(None)
    }
}

fn proc_endpoint(addr: SocketAddr, mapped: bool) -> String {
    let mut hex = match addr.ip() {
        IpAddr::V4(ip) if !mapped => format!("{:08X}", u32::from_ne_bytes(ip.octets())),
        ip => {
            let ip = match ip {
                IpAddr::V4(ip) => ip.to_ipv6_mapped(),
                IpAddr::V6(ip) => ip,
            };
            ip.octets()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| format!("{:08X}", u32::from_ne_bytes(*word)))
                .collect()
        }
    };
    use std::fmt::Write;
    write!(hex, ":{:04X}", addr.port()).unwrap();
    hex
}

fn accepted_inode(
    proc: &Path,
    server: SocketAddr,
    client: SocketAddr,
) -> io::Result<Option<String>> {
    for (table, mapped) in [("net/tcp", false), ("net/tcp6", true)] {
        if server.is_ipv6() && !mapped {
            continue;
        }
        let file = match File::open(proc.join(table)) {
            Err(error) if mapped && server.is_ipv4() && error.kind() == io::ErrorKind::NotFound => {
                continue;
            }
            result => result?,
        };
        let local = proc_endpoint(server, mapped);
        let peer = proc_endpoint(client, mapped);
        for line in BufReader::new(file).lines().skip(1) {
            let line = line?;
            let mut fields = line.split_whitespace().skip(1);
            if fields.next() == Some(local.as_str())
                && fields.next() == Some(peer.as_str())
                && fields.next() == Some("01")
            {
                if let Some(inode) = fields.nth(5).filter(|&inode| inode != "0") {
                    return Ok(Some(inode.to_owned()));
                }
            }
        }
    }
    Ok(None)
}

fn owns_socket(proc: &Path, inode: &str) -> io::Result<bool> {
    let socket = format!("socket:[{inode}]");
    for entry in fs::read_dir(proc.join("fd"))? {
        match fs::read_link(entry?.path()) {
            Ok(target) if target == Path::new(&socket) => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn draining(response: &probe::Response) -> bool {
    response.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("connection")
            && value
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("close"))
    })
}

pub(super) fn health(listen: &str, pid: &str) -> Result<bool> {
    let candidate = Candidate::new(listen, pid)?;
    let Some(stream) = candidate.connect(Instant::now() + CONNECT_TIMEOUT)? else {
        return Ok(false);
    };
    let response = probe::request_on(
        stream,
        &candidate.addr.to_string(),
        "GET",
        "/healthz",
        None,
        None,
        false,
        true,
        Instant::now() + CONNECT_TIMEOUT,
    );
    Ok(response.is_ok_and(|r| r.status == 200 && r.body == b"ok" && !draining(&r)))
}

fn require_ok(response: &probe::Response, path: &str) -> Result<()> {
    if response.status != 200 {
        return Err(format!("new slot {path} probe returned HTTP {}", response.status).into());
    }
    Ok(())
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic())
}

fn candidate_toml(config: &[u8]) -> Result<toml::Value> {
    std::str::from_utf8(config)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or_else(|| "cannot read candidate configuration for the deploy probe".into())
}

pub(super) fn check_billed_model(config: &[u8], model: &str) -> Result<()> {
    let config = candidate_toml(config)?;
    if upgrade_requests(&config).any(|request| request == model) {
        return Err("billed probe model has a configured model upgrade; choose an exact model without substitution".into());
    }
    Ok(())
}

fn upgrade_requests(config: &toml::Value) -> impl Iterator<Item = &str> {
    config
        .get("model_upgrades")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|upgrade| upgrade.get("request").and_then(toml::Value::as_str))
}

struct KeyReferences<'a> {
    root: &'a Path,
    proc: &'a Path,
    environment: OnceCell<Option<Vec<u8>>>,
}

impl<'a> KeyReferences<'a> {
    fn new(root: &'a Path, proc: &'a Path) -> Self {
        Self {
            root,
            proc,
            environment: OnceCell::new(),
        }
    }

    fn resolve(&self, reference: &str) -> std::result::Result<Option<String>, ()> {
        let Some((kind, name)) = reference
            .split_once(':')
            .filter(|(_, name)| !name.is_empty())
        else {
            return Ok(None);
        };
        let value = match kind {
            "file" => Some(fs::read_to_string(self.root.join(name)).map_err(|_| ())?),
            "env" => self
                .environment
                .get_or_init(|| fs::read(self.proc.join("environ")).ok())
                .as_deref()
                .ok_or(())?
                .split(|&byte| byte == 0)
                .find_map(|entry| entry.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
                .and_then(|value| std::str::from_utf8(value).ok())
                .map(str::to_owned),
            _ => None,
        };
        Ok(value.and_then(|mut value| {
            value.truncate(value.trim_end_matches(['\r', '\n']).len());
            valid_key(&value).then_some(value)
        }))
    }
}

fn probe_key(keys: &KeyReferences<'_>, config: &[u8]) -> Result<String> {
    match fs::read_to_string(keys.root.join("client.key")) {
        Ok(value) if valid_key(value.trim()) => return Ok(value.trim().to_owned()),
        Ok(_) => return Err("invalid deploy probe client.key".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot read deploy probe client.key: {error}").into()),
    }
    let config = candidate_toml(config)?;
    config
        .get("server")
        .and_then(|server| server.get("client_keys"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .find_map(|reference| keys.resolve(reference).ok().flatten())
        .ok_or_else(|| "no usable candidate client key for the deploy probe".into())
}

enum FreeRoute {
    Standard(BTreeSet<String>),
    Workers(WorkersProbe),
}

struct WorkersProbe {
    log: Option<PathBuf>,
    outgoing_log: Option<Option<PathBuf>>,
    siblings: BTreeSet<Arc<str>>,
    daily_cap: u64,
}

fn workers_account(url: &url::Url) -> Option<&str> {
    if url.scheme() != "https"
        || url.host_str()?.trim_end_matches('.') != CLOUDFLARE_HOST
        || url.port().is_some()
    {
        return None;
    }
    url.path()
        .trim_end_matches('/')
        .strip_prefix("/client/v4/accounts/")?
        .strip_suffix("/ai/v1")
        .filter(|account| !account.is_empty() && !account.contains('/'))
}

impl WorkersProbe {
    fn new(
        inventory: &ConfigInventory,
        live: &ConfigInventory,
        leg: &DeploymentInventory,
        account: &str,
    ) -> Option<Self> {
        let credential = leg.credential.as_ref()?;
        let quota = &inventory.credentials.get(credential)?.quota;
        let daily_cap = quota
            .fixed
            .iter()
            .filter(|window| {
                window.unit == FixedUnit::Tokens
                    && window.span_secs == UTC_DAY_SECS
                    && window
                        .anchor
                        .duration_since(UNIX_EPOCH)
                        .is_ok_and(|anchor| {
                            anchor.as_secs().is_multiple_of(u64::from(UTC_DAY_SECS))
                                && anchor.subsec_nanos() == 0
                        })
            })
            .map(|window| quota.park_at(window.max))
            .min()
            .filter(|&cap| cap > 0)?;
        let siblings_in = |inventory: &ConfigInventory| {
            inventory
                .models
                .iter()
                .flat_map(|model| &model.deployments)
                .filter(|dep| {
                    dep.credential.as_ref() == Some(credential)
                        || url::Url::parse(&dep.base_url)
                            .ok()
                            .is_some_and(|url| workers_account(&url) == Some(account))
                })
                .map(|dep| Arc::clone(&dep.id))
                .collect::<BTreeSet<_>>()
        };
        let outgoing_siblings = siblings_in(live);
        let outgoing_log = (!outgoing_siblings.is_empty()).then(|| live.request_log.clone());
        let mut siblings = siblings_in(inventory);
        siblings.extend(outgoing_siblings);
        Some(Self {
            log: inventory.request_log.clone(),
            outgoing_log,
            siblings,
            daily_cap,
        })
    }

    fn daily_usage(&self, root: &Path) -> Option<u64> {
        let day_ms = u64::from(UTC_DAY_SECS) * 1000;
        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
        .ok()?;
        let start = now_ms / day_ms * day_ms;
        let log = fs::canonicalize(root.join(self.log.as_ref()?)).ok()?;
        let mut usage = self.usage_since(&log, start, WORKERS_LOG_BYTES)?;
        if let Some(outgoing) = &self.outgoing_log {
            let outgoing = fs::canonicalize(root.join(outgoing.as_ref()?)).ok()?;
            if outgoing != log {
                usage =
                    usage.saturating_add(self.usage_since(&outgoing, start, WORKERS_LOG_BYTES)?);
            }
        }
        Some(usage)
    }

    fn usage_since(&self, log: &Path, start: u64, byte_limit: u64) -> Option<u64> {
        let file = File::open(log).ok()?;
        let len = file.metadata().ok()?.len();
        // Stream records may be appended out of timestamp order.
        if len == 0 || len > byte_limit {
            return None;
        }
        let mut reader = BufReader::new(file.take(len));
        let mut line = Vec::new();
        let mut usage = 0u64;
        loop {
            line.clear();
            let bytes = (&mut reader)
                .take(WORKERS_LOG_LINE_BYTES)
                .read_until(b'\n', &mut line)
                .ok()?;
            if bytes == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                return None;
            }
            let value: Value = serde_json::from_slice(&line).ok()?;
            let ts = value["ts_ms"].as_u64()?;
            if ts < start {
                continue;
            }
            let legs = value["legs"].as_array()?;
            let mut charged_legs = legs.iter().filter(|leg| {
                leg["deployment"]
                    .as_str()
                    .is_some_and(|dep| self.siblings.contains(dep))
            });
            let Some(leg) = charged_legs.next() else {
                continue;
            };
            // Usage describes the final successful leg only, not any failed sends.
            if charged_legs.next().is_some()
                || leg["outcome"] != "routed"
                || value["outcome"] != "routed"
                || value["deployment"] != leg["deployment"]
            {
                return None;
            }
            usage = usage.saturating_add(value["usage"]["input_tokens"].as_u64()?);
        }
        (reader.into_inner().limit() == 0).then_some(usage)
    }

    fn skip_reason(&self, root: &Path) -> Option<&'static str> {
        let Some(used) = self.daily_usage(root) else {
            return Some("shared daily token usage unavailable");
        };
        let reserve = (self.daily_cap * WORKERS_RESERVE_PERCENT).div_ceil(100);
        (self.daily_cap.saturating_sub(used) < reserve)
            .then_some("insufficient shared daily token headroom")
    }
}

fn free_probe_upstreams(
    keys: &KeyReferences<'_>,
    config: &[u8],
    live_config: &[u8],
    key: &str,
) -> Result<HashMap<String, FreeRoute>> {
    let toml = candidate_toml(config)?;
    let upgrades: BTreeSet<_> = upgrade_requests(&toml).collect();
    // Discovery can list models that reject the authenticated key at chat time.
    let restricted: BTreeSet<_> = toml
        .get("models")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let allowed = model.get("allowed_keys")?.as_array()?;
            let may_authorize = allowed
                .iter()
                .filter_map(toml::Value::as_str)
                // If the reference cannot be read, leave authorization to the candidate.
                .any(|reference| match keys.resolve(reference) {
                    Ok(value) => value.as_deref() == Some(key),
                    Err(()) => true,
                });
            if may_authorize {
                return None;
            }
            model.get("name")?.as_str()
        })
        .collect();
    let inventory = std::str::from_utf8(config)
        .ok()
        .and_then(|text| ConfigInventory::parse(text).ok())
        .ok_or("cannot read candidate upstream inventory for the deploy probe")?;
    let live_inventory = std::str::from_utf8(live_config)
        .ok()
        .and_then(|text| ConfigInventory::parse(text).ok());
    let mut routes = HashMap::new();
    for model in &inventory.models {
        if upgrades.contains(model.name.as_ref())
            || restricted.contains(model.name.as_ref())
            || probe::scarce_claude(&model.name)
        {
            continue;
        }
        let mut free_legs = model
            .deployments
            .iter()
            .filter(|leg| free_only_eligible(leg.billing, leg.balance_consuming, false));
        let workers = free_legs
            .next()
            .filter(|leg| {
                free_legs.next().is_none() && leg.billing == Billing::Free && !leg.fallback
            })
            .and_then(|leg| {
                let url = url::Url::parse(&leg.base_url).ok()?;
                WorkersProbe::new(
                    &inventory,
                    live_inventory.as_ref()?,
                    leg,
                    workers_account(&url)?,
                )
            });
        if let Some(workers) = workers {
            routes.insert(model.name.to_string(), FreeRoute::Workers(workers));
            continue;
        }
        // A model earns a free-only route only when a leg passes the same
        // gate the router and the catalog ask, so an `included` leg counts
        // exactly as it does there.
        if !model
            .deployments
            .iter()
            .any(|leg| free_only_eligible(leg.billing, leg.balance_consuming, false))
        {
            continue;
        }
        // Routing can use any free leg, including a fallback, but the probe
        // speaks for free-only requests, which a balance-spending leg never
        // serves.
        let hosts: Option<BTreeSet<_>> = model
            .deployments
            .iter()
            .filter(|leg| free_only_eligible(leg.billing, leg.balance_consuming, false))
            .map(|leg| {
                let url = url::Url::parse(&leg.base_url).ok()?;
                let host = url.host_str()?.trim_end_matches('.');
                (host != CLOUDFLARE_HOST).then(|| host.to_owned())
            })
            .collect();
        if let Some(hosts) = hosts.filter(|hosts| !hosts.is_empty()) {
            routes.insert(model.name.to_string(), FreeRoute::Standard(hosts));
        }
    }
    Ok(routes)
}

/// The canonical models a billed probe may chat with, from the catalog's
/// `data` array: the selected name when the catalog labels it `billed`, or
/// when a regular leg of it spends money while the label still says `free`
/// (a prepaid balance pays the meter).
fn billed_probe_targets<'a>(
    selected: &str,
    listed: &'a [Value],
    spendable: &BTreeSet<String>,
) -> Vec<&'a str> {
    listed
        .iter()
        .filter_map(|entry| {
            let model = entry["id"].as_str()?;
            let canonical = entry["root"].as_str().is_none_or(|root| root == model);
            (canonical
                && model == selected
                && (entry["billing"] == "billed" || spendable.contains(model)))
            .then_some(model)
        })
        .collect()
}

/// The canonical models whose regular supply spends money: a leg bills
/// `billed`, or a prepaid balance pays for it (`balance_consuming`, which
/// advertises as `free`). A fallback leg is not proof, since it never serves
/// a plain lookup.
fn billed_spendable_models(config: &[u8]) -> Result<BTreeSet<String>> {
    const UNREADABLE: &str = "cannot read candidate upstream inventory for the deploy probe";
    let inventory = std::str::from_utf8(config)
        .map_err(|_| UNREADABLE)
        .and_then(|text| ConfigInventory::parse(text).map_err(|_| UNREADABLE))?;
    Ok(inventory
        .models
        .iter()
        .filter(|model| {
            model
                .deployments
                .iter()
                .any(|leg| !leg.fallback && (leg.billing.spends_money() || leg.balance_consuming))
        })
        .map(|model| model.name.to_string())
        .collect())
}

fn completion_failure(response: &probe::Response, workers: bool) -> Option<&'static str> {
    let Ok(completion) = serde_json::from_slice::<Value>(&response.body) else {
        return Some("invalid chat response");
    };
    if workers && !completion["error"].is_null() {
        return Some("chat error");
    }
    let workers_generated_output = workers
        && ["completion_tokens", "output_tokens"]
            .into_iter()
            .any(|field| {
                completion["usage"][field]
                    .as_u64()
                    .is_some_and(|tokens| tokens > 0)
            });
    (!completion["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            let finish_reason = &choice["finish_reason"];
            let Some(message) = choice["message"].as_object() else {
                return false;
            };
            if workers
                && (matches!(
                    finish_reason.as_str(),
                    Some("content_filter" | "error" | "failed")
                ) || message
                    .get("refusal")
                    .and_then(Value::as_str)
                    .is_some_and(|refusal| !refusal.is_empty()))
            {
                return false;
            }
            let accepts_blank =
                workers_generated_output && (finish_reason.is_null() || finish_reason.is_string());
            match message.get("content") {
                Some(Value::String(content)) => !content.trim().is_empty() || accepts_blank,
                None | Some(Value::Null) => accepts_blank,
                _ => false,
            }
        })
    }))
    .then_some("no completion")
}

fn json_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn refusal_metadata(response: &probe::Response) -> Value {
    let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
        return json!({"status": response.status, "body_type": "invalid_json"});
    };
    let usage = body["usage"].as_object();
    let counts = [
        "prompt_tokens",
        "completion_tokens",
        "input_tokens",
        "output_tokens",
        "total_tokens",
    ]
    .into_iter()
    .filter_map(|key| Some((key.to_owned(), json!(usage?.get(key)?.as_u64()))))
    .collect::<serde_json::Map<_, _>>();
    let other_usage_keys = usage.map_or(0, |fields| fields.len() - counts.len());
    let choices = body["choices"].as_array();
    let choice_fields = choices
        .into_iter()
        .flatten()
        .take(3)
        .map(|choice| {
            let reason = choice.get("finish_reason");
            let reason_label = match reason.and_then(Value::as_str) {
                Some(reason) => [
                    "stop",
                    "length",
                    "eos",
                    "content_filter",
                    "error",
                    "failed",
                    "tool_calls",
                    "function_call",
                ]
                .into_iter()
                .find(|&known| reason == known)
                .unwrap_or("other"),
                None => json_type(reason),
            };
            let message = &choice["message"];
            let content = message.get("content");
            let present = ["content", "reasoning", "reasoning_content", "refusal"]
                .into_iter()
                .filter(|field| message.get(*field).is_some())
                .collect::<Vec<_>>();
            json!({
                "finish_reason": reason_label,
                "message_type": json_type(choice.get("message")),
                "content_type": json_type(content),
                "content_length": content.and_then(Value::as_str).map(str::len),
                "refusal_length": message.get("refusal").and_then(Value::as_str).map(str::len),
                "message_fields": present,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "status": response.status,
        "usage_type": json_type(body.get("usage")),
        "usage": counts,
        "other_usage_keys": other_usage_keys,
        "choices_type": json_type(body.get("choices")),
        "choice_count": choices.map_or(0, Vec::len),
        "choices": choice_fields,
        "output_type": json_type(body.get("output")),
    })
}

/// The canonical free models the active slot (alone on `listen`) lists for
/// the probe key under the free-only header. Read before any candidate
/// starts, so the shared listener reaches the active slot alone. Only a
/// file-backed probe key resolves here: `env:` references read the
/// candidate's process, which does not exist yet, so they skip the
/// comparison (`None`) rather than guess a key.
pub(super) fn active_free_models(
    root: &Path,
    listen: &str,
    config: &[u8],
) -> Result<Option<usize>> {
    let keys = KeyReferences::new(root, Path::new("/nonexistent"));
    let Ok(key) = probe_key(&keys, config) else {
        return Ok(None);
    };
    let deadline = Instant::now() + INFERENCE_TIMEOUT;
    let stream = TcpStream::connect_timeout(&socket_address_of(listen)?, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let response = probe::request_on(
        stream,
        listen,
        "GET",
        "/v1/models",
        Some(&key),
        None,
        true,
        false,
        deadline,
    )?;
    Ok(free_model_count(&response))
}

/// The same count for the candidate, through the socket its PID owns.
pub(super) fn candidate_free_models(
    root: &Path,
    listen: &str,
    pid: &str,
    config: &[u8],
) -> Result<usize> {
    let candidate = Candidate::new(listen, pid)?;
    let keys = KeyReferences::new(root, &candidate.proc);
    let key = probe_key(&keys, config)?;
    let deadline = Instant::now() + INFERENCE_TIMEOUT;
    let stream = candidate
        .connect(deadline)?
        .ok_or("cannot connect model discovery to new slot")?;
    let response = probe::request_on(
        stream,
        &candidate.addr.to_string(),
        "GET",
        "/v1/models",
        Some(&key),
        None,
        true,
        false,
        deadline,
    )?;
    free_model_count(&response)
        .ok_or_else(|| "new slot lists no model catalog for the deploy probe key".into())
}

/// Canonical `billing = "free"` entries of a `/v1/models` reply, or `None`
/// when the reply is not a catalog: that is no evidence about a candidate.
fn free_model_count(response: &probe::Response) -> Option<usize> {
    free_models_in(response.status, &response.body)
}

/// The canonical free models in a `/v1/models` body. An entry is canonical
/// when it is not an alias: `root` is absent, or names the entry itself. The
/// 2026-12-08 builds wrote `root` as the base model id; an operator script
/// that day read it as a boolean, so a boolean `root` (`true` = canonical,
/// `false` = alias) is counted with the same meaning.
fn free_models_in(status: u16, body: &[u8]) -> Option<usize> {
    if status != 200 {
        return None;
    }
    let catalog: Value = serde_json::from_slice(body).ok()?;
    Some(
        catalog["data"]
            .as_array()?
            .iter()
            .filter(|entry| {
                let Some(model) = entry["id"].as_str() else {
                    return false;
                };
                let canonical = match &entry["root"] {
                    Value::Bool(root) => *root,
                    Value::String(root) => root == model,
                    _ => true,
                };
                canonical && entry["billing"] == "free"
            })
            .count(),
    )
}

fn socket_address_of(listen: &str) -> Result<SocketAddr> {
    let (host, scope, port) = scoped_address_parts(listen)?;
    let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
    Ok(socket_address(host, port, scope)?)
}

/// Whether the readiness probe speaks as a free-only request: only the free
/// probe does. A billed probe chats without the free-only header so the
/// gateway may route it to metered or balance-backed supply.
fn probe_free_only(probes: ProbeModels<'_>) -> bool {
    matches!(probes, ProbeModels::Free(_))
}

pub(super) fn inference(
    root: &Path,
    listen: &str,
    pid: &str,
    config: &[u8],
    live_config: &[u8],
    probes: ProbeModels<'_>,
) -> Result<()> {
    let free_only = probe_free_only(probes);
    let candidate = Candidate::new(listen, pid)?;
    let keys = KeyReferences::new(root, &candidate.proc);
    let key = probe_key(&keys, config)?;
    let addr = candidate.addr.to_string();
    let request =
        |method: &str, path: &str, body: Option<&str>, deadline| -> Result<probe::Response> {
            let stream = candidate
                .connect(deadline)?
                .ok_or("cannot connect inference probe to new slot")?;
            probe::request_on(
                stream,
                &addr,
                method,
                path,
                Some(&key),
                body,
                free_only,
                true,
                deadline,
            )
        };
    let discovery = request(
        "GET",
        "/v1/models",
        None,
        Instant::now() + INFERENCE_TIMEOUT,
    )?;
    if draining(&discovery) {
        return Err("new slot began draining during the inference probe".into());
    }
    require_ok(&discovery, "/v1/models")?;
    let catalog: Value = serde_json::from_slice(&discovery.body)?;
    let listed = catalog["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let models = match probes {
        ProbeModels::Billed(selected) => {
            billed_probe_targets(selected, listed, &billed_spendable_models(config)?)
        }
        ProbeModels::Free(_) => listed
            .iter()
            .filter_map(|entry| {
                let model = entry["id"].as_str()?;
                let canonical = entry["root"].as_str().is_none_or(|root| root == model);
                (canonical && entry["billing"] == "free").then_some(model)
            })
            .collect(),
    };
    let mut attempts = Vec::new();
    let mut workers_attempt = None;
    match probes {
        ProbeModels::Billed(_) => {
            if let Some(model) = models.first() {
                attempts.push((*model, BTreeSet::new()));
            }
        }
        ProbeModels::Free(pinned) => {
            let mut routes = free_probe_upstreams(&keys, config, live_config, &key)?;
            let ordered = if pinned.is_empty() {
                models
            } else {
                pinned
                    .iter()
                    .map(String::as_str)
                    .filter(|model| models.contains(model))
                    .collect()
            };
            let mut used = BTreeSet::new();
            for model in ordered {
                match routes.remove(model) {
                    Some(FreeRoute::Standard(hosts)) if used.is_disjoint(&hosts) => {
                        used.extend(hosts.iter().cloned());
                        attempts.push((model, hosts));
                        if attempts.len() == MAX_FREE_PROBES {
                            workers_attempt = None;
                            break;
                        }
                    }
                    Some(FreeRoute::Workers(probe)) if workers_attempt.is_none() => {
                        workers_attempt = Some((model, probe));
                    }
                    _ => {}
                }
            }
        }
    }
    drop(keys);
    if attempts.is_empty() && workers_attempt.is_none() {
        return Err(match probes {
            ProbeModels::Billed(_) => "new slot does not list the selected canonical billed model for the deploy probe key",
            ProbeModels::Free(_) => "new slot exposes no eligible free model for the deploy probe key and selected models; only use --probe-billed-model MODEL to authorize a potentially billed chat",
        }.into());
    }
    let count = attempts.len() + usize::from(workers_attempt.is_some());
    let workers = workers_attempt.as_ref().map(|(model, probe)| {
        (
            *model,
            BTreeSet::from([CLOUDFLARE_HOST.to_owned()]),
            Some(probe),
        )
    });
    let attempts = attempts
        .into_iter()
        .map(|(model, hosts)| (model, hosts, None));
    let mut attempted = 0;
    for (model, hosts, workers) in attempts.chain(workers) {
        let (prompt, max_tokens) = if let Some(workers) = workers {
            if let Some(reason) = workers.skip_reason(root) {
                eprintln!("llmux2: skipping Workers AI readiness chat: {reason}");
                break;
            }
            ("Hi", 1)
        } else {
            (probe::PROMPT, probe::TOKEN_LIMIT)
        };
        attempted += 1;
        let body = json!({"model": model, "messages": [{"role":"user","content":prompt}],
            "max_tokens":max_tokens, "stream":false})
        .to_string();
        let result = request(
            "POST",
            "/v1/chat/completions",
            Some(&body),
            Instant::now() + INFERENCE_TIMEOUT,
        );
        let (outcome, success, is_draining) = match &result {
            Ok(response) if draining(response) => ("candidate draining".to_owned(), false, true),
            Ok(response) if response.status != 200 => {
                (format!("HTTP {}", response.status), false, false)
            }
            Ok(response) => match completion_failure(response, workers.is_some()) {
                Some(reason) => (format!("HTTP 200: {reason}"), false, false),
                None => ("HTTP 200: completion".to_owned(), true, false),
            },
            Err(_) => ("request failed".to_owned(), false, false),
        };
        eprintln!(
            "llmux2: readiness chat {}/{count} model={model:?} free_upstreams={hosts:?}: {outcome}",
            attempted
        );
        if let (false, Ok(response)) = (success, &result) {
            eprintln!(
                "llmux2: readiness chat refusal: {}",
                refusal_metadata(response)
            );
        }
        if is_draining {
            return Err("new slot began draining during the inference probe".into());
        }
        if success {
            return Ok(());
        }
    }
    if attempted == 0 {
        return Err("new slot has no eligible readiness chat with available token headroom".into());
    }
    Err(format!("new slot readiness chat failed on all {attempted} selected model(s)").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        process::{Command, Stdio},
    };

    #[test]
    fn recognizes_workers_account_with_trailing_slash() {
        let endpoint =
            url::Url::parse("https://api.cloudflare.com/client/v4/accounts/example/ai/v1/")
                .unwrap();
        assert_eq!(workers_account(&endpoint), Some("example"));
    }

    #[test]
    fn free_model_count_reads_string_and_boolean_roots_alike() {
        // The 2026-12-08 builds name the base model in `root`; an operator
        // script read the field as a boolean that day. Both spellings count
        // the same two canonical free models and skip the alias and the
        // billed entry.
        let string_roots = serde_json::json!({"data": [
            {"id": "free-one", "root": "free-one", "billing": "free"},
            {"id": "free-two", "root": "free-two", "billing": "free"},
            {"id": "free-alias", "root": "free-one", "billing": "free"},
            {"id": "paid", "root": "paid", "billing": "billed"},
            {"id": "no-root", "billing": "free"}
        ]})
        .to_string();
        let boolean_roots = serde_json::json!({"data": [
            {"id": "free-one", "root": true, "billing": "free"},
            {"id": "free-two", "root": true, "billing": "free"},
            {"id": "free-alias", "root": false, "billing": "free"},
            {"id": "paid", "root": true, "billing": "billed"},
            {"id": "no-root", "billing": "free"}
        ]})
        .to_string();
        assert_eq!(free_models_in(200, string_roots.as_bytes()), Some(3));
        assert_eq!(free_models_in(200, boolean_roots.as_bytes()), Some(3));
    }

    #[test]
    fn free_model_count_is_none_without_a_catalog() {
        assert_eq!(free_models_in(401, br#"{"data": []}"#), None);
        assert_eq!(free_models_in(200, br#"{"object": "list"}"#), None);
        assert_eq!(free_models_in(200, b"not json"), None);
        assert_eq!(
            free_models_in(200, br#"{"data": [{"id": "a", "billing": "free"}]}"#),
            Some(1)
        );
    }

    #[test]
    fn workers_usage_rejects_a_log_over_its_byte_bound() {
        let log = crate::Temporary(
            std::env::temp_dir().join(format!("llmux2-workers-usage-{}.jsonl", std::process::id())),
        );
        let rows = b"{\"ts_ms\":1,\"legs\":[]}\n{\"ts_ms\":2,\"legs\":[]}\n";
        fs::write(&log.0, rows).unwrap();
        let probe = WorkersProbe {
            log: None,
            outgoing_log: None,
            siblings: BTreeSet::new(),
            daily_cap: 6500,
        };
        let bytes = rows.len() as u64;
        assert_eq!(probe.usage_since(&log.0, 1, bytes), Some(0));
        assert_eq!(probe.usage_since(&log.0, 1, bytes - 1), None);
    }

    #[test]
    fn free_probe_matches_the_candidates_environment_not_the_deploy_shells() {
        const NAME: &str = "LLMUX_SYNTHETIC_CANDIDATE_TEST_KEY";
        const KEY: &str = "synthetic-candidate-only";
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("printf 'ready\\n'; read -r line")
            .env(NAME, KEY)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let config = format!(
            "[server]\nclient_keys = ['env:{NAME}']\n\
             [[models]]\nname = 'probe'\nallowed_keys = ['env:{NAME}']\n\
             [[models.deployments]]\nid = 'leg'\nauth = 'none'\nprovider = 'openai_compat'\n\
             base_url = 'https://test.example.invalid/v1'\nupstream_model = 'probe'\nbilling = 'free'\n"
        );
        let proc = PathBuf::from(format!("/proc/{}", child.id()));
        let keys = KeyReferences::new(Path::new("."), &proc);
        let routes =
            free_probe_upstreams(&keys, config.as_bytes(), config.as_bytes(), KEY).unwrap();
        let wrong_key_routes =
            free_probe_upstreams(&keys, config.as_bytes(), config.as_bytes(), "other-key").unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(routes.contains_key("probe"));
        assert!(wrong_key_routes.is_empty());
    }

    /// A free-only probe route is a leg the gateway would actually use
    /// under the free-only header. A `free` leg whose meter draws a prepaid
    /// balance is refused there, so the probe's route map must not offer
    /// it: the mixed model keeps only its unmarked host, and a model with
    /// metered supply alone has no free route at all.
    #[test]
    fn free_probe_routes_exclude_a_leg_that_spends_a_balance() {
        const CONFIG: &str = "\
[server]
client_keys = ['env:LLMUX_SYNTHETIC_PROBE_UNUSED']

[[models]]
name = 'mixed'
[[models.deployments]]
id = 'mixed-free'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://free.example.invalid/v1'
upstream_model = 'up-free'
billing = 'free'
[[models.deployments]]
id = 'mixed-metered'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://metered.example.invalid/v1'
upstream_model = 'up-metered'
billing = 'free'
balance_consuming = true

[[models]]
name = 'metered-only'
[[models.deployments]]
id = 'metered'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://metered.example.invalid/v1'
upstream_model = 'up-metered-only'
billing = 'free'
balance_consuming = true
";
        let keys = KeyReferences::new(Path::new("."), Path::new("/proc/self"));
        let routes =
            free_probe_upstreams(&keys, CONFIG.as_bytes(), CONFIG.as_bytes(), "probe").unwrap();
        let hosts = match routes.get("mixed") {
            Some(FreeRoute::Standard(hosts)) => hosts.clone(),
            _ => panic!("mixed model has no standard free route"),
        };
        assert_eq!(hosts, BTreeSet::from(["free.example.invalid".to_owned()]));
        assert!(
            !routes.contains_key("metered-only"),
            "a metered-only model is no free route"
        );
    }

    /// The probe speaks for free-only requests, so it must select models by
    /// the same gate the router and the catalog ask: a leg billed `included`
    /// is flat-rate capacity free-only requests may use. A model whose only
    /// leg is `included` therefore keeps its free-only route instead of
    /// being dropped on a lone `free` label.
    #[test]
    fn free_probe_routes_keep_an_included_only_model() {
        const CONFIG: &str = "\
[server]
client_keys = ['env:LLMUX_SYNTHETIC_PROBE_UNUSED']

[[models]]
name = 'included-only'
[[models.deployments]]
id = 'included-plan'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://plan.example.invalid/v1'
upstream_model = 'up-plan'
billing = 'included'
";
        let keys = KeyReferences::new(Path::new("."), Path::new("/proc/self"));
        let routes =
            free_probe_upstreams(&keys, CONFIG.as_bytes(), CONFIG.as_bytes(), "probe").unwrap();
        let hosts = match routes.get("included-only") {
            Some(FreeRoute::Standard(hosts)) => hosts.clone(),
            _ => panic!("an included-only model is no free-only route"),
        };
        assert_eq!(hosts, BTreeSet::from(["plan.example.invalid".to_owned()]));
    }

    #[test]
    fn accepted_socket_inode_belongs_to_the_server_and_not_another_pid() {
        let mut other = Command::new("sh")
            .arg("-c")
            .arg("read -r line")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let other_proc = PathBuf::from(format!("/proc/{}", other.id()));
        let this_proc = Path::new("/proc/self");
        for listen in ["127.0.0.1:0", "[::1]:0"] {
            let listener = TcpListener::bind(listen).unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, peer) = listener.accept().unwrap();
            let inode = accepted_inode(this_proc, server.local_addr().unwrap(), peer)
                .unwrap()
                .unwrap();
            assert!(owns_socket(this_proc, &inode).unwrap());
            assert!(!owns_socket(&other_proc, &inode).unwrap());
            let client_inode = accepted_inode(this_proc, peer, server.local_addr().unwrap())
                .unwrap()
                .unwrap();
            assert_ne!(inode, client_inode);
            drop(client);
        }
        drop(other.stdin.take());
        other.wait().unwrap();
    }

    /// One metered model whose only regular supply advertises `free` because
    /// a prepaid balance pays the meter, one truly free model, and one leg
    /// with the `billed` label.
    const BILLED_PROBE_CONFIG: &str = "\
[server]
client_keys = ['env:LLMUX_SYNTHETIC_PROBE_UNUSED']

[[models]]
name = 'metered-chat'
[[models.deployments]]
id = 'metered-leg'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://metered.example.invalid/v1'
upstream_model = 'up-metered'
billing = 'free'
balance_consuming = true

[[models]]
name = 'truly-free'
[[models.deployments]]
id = 'free-leg'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://free.example.invalid/v1'
upstream_model = 'up-free'
billing = 'free'

[[models]]
name = 'paid-chat'
[[models.deployments]]
id = 'paid-leg'
auth = 'none'
provider = 'openai_compat'
base_url = 'https://paid.example.invalid/v1'
upstream_model = 'up-paid'
billing = 'billed'
";

    fn catalog(entries: Value) -> Vec<Value> {
        entries.as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn a_billed_probe_accepts_a_balance_backed_model_as_one_chat() {
        // The gateway advertises the balance-backed leg as `free`, yet that
        // chat spends money, so `--probe-billed-model` must authorize it:
        // one target means exactly one readiness chat.
        let spendable = billed_spendable_models(BILLED_PROBE_CONFIG.as_bytes()).unwrap();
        assert!(spendable.contains("metered-chat"));
        let listed = catalog(json!([
            {"id": "metered-chat", "root": "metered-chat", "billing": "free"}
        ]));
        let targets = billed_probe_targets("metered-chat", &listed, &spendable);
        assert_eq!(targets, ["metered-chat"]);
    }

    #[test]
    fn a_billed_probe_spends_nothing_on_a_truly_free_model() {
        // A free leg with no balance behind it is not a billed proof: zero
        // targets means the handoff refuses instead of chatting.
        let spendable = billed_spendable_models(BILLED_PROBE_CONFIG.as_bytes()).unwrap();
        assert!(!spendable.contains("truly-free"));
        let listed = catalog(json!([
            {"id": "truly-free", "root": "truly-free", "billing": "free"}
        ]));
        let targets = billed_probe_targets("truly-free", &listed, &spendable);
        assert!(targets.is_empty());
    }

    #[test]
    fn only_a_free_probe_speaks_as_a_free_only_request() {
        // The billed probe must not claim free-only supply: a flip here
        // would send the metered chat as a free-only request.
        let pinned = ["truly-free".to_owned()];
        assert!(probe_free_only(ProbeModels::Free(&pinned)));
        assert!(!probe_free_only(ProbeModels::Billed("metered-chat")));
    }

    #[test]
    fn a_billed_label_stays_proof_without_an_inventory_match() {
        // The label alone must authorize the chat: this model appears in no
        // candidate inventory entry, so the `spendable` side of the OR is
        // false and only the catalog's `billed` label can keep it. A fixture
        // whose model also spends money would pass with either side deleted.
        let spendable = billed_spendable_models(BILLED_PROBE_CONFIG.as_bytes()).unwrap();
        assert!(!spendable.contains("label-only-chat"));
        let listed = catalog(json!([
            {"id": "label-only-chat", "root": "label-only-chat", "billing": "billed"},
            {"id": "label-only-chat-alias", "root": "label-only-chat", "billing": "billed"}
        ]));
        let targets = billed_probe_targets("label-only-chat", &listed, &spendable);
        assert_eq!(targets, ["label-only-chat"]);
    }

    #[test]
    fn a_billed_probe_stays_with_the_selected_canonical_name() {
        let spendable = billed_spendable_models(BILLED_PROBE_CONFIG.as_bytes()).unwrap();
        let listed = catalog(json!([
            {"id": "metered-chat-alias", "root": "metered-chat", "billing": "free"},
            {"id": "other", "root": "other", "billing": "free"}
        ]));
        assert!(billed_probe_targets("metered-chat", &listed, &spendable).is_empty());
        assert!(billed_probe_targets("other", &listed, &spendable).is_empty());
    }

    #[test]
    fn a_fallback_balance_leg_is_not_a_billed_proof() {
        let config = BILLED_PROBE_CONFIG.replace(
            "billing = 'billed'\n",
            "billing = 'free'\nbalance_consuming = true\nfallback = true\n",
        );
        let spendable = billed_spendable_models(config.as_bytes()).unwrap();
        assert!(!spendable.contains("paid-chat"));
    }
}
