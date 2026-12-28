use crate::{atomic_write, Result};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    time::{Duration, Instant},
};

const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
const MAX_BODY: u64 = 1_048_576;
pub(crate) const PROMPT: &str = "Reply with the single word: ok";
pub(crate) const TOKEN_LIMIT: u64 = 16;

#[derive(Debug)]
struct Options {
    listen: String,
    key_file: PathBuf,
    state_file: PathBuf,
    models: Option<Vec<String>>,
    per_run: usize,
    timeout: Duration,
    all_formats: bool,
    dead_after: usize,
    dead_min_gap_hours: u64,
    dead_file: Option<PathBuf>,
    sweep: bool,
    probe_scarce: bool,
    request_log: PathBuf,
    budget_file: PathBuf,
    recent_success: Duration,
    daily_cap: u64,
    targets_file: PathBuf,
    learn_targets: bool,
    sweep_max: usize,
}

fn usage() -> &'static str {
    "usage: llmux2-probe [-h] [--listen HOST:PORT] [--key-file PATH] [--state-file PATH] [--models a,b,c] [--per-run N] [--timeout SECS] [--all-formats] [--dead-after N] [--dead-min-gap-hours N] [--dead-file PATH] [--sweep] [--probe-scarce] [--request-log PATH] [--budget-file PATH] [--recent-success-minutes N] [--daily-cap N] [--targets-file PATH] [--sweep-max N]"
}
fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}
fn parse(args: &[OsString]) -> std::result::Result<Option<Options>, String> {
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        println!(
            "{}\n\nSynthetic probes for the running llmux2 gateway.\n\nProbes /healthz and /v1/models on every run, then exercises\n--per-run canonical models (default 1) through /v1/chat/completions,\nrotating through the sorted model list across runs. The rotation\ncursor lives in --state-file, which also accumulates each model's\nconsecutive failure streak; a model whose last --dead-after probes\nfailed with 404 (default 2) is reported as dead, and --dead-file\nwrites those names with the run's run_id and observed_at_unix as\n{{\"schema_version\":1,\"run_id\":...,\"observed_at_unix\":...,\"models\":[...]}}\nfor llmux-import --exclude-models and the deploy guard.\n--sweep probes every listed model whose gateway billing marker is `free`\nonce in the same run without moving the rotation cursor (a missing or\nunrecognized marker counts as billed and is skipped); it cannot be\ncombined with --models.\n\nProbe budget (free quota is scarce; probes are the last resort):\na lane whose model has a routed request in --request-log (default\n~/llmux2/logs/requests.jsonl) within --recent-success-minutes (default\n60, 0 disables) is skipped as `recent_success` and its 404 streak is\ncleared; the probe's own past requests are not evidence. A lane the\ngateway answered with 429 + Retry-After is skipped as `parked` until\nthat reset. Budgets live in --budget-file (default probe-budget.json next\nto --state-file), keyed by the catalog's canonical `root`, so aliases and\nevery unit sharing the ledger draw on one allowance. --daily-cap N (default 4, 0 disables) allows at most N\nprobes per lane in any 24 hours, spaced 24h/N apart (`daily_cap`).\n--dead-min-gap-hours N (default 0, no gap) requires N hours between the\nfirst and last qualifying 404 before a lane counts as dead, and no buyer\nattempt on that lane inside the same window; the scheduled sweep passes it\nso two 404s seconds apart cannot condemn a lane. A 404 counts only when the\ngateway passed it through from the provider: the gateway's own \"Unknown\nmodel\" 404 says the name is no longer declared, which is not death\nevidence.\n--targets-file (default probe-targets.json next to --state-file) keeps the\nfree lanes a sweep has seen, so a lane a park or a quarantine hid from the\ncatalog is still probed. --sweep-max N (default 25, 0 disables) bounds the\ninference calls one sweep run makes.\nPrints a JSON report; exit 0 when every probe passes, 1 on any failure.",
            usage()
        );
        return Ok(None);
    }
    #[allow(deprecated)]
    let root = env::home_dir()
        .ok_or("Could not determine home directory")?
        .join("llmux2");
    let mut options = Options {
        listen: DEFAULT_LISTEN.into(),
        key_file: root.join("client.key"),
        state_file: root.join("probe-state.json"),
        models: None,
        per_run: 1,
        timeout: Duration::from_secs(30),
        all_formats: false,
        dead_after: 2,
        dead_min_gap_hours: 0,
        dead_file: None,
        sweep: false,
        probe_scarce: false,
        request_log: root.join("logs").join("requests.jsonl"),
        budget_file: PathBuf::new(),
        recent_success: Duration::from_secs(60 * 60),
        daily_cap: 4,
        targets_file: PathBuf::new(),
        learn_targets: false,
        sweep_max: 25,
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        let (flag, mut inline) = arg
            .split_once('=')
            .map_or((arg.as_ref(), None), |(f, v)| (f, Some(v.to_string())));
        let mut take = |index: &mut usize, flag: &str| -> std::result::Result<String, String> {
            if let Some(value) = inline.take() {
                return Ok(value);
            }
            *index += 1;
            args.get(*index)
                .filter(|arg| !arg.as_bytes().starts_with(b"-"))
                .map(|arg| arg.to_string_lossy().into_owned())
                .ok_or_else(|| format!("argument {flag}: expected one argument"))
        };
        match flag {
            "--listen" => options.listen = take(&mut index, flag)?,
            "--key-file" => options.key_file = take(&mut index, flag)?.into(),
            "--state-file" => options.state_file = take(&mut index, flag)?.into(),
            "--models" => {
                let models: Vec<String> = take(&mut index, flag)?
                    .split(',')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect();
                if models.is_empty() {
                    return Err("argument --models: expected at least one model".to_string());
                }
                options.models = Some(models)
            }
            "--per-run" => {
                options.per_run = take(&mut index, flag)?
                    .parse()
                    .map_err(|_| "argument --per-run: invalid value".to_string())?
            }
            "--timeout" => {
                let seconds: f64 = take(&mut index, flag)?
                    .parse()
                    .map_err(|_| "argument --timeout: invalid value".to_string())?;
                options.timeout = Duration::try_from_secs_f64(seconds)
                    .ok()
                    .filter(|timeout| !timeout.is_zero())
                    .ok_or_else(|| "argument --timeout: invalid value".to_string())?;
            }
            "--all-formats" => {
                if inline.is_some() {
                    return Err(format!(
                        "unrecognized arguments: {}",
                        display_args(&args[index..])
                    ));
                }
                options.all_formats = true;
            }
            "--dead-min-gap-hours" => {
                options.dead_min_gap_hours = take(&mut index, flag)?.parse().map_err(|_| {
                    "argument --dead-min-gap-hours: expected a whole number".to_string()
                })?
            }
            "--dead-after" => {
                options.dead_after = take(&mut index, flag)?
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        "argument --dead-after: expected a positive integer".to_string()
                    })?;
            }
            "--dead-file" => {
                options.dead_file = Some(take(&mut index, flag)?.into());
            }
            "--sweep" => {
                if inline.is_some() {
                    return Err(format!(
                        "unrecognized arguments: {}",
                        display_args(&args[index..])
                    ));
                }
                options.sweep = true;
            }
            "--probe-scarce" => {
                if inline.is_some() {
                    return Err(format!(
                        "unrecognized arguments: {}",
                        display_args(&args[index..])
                    ));
                }
                options.probe_scarce = true;
            }
            "--request-log" => options.request_log = take(&mut index, flag)?.into(),
            "--budget-file" => options.budget_file = take(&mut index, flag)?.into(),
            "--recent-success-minutes" => {
                let minutes: u64 = take(&mut index, flag)?
                    .parse()
                    .map_err(|_| "argument --recent-success-minutes: invalid value".to_string())?;
                options.recent_success = Duration::from_secs(minutes.saturating_mul(60));
            }
            "--daily-cap" => {
                options.daily_cap = take(&mut index, flag)?
                    .parse()
                    .map_err(|_| "argument --daily-cap: invalid value".to_string())?
            }
            "--targets-file" => {
                options.targets_file = take(&mut index, flag)?.into();
                options.learn_targets = true;
            }
            "--sweep-max" => {
                options.sweep_max = take(&mut index, flag)?
                    .parse()
                    .map_err(|_| "argument --sweep-max: invalid value".to_string())?
            }
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        }
        index += 1;
    }
    if options.budget_file.as_os_str().is_empty() {
        // Units whose state files share a directory (the hourly probe and the
        // sweep) share one ledger, so neither can spend the other's budget.
        options.budget_file = options
            .state_file
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("probe-budget.json");
    }
    if options.targets_file.as_os_str().is_empty() {
        options.targets_file = options
            .state_file
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("probe-targets.json");
    }
    if options.sweep && options.models.is_some() {
        return Err("unrecognized arguments: --sweep cannot be combined with --models".to_string());
    }
    Ok(Some(options))
}

pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    peer: std::net::SocketAddr,
}

fn read_body(
    reader: &mut impl BufRead,
    chunked: bool,
    length: Option<u64>,
) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut line = String::new();
            Read::by_ref(reader).take(65537).read_line(&mut line)?;
            let size = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if size == 0 {
                return Ok(body);
            }
            if body.len() as u64 + size > MAX_BODY {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response body exceeds probe limit",
                ));
            }
            let start = body.len();
            body.resize(start + size as usize, 0);
            reader.read_exact(&mut body[start..])?;
            let mut crlf = [0; 2];
            reader.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Invalid chunk terminator",
                ));
            }
        }
    }
    match length {
        Some(length) => {
            if length > MAX_BODY {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response body exceeds probe limit",
                ));
            }
            body.resize(length as usize, 0);
            reader.read_exact(&mut body)?;
        }
        None => {
            Read::by_ref(reader)
                .take(MAX_BODY + 1)
                .read_to_end(&mut body)?;
            if body.len() as u64 > MAX_BODY {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response body exceeds probe limit",
                ));
            }
        }
    }
    Ok(body)
}

fn timed_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "probe request deadline exceeded",
    )
}

fn budget(deadline: Instant) -> std::io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(timed_out());
    }
    Ok(remaining)
}

fn connect(
    addresses: impl Iterator<Item = std::net::SocketAddr>,
    deadline: Instant,
) -> std::io::Result<TcpStream> {
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, budget(deadline)?.min(Duration::from_secs(10))) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no addresses")))
}

fn write_all(stream: &TcpStream, mut data: &[u8], deadline: Instant) -> std::io::Result<()> {
    let mut stream = stream;
    while !data.is_empty() {
        stream.set_write_timeout(Some(budget(deadline)?))?;
        let written = match stream.write(data) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(timed_out())
            }
            other => other?,
        };
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write probe request",
            ));
        }
        data = &data[written..];
    }
    Ok(())
}

struct DeadlineReader {
    reader: BufReader<TcpStream>,
    deadline: Instant,
}
impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(budget(self.deadline)?))?;
        match self.reader.read(buf) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                Err(timed_out())
            }
            other => other,
        }
    }
}
impl BufRead for DeadlineReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(budget(self.deadline)?))?;
        match self.reader.fill_buf() {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                Err(timed_out())
            }
            other => other,
        }
    }
    fn consume(&mut self, amount: usize) {
        self.reader.consume(amount)
    }
}

#[allow(clippy::too_many_arguments)]
fn request(
    listen: &str,
    pin: Option<std::net::SocketAddr>,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&str>,
    timeout: Duration,
    free_only: bool,
) -> Result<Response> {
    use std::net::ToSocketAddrs;
    let deadline = Instant::now() + timeout;
    // A pinned address is the one that already passed the health check; the
    // key may go there only, never to an unverified sibling of `listen`.
    let addresses: Vec<_> = match pin {
        Some(address) => vec![address],
        None => listen.to_socket_addrs()?.collect(),
    };
    if addresses.is_empty() {
        return Err(format!("'{listen}' resolved to no addresses").into());
    }
    let stream = connect(addresses.into_iter(), deadline)?;
    request_on(
        stream, listen, method, path, key, body, free_only, false, deadline,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn request_on(
    stream: TcpStream,
    listen: &str,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&str>,
    free_only: bool,
    keep_alive: bool,
    deadline: Instant,
) -> Result<Response> {
    let peer = stream.peer_addr()?;
    let connection = if keep_alive { "keep-alive" } else { "close" };
    let mut text =
        format!("{method} {path} HTTP/1.1\r\nHost: {listen}\r\nConnection: {connection}\r\n");
    if let Some(key) = key {
        text += &format!("Authorization: Bearer {key}\r\n");
    }
    if free_only {
        text += "x-llmux-free-only: true\r\n";
    }
    if let Some(body) = body {
        text += &format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
    }
    text += "\r\n";
    write_all(&stream, text.as_bytes(), deadline)?;
    if let Some(body) = body {
        write_all(&stream, body.as_bytes(), deadline)?;
    }
    let mut reader = DeadlineReader {
        reader: BufReader::new(stream),
        deadline,
    };
    let mut line = String::new();
    Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
    let mut status_line = line.split_whitespace();
    if !status_line.next().is_some_and(|s| s.starts_with("HTTP/")) {
        return Err("malformed HTTP response status line".into());
    }
    let status: u16 = status_line
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("malformed HTTP response status line")?;
    let mut headers = Vec::new();
    let mut length = None;
    let mut chunked = false;
    for _ in 0..100 {
        line.clear();
        Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.parse::<u64>().ok();
            }
            if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.eq_ignore_ascii_case("chunked");
            }
            headers.push((name.trim().to_string(), value.to_string()));
        }
    }
    let body = read_body(&mut reader, chunked, length)?;
    Ok(Response {
        status,
        headers,
        body,
        peer,
    })
}

fn record(name: &str, start: Instant, result: Result<Response>, ok: bool) -> Value {
    match result {
        Ok(response) => {
            let mut record = json!({
                "name": name,
                "ok": ok,
                "status": response.status,
                "latency_ms": start.elapsed().as_millis() as u64,
            });
            if let Some(deployment) = response
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("x-llmux-deployment"))
                .map(|(_, v)| v.clone())
            {
                record["deployment"] = json!(deployment);
            }
            if !ok {
                let snippet: String = String::from_utf8_lossy(&response.body)
                    .chars()
                    .take(256)
                    .collect();
                record["error"] = json!(snippet.trim());
            }
            record
        }
        Err(error) => json!({
            "name": name,
            "ok": false,
            "status": Value::Null,
            "latency_ms": start.elapsed().as_millis() as u64,
            "error": error.to_string(),
        }),
    }
}

const DAY_MS: u64 = 86_400_000;
/// Timer jitter tolerated when spacing a lane's probes 24h/cap apart.
const SPACING_SLACK_MS: u64 = 300_000;
/// How much of the request log's end is read for buyer evidence.
const LOG_TAIL_BYTES: u64 = 16 << 20;
/// Log lines this close to one of the probe's own request windows are the
/// probe's own traffic.
const SELF_MARGIN_MS: u64 = 1_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |span| span.as_millis() as u64)
}

/// Timestamps of routed requests per model at or after `since_ms`, read from
/// the tail of the gateway request log. An unreadable log is no evidence.
fn routed_since(path: &std::path::Path, since_ms: u64) -> HashMap<String, Vec<u64>> {
    use std::io::{Seek, SeekFrom};
    let mut routed: HashMap<String, Vec<u64>> = HashMap::new();
    let Ok(mut file) = fs::File::open(path) else {
        return routed;
    };
    let offset = file
        .metadata()
        .map_or(0, |meta| meta.len().saturating_sub(LOG_TAIL_BYTES));
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(offset)).is_err() || file.read_to_end(&mut tail).is_err() {
        return routed;
    }
    let mut lines = tail.split(|byte| *byte == b'\n');
    if offset > 0 {
        // The first line starts mid-record.
        lines.next();
    }
    for line in lines {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let (Some(ts), Some(model)) = (record["ts_ms"].as_u64(), record["model"].as_str()) else {
            continue;
        };
        if record["outcome"] == "routed" && ts >= since_ms {
            routed.entry(model.to_string()).or_default().push(ts);
        }
    }
    routed
}

/// Request windows the units sharing the ledger spent on this lane.
fn probe_windows(lane: &Value) -> Vec<(u64, u64)> {
    lane["probes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|window| Some((window[0].as_u64()?, window[1].as_u64()?)))
        .collect()
}

/// The newest routed request for the lane that no probe unit sent.
fn buyer_success(lane: &Value, routed: Option<&Vec<u64>>) -> Option<u64> {
    let own = probe_windows(lane);
    routed
        .into_iter()
        .flatten()
        .copied()
        .filter(|ts| {
            !own.iter().any(|(start, end)| {
                *ts + SELF_MARGIN_MS >= *start && *ts <= end.saturating_add(SELF_MARGIN_MS)
            })
        })
        .max()
}

/// Why a lane is left alone this run, if it is.
fn budget_skip(
    options: &Options,
    lane: &Value,
    routed: Option<&Vec<u64>>,
    now: u64,
    pending_404: bool,
) -> Option<Value> {
    // Buyer traffic proves the model answers, not that every leg behind it
    // does. A lane with an unresolved 404 may hide a leg a park or a
    // quarantine took out, and only that leg's own attempt can show it back;
    // a sibling's success must not silence the probe. Once the lane's next
    // probe succeeds the streak is gone and the skip applies again.
    if !pending_404 {
        if let Some(ts) = buyer_success(lane, routed) {
            return Some(json!({"skipped": "recent_success", "last_success_ms": ts}));
        }
    }
    let own = probe_windows(lane);
    if let Some(until) = lane["parked_until_ms"]
        .as_u64()
        .filter(|until| *until > now)
    {
        return Some(json!({"skipped": "parked", "parked_until_ms": until}));
    }
    if let Some(spacing) = DAY_MS.checked_div(options.daily_cap) {
        let recent: Vec<u64> = own
            .iter()
            .map(|(start, _)| *start)
            .filter(|start| start + DAY_MS > now)
            .collect();
        let spacing = spacing.saturating_sub(SPACING_SLACK_MS);
        let next_allowed = recent
            .iter()
            .max()
            .map(|last| last + spacing)
            .into_iter()
            .chain(
                (recent.len() as u64 >= options.daily_cap)
                    .then(|| recent.iter().min().map(|first| first + DAY_MS))
                    .flatten(),
            )
            .max()
            .filter(|next| *next > now);
        if let Some(next) = next_allowed {
            return Some(json!({
                "skipped": "daily_cap",
                "probes_24h": recent.len(),
                "next_allowed_ms": next,
            }));
        }
    }
    None
}

/// Records a probe that ran from `start` to `end` on the lane's ledger entry:
/// keeps the last 24 hours of request windows and the gateway's park deadline.
fn spend(lane: &mut Value, start: u64, end: u64, retry_after: Option<u64>) {
    let mut probes: Vec<Value> = lane["probes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|window| window[0].as_u64().is_some_and(|s| s + DAY_MS > end))
        .cloned()
        .collect();
    probes.push(json!([start, end]));
    lane["probes"] = json!(probes);
    match retry_after {
        Some(seconds) => {
            lane["parked_until_ms"] = json!(end.saturating_add(seconds.saturating_mul(1000)))
        }
        None => {
            lane.as_object_mut()
                .map(|fields| fields.remove("parked_until_ms"));
        }
    }
}

/// How long a lane's latest observation stays on the ledger for other units to
/// adopt: longer than the weekly sweep's cadence and its randomized delay.
const OBSERVATION_TTL_MS: u64 = 8 * DAY_MS;

/// Publishes the lane's latest route evidence for units that cannot probe it
/// this run: when it was observed, the consecutive-404 count it left, and the
/// window those 404s span. The window travels with the count because the rule
/// that turns a count into a confirmation is a gap between two answers, and a
/// unit that skipped the lane for spacing cannot measure it again itself. A
/// lane that recovered publishes no window, or the old times would outlive
/// the streak they described.
fn observe(lane: &mut Value, at: u64, not_found: u64, window: Option<(u64, u64)>) {
    lane["observed_ms"] = json!(at);
    lane["not_found"] = json!(not_found);
    let Some(fields) = lane.as_object_mut() else {
        return;
    };
    match window {
        Some((first, last)) => {
            fields.insert("first_ms".into(), json!(first));
            fields.insert("last_ms".into(), json!(last));
        }
        None => {
            fields.remove("first_ms");
            fields.remove("last_ms");
        }
    }
}

/// Exclusive advisory lock on `<ledger>.lock`, released when dropped. Without
/// it the ledger is still read and written; only concurrent units may race.
fn lock_ledger(ledger: &std::path::Path) -> Option<fs::File> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let mut path = ledger.as_os_str().to_owned();
    path.push(".lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    // SAFETY: flock on a descriptor this function owns for the file's lifetime.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(file)
}

fn retry_after(response: &Response) -> Option<u64> {
    if response.status != 429 {
        return None;
    }
    response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| value.trim().parse().ok())
}

/// True when a 404 body is the gateway's own "Unknown model" answer, which
/// says the name is no longer declared rather than that the provider does
/// not serve it. Only the full signature counts; a provider body that merely
/// reuses one of these fields stays evidence.
fn gateway_local_404(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = &value["error"];
    error["type"] == "invalid_request_error"
        && error["code"] == "model_not_found"
        && error["message"] == "Unknown model"
}

pub(crate) fn scarce_claude(model: &str) -> bool {
    model.to_ascii_lowercase().contains("claude")
}

fn probe(
    options: &Options,
    pin: Option<std::net::SocketAddr>,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&str>,
) -> Result<Response> {
    request(
        &options.listen,
        pin,
        method,
        path,
        key,
        body,
        options.timeout,
        // Sweep probes carry x-llmux-free-only so the gateway never routes
        // them to a billed leg — an OmniRoute fallback leg would forward the
        // probe to a paid or quota-capped upstream.
        options.sweep && method == "POST",
    )
}

fn usable(format: &str, body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    match format {
        "chat" => value["choices"].as_array().is_some_and(|c| !c.is_empty()),
        "responses" => value.get("output").is_some(),
        "anthropic" => value["content"].as_array().is_some_and(|c| !c.is_empty()),
        _ => false,
    }
}

fn entry(
    name: &str,
    start: Instant,
    result: Result<Response>,
    ok: bool,
    format: &str,
    skip_403: bool,
) -> Value {
    let mut entry = record(name, start, result, ok);
    if entry["status"] == 403 && skip_403 {
        entry["ok"] = json!(true);
        entry["skipped"] = json!("key is not permitted for this model");
        entry.as_object_mut().unwrap().remove("error");
    } else if entry["status"]
        .as_u64()
        .is_some_and(|s| (200..300).contains(&s))
        && !ok
    {
        entry["error"] = json!(format!("unusable {format} response body"));
    }
    entry
}

fn run(options: &Options) -> Result<bool> {
    let mut checks = Vec::new();
    let start = Instant::now();
    let health = probe(options, None, "GET", "/healthz", None, None).map(|response| {
        let ok = (200..300).contains(&response.status) && response.body == b"ok";
        (ok, response)
    });
    let healthy = health.as_ref().map(|(ok, _)| *ok).unwrap_or(false);
    let verified = health
        .as_ref()
        .ok()
        .and_then(|(ok, response)| ok.then_some(response.peer));
    checks.push(match health {
        Ok((ok, response)) => record("healthz", start, Ok(response), ok),
        Err(error) => record("healthz", start, Err(error), false),
    });
    // A listener that fails healthz is not llmux2; never send it the key.
    if !healthy {
        let ok = checks.iter().all(|c| c["ok"] == true);
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": ok,
                "listen": options.listen,
                "checks": checks,
            }))?
        );
        return Ok(ok);
    }
    let key = fs::read_to_string(&options.key_file)
        .map_err(|e| format!("cannot read client key {}: {e}", options.key_file.display()))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("client key {} is empty", options.key_file.display()).into());
    }
    let start = Instant::now();
    let models = probe(options, verified, "GET", "/v1/models", Some(key), None);
    let mut listed: Vec<String> = Vec::new();
    let mut free: HashSet<String> = HashSet::new();
    // Advertised spelling -> canonical route (`root`); aliases share a lane.
    let mut roots: HashMap<String, String> = HashMap::new();
    let mut catalog_valid = false;
    if let Ok(response) = &models {
        if let Ok(value) = serde_json::from_slice::<Value>(&response.body) {
            if let Some(data) = value["data"].as_array() {
                catalog_valid = true;
                listed = data
                    .iter()
                    .filter_map(|m| m["id"].as_str().map(str::to_string))
                    .collect();
                listed.sort_unstable();
                listed.dedup();
                free = data
                    .iter()
                    .filter(|m| m["billing"] == "free")
                    .filter_map(|m| m["id"].as_str().map(str::to_string))
                    .collect();
                roots = data
                    .iter()
                    .filter_map(|m| Some((m["id"].as_str()?.into(), m["root"].as_str()?.into())))
                    .collect();
            }
        }
    }
    // A malformed catalog fails outright; a legitimately empty one only fails
    // when there is no pinned --models list left to probe.
    let ok = models
        .as_ref()
        .map(|r| {
            (200..300).contains(&r.status)
                && catalog_valid
                && (!listed.is_empty() || options.models.is_some())
        })
        .unwrap_or(false);
    checks.push(match models {
        Ok(response)
            if (200..300).contains(&response.status)
                && (!catalog_valid || (listed.is_empty() && options.models.is_none())) =>
        {
            record(
                "models",
                start,
                Ok(Response {
                    status: response.status,
                    headers: response.headers,
                    body: b"empty or malformed model catalog".to_vec(),
                    peer: response.peer,
                }),
                false,
            )
        }
        other => record("models", start, other, ok),
    });
    let explicit = options.models.is_some();
    let mut pending_next = None;
    let mut state: Value = fs::read_to_string(&options.state_file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({"next": 0}));
    // The learned free lanes: names an earlier sweep saw advertised as free.
    // A lane a 404 park or a quarantine hid from the catalog keeps its
    // evidence path here. Only an explicit --targets-file turns this on, so
    // every other unit's target set stays exactly the catalog it read.
    let learned: Vec<String> = if options.sweep && options.learn_targets {
        fs::read_to_string(&options.targets_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| {
                value["targets"].as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let selected: Vec<String> = match &options.models {
        Some(models) => models.clone(),
        None => {
            if options.sweep {
                // A sweep probes every advertised free route plus the lanes
                // it has learned, in one run; the rotation cursor is
                // untouched so routine probes keep their place.
                let mut targets = listed.clone();
                targets.extend(learned.iter().cloned());
                targets.sort_unstable();
                targets.dedup();
                targets
            } else if listed.is_empty() || options.per_run == 0 {
                Vec::new()
            } else {
                let next = state["next"].as_u64().unwrap_or(0) as usize % listed.len();
                let count = options.per_run.min(listed.len());
                pending_next = Some((next + count) % listed.len());
                (0..count)
                    .map(|i| listed[(next + i) % listed.len()].clone())
                    .collect()
            }
        }
    };
    let lane_of = |name: &str| roots.get(name).cloned().unwrap_or_else(|| name.to_string());
    // Held until the run ends: concurrent units read and write the ledger
    // in turn instead of overwriting each other's spend.
    let _ledger_lock = lock_ledger(&options.budget_file);
    let mut budget: serde_json::Map<String, Value> = fs::read_to_string(&options.budget_file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    // Each unit keeps its own consecutive-404 streak per canonical lane, and
    // the time of the newest shared observation it has folded in.
    let mut failures = state["failures"].as_object().cloned().unwrap_or_default();
    let mut observed = state["observed"].as_object().cloned().unwrap_or_default();
    // Exclusions this unit already confirmed. They outlive the streak that
    // earned them: after prune removes the name from the declaration the probe
    // only hears the gateway's own "Unknown model", which is not evidence
    // either way, and dropping the name from the dead file would let the next
    // snapshot import put the dead model back.
    let mut confirmed = state["confirmed"].as_object().cloned().unwrap_or_default();
    // When each lane last got a sweep turn. The run cap is spread by time
    // waited, not by a lane name: buyer traffic reshuffles the coldest-first
    // order between runs, so a saved name can point at a lane that already
    // had its turn and leave the rest unprobed.
    let mut turns = state["turns"].as_object().cloned().unwrap_or_default();
    // Another unit's newer evidence supersedes this unit's streak for every
    // lane, before any gate: a lane this run skips (billed, scarce, budget)
    // still follows recoveries and 404s observed elsewhere, window included.
    for (lane, shared) in &budget {
        let Some(at) = shared["observed_ms"].as_u64() else {
            continue;
        };
        if observed
            .get(lane)
            .and_then(Value::as_u64)
            .is_none_or(|seen| seen < at)
        {
            match shared["not_found"].as_u64().unwrap_or(0) {
                0 => {
                    failures.remove(lane);
                }
                count => {
                    // The window travels with the count: a unit that skipped
                    // the lane for spacing cannot measure the gap itself, and
                    // the death gate below cannot confirm a streak that only
                    // holds a number. A ledger entry written before the window
                    // travelled folds in without one and stays as conservative
                    // as it was.
                    let mut streak = json!({"count": count, "status": 404});
                    if let (Some(first), Some(last)) =
                        (shared["first_ms"].as_u64(), shared["last_ms"].as_u64())
                    {
                        streak["first_ms"] = json!(first);
                        streak["last_ms"] = json!(last);
                    }
                    failures.insert(lane.clone(), streak);
                }
            };
            observed.insert(lane.clone(), json!(at));
        }
    }
    // A name the current catalog routes to another root is an alias now: its
    // streak described a route that no longer exists, so it neither prunes
    // the alias nor carries over to the root.
    failures.retain(|name, _| lane_of(name) == *name);
    confirmed.retain(|name, _| lane_of(name) == *name);
    // A serve another unit published lifts a confirmation older than it: the
    // lane answered after we wrote it off, so keeping it in the dead file
    // would prune a live model on the next import. Only a real provider
    // answer counts; `not_found: 0` also describes the gateway's own
    // "Unknown model", a 429 and a 500, so it is not a serve. A newer streak
    // that still meets the death gate's own rules is re-confirmed below, so a
    // serve lifts only when nothing after it earned the exclusion again.
    let revived: Vec<String> = confirmed
        .iter()
        .filter(|(lane, at)| {
            budget
                .get(lane.as_str())
                .and_then(|shared| shared["served_ms"].as_u64())
                .is_some_and(|served| served > at.as_u64().unwrap_or(0))
        })
        .map(|(lane, _)| lane.clone())
        .collect();
    for lane in revived {
        confirmed.remove(&lane);
    }
    let mut routed: HashMap<String, Vec<u64>> = HashMap::new();
    if !options.recent_success.is_zero() {
        let since = now_ms().saturating_sub(options.recent_success.as_millis() as u64);
        for (name, stamps) in routed_since(&options.request_log, since) {
            routed.entry(lane_of(&name)).or_default().extend(stamps);
        }
    }
    // Death needs a longer view than the skip: the two 404s may be a week
    // apart, and a buyer served between them proves the lane answered. Read
    // from the oldest pending first 404, so that traffic is not invisible
    // merely because it aged out of --recent-success-minutes.
    let mut routed_death: HashMap<String, Vec<u64>> = HashMap::new();
    if let Some(since) = failures
        .values()
        .filter(|failure| failure["status"].as_u64() == Some(404))
        .filter_map(|failure| failure["first_ms"].as_u64())
        .min()
    {
        for (name, stamps) in routed_since(&options.request_log, since) {
            routed_death
                .entry(lane_of(&name))
                .or_default()
                .extend(stamps);
        }
    }
    // A sweep spends its run cap on the coldest lanes first: the lane whose
    // buyer traffic is oldest (never served counts as oldest), then name order.
    let mut ordered: Vec<&String> = selected.iter().collect();
    if options.sweep {
        // Lanes that have waited longest for a turn go first, so a target set
        // wider than the cap rotates across runs whatever the interval between
        // them (the sweep runs weekly). Buyer traffic only breaks ties among
        // lanes that have waited the same time.
        ordered.sort_by_key(|model| {
            let lane = lane_of(model);
            let shared = budget.get(&lane).cloned().unwrap_or(Value::Null);
            (
                turns.get(&lane).and_then(Value::as_u64).unwrap_or(0),
                buyer_success(&shared, routed.get(&lane)).unwrap_or(0),
                model.to_string(),
            )
        });
    }
    let mut calls: usize = 0;
    // Lanes the billed gate turns away this run. They were never called, so
    // their only streak comes from the shared ledger, and that streak belongs
    // to the unit which made the calls: it may confirm a free lane this run
    // skipped for spacing, never a paid one.
    let mut billed_skipped: HashSet<String> = HashSet::new();
    for model in ordered {
        let name = format!("chat:{model}");
        if options.sweep && !free.contains(model) && !learned.contains(model) {
            // Paid and quota-capped legs are never probed; a missing marker
            // counts as billed.
            billed_skipped.insert(lane_of(model));
            checks.push(json!({
                "name": name,
                "ok": true,
                "skipped": "billed",
                "latency_ms": 0,
            }));
            continue;
        }
        if scarce_claude(model) && !options.probe_scarce {
            if listed.contains(model) {
                checks.push(json!({
                    "name": name,
                    "ok": true,
                    "skipped": "scarce_claude",
                    "evidence": "catalog_only",
                    "latency_ms": 0,
                }));
            } else {
                checks.push(json!({
                    "name": name,
                    "ok": false,
                    "evidence": "catalog_absent",
                    "error": "scarce model is absent from the authenticated catalog",
                    "latency_ms": 0,
                }));
            }
            continue;
        }
        let now = now_ms();
        let lane = lane_of(model);
        let shared = budget.get(&lane).cloned().unwrap_or(Value::Null);
        let pending_404 = failures
            .get(&lane)
            .and_then(|failure| failure["count"].as_u64())
            .unwrap_or(0)
            > 0
            || shared["not_found"].as_u64().unwrap_or(0) > 0;
        if let Some(skip) = budget_skip(options, &shared, routed.get(&lane), now, pending_404) {
            if skip["skipped"] == "recent_success" {
                // Live buyer traffic proves the route exists.
                failures.remove(&lane);
                let entry = budget.entry(lane.clone()).or_insert_with(|| json!({}));
                observe(entry, now, 0, None);
                observed.insert(lane.clone(), json!(now));
            }
            let mut check = json!({"name": name, "ok": true, "latency_ms": 0});
            check
                .as_object_mut()
                .unwrap()
                .extend(skip.as_object().unwrap().clone());
            checks.push(check);
            continue;
        }
        if options.sweep && options.sweep_max > 0 && calls >= options.sweep_max {
            // Widening the target set must not widen the spend: the rest wait
            // for the next run instead of quietly probing every free lane.
            // Their turn stamps stay where they were, so the next run starts
            // with them.
            checks.push(json!({
                "name": name,
                "ok": true,
                "skipped": "over_cap",
                "latency_ms": 0,
            }));
            continue;
        }
        calls += 1;
        let start = Instant::now();
        let result = probe(
            options,
            verified,
            "POST",
            "/v1/chat/completions",
            Some(key),
            Some(
                &json!({
                    "model": model,
                    "messages": [{"role": "user", "content": PROMPT}],
                    "max_tokens": TOKEN_LIMIT,
                    "stream": false,
                })
                .to_string(),
            ),
        );
        let ok = result
            .as_ref()
            .map(|r| (200..300).contains(&r.status) && usable("chat", &r.body))
            .unwrap_or(false);
        let end = now_ms();
        spend(
            budget.entry(lane.clone()).or_insert_with(|| json!({})),
            now,
            end,
            result.as_ref().ok().and_then(retry_after),
        );
        // Read the body before `entry` consumes the response: the same 404
        // status means different things depending on who wrote the body.
        let local_404 = result
            .as_ref()
            .ok()
            .is_some_and(|response| gateway_local_404(&response.body));
        let entry = entry(&name, start, result, ok, "chat", !explicit);
        if entry["skipped"].is_string() {
            // Key-restricted models leave no evidence either way.
        } else {
            // Only a 404 the gateway passed through from the provider is
            // death evidence; the gateway's own "Unknown model" 404 means the
            // name left the declaration, so it clears the streak instead. A
            // success and every other status clear it too.
            let provider_404 = entry["status"].as_u64() == Some(404) && !local_404;
            if ok && !local_404 {
                // The provider answered: the lane is serving, so a stale
                // exclusion must not keep it out of the catalog.
                confirmed.remove(&lane);
            }
            let count = if !provider_404 {
                failures.remove(&lane);
                0
            } else {
                // The window of consecutive 404s is what later decides
                // whether they were far enough apart, so keep both ends.
                // A buyer served after the window opened describes the route
                // before this answer, not after it: restart the window here,
                // or that one serve would block every later pair forever and
                // a lane that answered once weeks ago would never prune.
                // The serve still blocks the probes it should (the lane is
                // probed while its 404 is unresolved either way).
                let first = failures
                    .get(&lane)
                    .and_then(|failure| failure["first_ms"].as_u64())
                    .unwrap_or(end);
                let served_before = first > 0
                    && routed_death
                        .get(lane.as_str())
                        .into_iter()
                        .flatten()
                        .any(|at| *at >= first);
                let (first, previous) = if served_before {
                    (end, 0)
                } else {
                    (
                        first,
                        failures
                            .get(&lane)
                            .and_then(|failure| failure["count"].as_u64())
                            .unwrap_or(0),
                    )
                };
                let count = previous + 1;
                failures.insert(
                    lane.clone(),
                    json!({"count": count, "status": 404, "first_ms": first, "last_ms": end}),
                );
                count
            };
            let lane_entry = budget.get_mut(&lane).unwrap();
            if ok && !local_404 {
                // Publish when a provider last answered here, so units that
                // skip this lane this run can still lift an exclusion older
                // than the answer. `observe`'s `not_found: 0` is not enough:
                // the gateway's own 404, a 429 and a 500 publish that too.
                lane_entry["served_ms"] = json!(end);
            }
            let window = failures.get(&lane).and_then(|failure| {
                Some((failure["first_ms"].as_u64()?, failure["last_ms"].as_u64()?))
            });
            observe(lane_entry, end, count, window);
            observed.insert(lane.clone(), json!(end));
        }
        // The lane got its answer, so this is the time it last had a turn.
        turns.insert(lane.clone(), json!(end));
        checks.push(entry);
    }
    if options.sweep && options.learn_targets {
        // Remember the free lanes this run saw advertised. A lane the catalog
        // now marks billed left the free set, so the marker wins and the
        // memory drops it; a lane the catalog does not list at all is kept,
        // because being hidden is exactly what the evidence floor is for.
        let mut remembered: Vec<String> = listed
            .iter()
            .filter(|model| free.contains(model.as_str()))
            .cloned()
            .collect();
        for model in &learned {
            if !listed.contains(model) || free.contains(model) {
                remembered.push(model.clone());
            }
        }
        remembered.sort_unstable();
        remembered.dedup();
        let body = json!({"targets": remembered}).to_string();
        let current = fs::read_to_string(&options.targets_file).ok();
        if current.as_deref() != Some(body.as_str()) {
            if let Err(error) = atomic_write(
                &options.targets_file,
                |file| file.write_all(body.as_bytes()),
                0o600,
            ) {
                checks.push(record(
                    "probe-targets",
                    Instant::now(),
                    Err(Box::new(error)),
                    false,
                ));
            }
        }
    }
    // A route is dead only after consecutive deterministic 404 failures:
    // transient cooldowns and credit outages never prune an advertised model.
    // Dead routes are named by their canonical lane: the importer drops a
    // model by its own name and its aliases by their target.
    // A lane buyers just used is alive whatever its streak says, even when
    // this run never visited it (a sweep skips billed lanes).
    let gap_ms = options.dead_min_gap_hours.saturating_mul(3_600_000);
    let mut dead: Vec<String> = failures
        .iter()
        .filter(|(lane, failure)| {
            // A lane the billed gate skipped was not called here at all. Its
            // folded streak is another unit's evidence, and the sweep has no
            // probe of its own to keep it in date, so it never prunes a paid
            // model. A free lane skipped for budget or spacing still confirms:
            // the sweep is the unit that owns those lanes' evidence.
            if billed_skipped.contains(lane.as_str()) {
                return false;
            }
            if failure["count"].as_u64().unwrap_or(0) < options.dead_after as u64
                || failure["status"].as_u64() != Some(404)
            {
                return false;
            }
            let (first, last) = (
                failure["first_ms"].as_u64().unwrap_or(0),
                failure["last_ms"].as_u64().unwrap_or(0),
            );
            // Two 404s closer together than the gap are one incident, not a
            // confirmation: a provider can answer 404 briefly and recover.
            if last.saturating_sub(first) < gap_ms {
                return false;
            }
            // No buyer attempt after the 404s began: buyer traffic during or
            // after the window may be describing a different cause, so hold.
            // The window opens at the first 404, which can be far older than
            // the skip window. A streak with no window at all (an old ledger
            // entry, or one folded in before the window travelled) keeps the
            // older rule: any recent buyer request blocks death.
            let served = if first > 0 {
                routed_death
                    .get(lane.as_str())
                    .into_iter()
                    .flatten()
                    .any(|at| *at >= first)
            } else {
                buyer_success(
                    budget.get(lane.as_str()).unwrap_or(&Value::Null),
                    routed.get(lane.as_str()),
                )
                .is_some()
            };
            !served
        })
        .map(|(lane, _)| lane.clone())
        .collect();
    dead.sort();
    // A confirmation is sticky until the provider answers again: the answer
    // after prune is the gateway's own 404, which neither proves death nor
    // proves life, so it must not revive the model.
    for lane in &dead {
        confirmed.insert(lane.clone(), json!(now_ms()));
    }
    for lane in confirmed.keys() {
        if !dead.contains(lane) {
            dead.push(lane.clone());
        }
    }
    dead.sort();
    dead.dedup();
    if options.all_formats {
        let candidates: Vec<String> = options
            .models
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| listed.clone());
        // The extra formats follow the same no-spend rule as the chat sweep.
        let candidates: Vec<String> = if options.sweep {
            candidates
                .into_iter()
                .filter(|model| free.contains(model))
                .collect()
        } else {
            candidates
        };
        let candidates: Vec<String> = candidates
            .into_iter()
            .filter(|model| options.probe_scarce || !scarce_claude(model))
            .collect();
        for (format, path, body) in [
            (
                "responses",
                "/v1/responses",
                json!({"input": PROMPT, "max_output_tokens": TOKEN_LIMIT}),
            ),
            (
                "anthropic",
                "/v1/messages",
                json!({
                    "max_tokens": TOKEN_LIMIT,
                    "messages": [{"role": "user", "content": PROMPT}],
                }),
            ),
        ] {
            // Walk candidates so a key-restricted model cannot leave a
            // permanent blind spot: skipped models yield to the next one.
            for model in &candidates {
                let name = format!("{format}:{model}");
                let start = Instant::now();
                let mut request_body = body.clone();
                request_body["model"] = json!(model);
                let result = probe(
                    options,
                    verified,
                    "POST",
                    path,
                    Some(key),
                    Some(&request_body.to_string()),
                );
                let ok = result
                    .as_ref()
                    .map(|r| (200..300).contains(&r.status) && usable(format, &r.body))
                    .unwrap_or(false);
                let skipped =
                    result.as_ref().map(|r| r.status == 403).unwrap_or(false) && !explicit;
                let entry = entry(&name, start, result, ok, format, !explicit);
                checks.push(entry);
                if !skipped {
                    break;
                }
            }
        }
    }
    // Advance the rotation cursor only after this run's probes ran, so a
    // crash mid-run retries the same models instead of skipping them.
    // Failure streaks persist alongside the cursor so a later run keeps
    // accumulating evidence for the dead-route list.
    if pending_next.is_some() || !selected.is_empty() {
        state["next"] =
            json!(pending_next.unwrap_or_else(|| { state["next"].as_u64().unwrap_or(0) as usize }));
        state["failures"] = Value::Object(failures);
        let horizon = now_ms();
        observed.retain(|_, at| {
            at.as_u64()
                .is_some_and(|at| at + OBSERVATION_TTL_MS > horizon)
        });
        state["observed"] = Value::Object(observed);
        state["confirmed"] = Value::Object(confirmed);
        if options.sweep {
            // Turns only matter for the sweep, so keep them bounded by the
            // target set of this run.
            let targets: HashSet<String> = selected.iter().map(|model| lane_of(model)).collect();
            turns.retain(|lane, _| targets.contains(lane));
            state["turns"] = Value::Object(turns);
        }
        // A cursor that cannot be saved must not hide this run's results:
        // report it as its own failed check and still print the report.
        if let Err(error) = atomic_write(
            &options.state_file,
            |file| file.write_all(state.to_string().as_bytes()),
            0o600,
        ) {
            checks.push(record(
                "rotation-state",
                Instant::now(),
                Err(Box::new(error)),
                false,
            ));
        }
    }
    if !selected.is_empty() {
        // Lanes with no probe in the last day and no pending park carry no
        // budget, so the ledger stays bounded by the catalog.
        let horizon = now_ms();
        budget.retain(|_, lane| {
            lane["observed_ms"]
                .as_u64()
                .is_some_and(|at| at + OBSERVATION_TTL_MS > horizon)
                || lane["parked_until_ms"]
                    .as_u64()
                    .is_some_and(|until| until > horizon)
                || lane["probes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|window| {
                        window[0]
                            .as_u64()
                            .is_some_and(|start| start + DAY_MS > horizon)
                    })
        });
        if let Err(error) = atomic_write(
            &options.budget_file,
            |file| file.write_all(Value::Object(budget).to_string().as_bytes()),
            0o600,
        ) {
            checks.push(record(
                "probe-budget",
                Instant::now(),
                Err(Box::new(error)),
                false,
            ));
        }
    }
    if let Some(dead_file) = &options.dead_file {
        // The evidence names the run and when it observed the lanes: the
        // deploy guard refuses a nonempty list without them, so a copied or
        // hand-edited file cannot explain a removal. The `models` list is what
        // `llmux-import --exclude-models` reads.
        let observed_at_unix = now_ms() / 1000;
        let evidence = json!({
            "schema_version": 1,
            "run_id": format!("probe-{}-{}", now_ms(), std::process::id()),
            "observed_at_unix": observed_at_unix,
            "models": dead.clone(),
        });
        if let Err(error) = atomic_write(
            dead_file,
            |file| file.write_all(evidence.to_string().as_bytes()),
            0o600,
        ) {
            checks.push(record(
                "dead-file",
                Instant::now(),
                Err(Box::new(error)),
                false,
            ));
        }
    }
    let ok = checks.iter().all(|c| c["ok"] == true);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": ok,
            "listen": options.listen,
            "checks": checks,
            "dead": dead,
        }))?
    );
    Ok(ok)
}

pub fn probe_entry() -> i32 {
    unsafe {
        libc::umask(0o077);
    }
    let args: Vec<_> = env::args_os().skip(1).collect();
    match parse(&args) {
        Ok(None) => 0,
        Ok(Some(options)) => match run(&options) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(error) => {
                eprintln!("llmux2: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("{}\nllmux2-probe: error: {error}", usage());
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// Reserves a loopback TCP port without calling `listen(2)` so peers get
    /// immediate `ConnectionRefused` while no concurrent test can rebind it.
    struct ClosedPort {
        _fd: OwnedFd,
        addr: SocketAddr,
    }

    impl ClosedPort {
        fn bind() -> Self {
            let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert!(raw >= 0, "socket: {}", std::io::Error::last_os_error());
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            assert_eq!(rc, 0, "fcntl: {}", std::io::Error::last_os_error());

            let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_port = 0;
            addr.sin_addr = libc::in_addr {
                s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
            };
            let rc = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    (&raw const addr).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0, "bind: {}", std::io::Error::last_os_error());

            let mut bound: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockname(
                    fd.as_raw_fd(),
                    (&raw mut bound).cast::<libc::sockaddr>(),
                    &raw mut len,
                )
            };
            assert_eq!(rc, 0, "getsockname: {}", std::io::Error::last_os_error());
            let port = u16::from_be(bound.sin_port);
            assert_ne!(port, 0);

            Self {
                _fd: fd,
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
            }
        }
    }

    #[test]
    fn timeout_rejects_nonpositive_and_unrepresentable_values() {
        for value in ["NaN", "inf", "-1", "0"] {
            let args = [OsString::from("--timeout"), OsString::from(value)];
            assert!(parse(&args).is_err(), "--timeout {value}");
        }
        let args = [OsString::from("--timeout"), OsString::from("5")];
        let options = parse(&args).unwrap().unwrap();
        assert_eq!(options.timeout, Duration::from_secs(5));
    }

    #[test]
    fn connect_walks_addresses_until_one_accepts() {
        let dead = ClosedPort::bind();
        assert_eq!(
            TcpListener::bind(dead.addr).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse,
            "dead address must stay reserved so parallel tests cannot rebind it",
        );
        let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live = live_listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = connect([dead.addr, live].into_iter(), deadline).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), live);
        drop(dead);
    }

    #[test]
    fn only_a_free_only_request_carries_the_free_only_header() {
        // The gateway decides free supply by this header, so the billed
        // readiness chat must never carry it: a flip here would hand the
        // probe to metered supply.
        for free_only in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
                head
            });
            let stream = TcpStream::connect(addr).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let response = request_on(
                stream,
                "127.0.0.1",
                "GET",
                "/v1/models",
                None,
                None,
                free_only,
                false,
                deadline,
            )
            .unwrap();
            assert_eq!(response.status, 200);
            let head = server.join().unwrap().to_ascii_lowercase();
            assert_eq!(
                head.contains("x-llmux-free-only"),
                free_only,
                "free_only={free_only}\n{head}"
            );
        }
    }
}
