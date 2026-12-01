use crate::{host::socket_address, probe, scoped_address_parts, ProbeModels, Result};
use llmux_config::ConfigInventory;
use llmux_types::Billing;
use serde_json::{json, Value};
use std::{
    cell::OnceCell,
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufRead, BufReader},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const INFERENCE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_FREE_PROBES: usize = 3;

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

fn free_probe_upstreams(
    keys: &KeyReferences<'_>,
    config: &[u8],
    key: &str,
) -> Result<HashMap<String, BTreeSet<String>>> {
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
    let mut routes = HashMap::new();
    for model in inventory.models {
        if upgrades.contains(model.name.as_ref())
            || restricted.contains(model.name.as_ref())
            || probe::scarce_claude(&model.name)
        {
            continue;
        }
        // Routing can use any free leg, not just the first configured one.
        let hosts: Option<BTreeSet<_>> = model
            .deployments
            .into_iter()
            .filter(|leg| leg.billing == Billing::Free)
            .map(|leg| {
                let url = url::Url::parse(&leg.base_url).ok()?;
                let host = url.host_str()?.trim_end_matches('.');
                (host != "api.cloudflare.com").then(|| host.to_owned())
            })
            .collect();
        if let Some(hosts) = hosts.filter(|hosts| !hosts.is_empty()) {
            routes.insert(model.name.to_string(), hosts);
        }
    }
    Ok(routes)
}

fn completion_failure(response: &probe::Response) -> Option<&'static str> {
    let Ok(completion) = serde_json::from_slice::<Value>(&response.body) else {
        return Some("invalid chat response");
    };
    (!completion["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            choice["message"]["content"]
                .as_str()
                .is_some_and(|content| !content.trim().is_empty())
        })
    }))
    .then_some("no completion")
}

pub(super) fn inference(
    root: &Path,
    listen: &str,
    pid: &str,
    config: &[u8],
    probes: ProbeModels<'_>,
) -> Result<()> {
    let free_only = matches!(probes, ProbeModels::Free(_));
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
    let models = catalog["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let model = entry["id"].as_str()?;
            let canonical = entry["root"].as_str().is_none_or(|root| root == model);
            let eligible = match probes {
                ProbeModels::Billed(selected) => model == selected && entry["billing"] == "billed",
                ProbeModels::Free(_) => entry["billing"] == "free",
            };
            (canonical && eligible).then_some(model)
        })
        .collect::<Vec<_>>();
    let mut attempts = Vec::new();
    match probes {
        ProbeModels::Billed(_) => {
            if let Some(model) = models.first() {
                attempts.push((*model, BTreeSet::new()));
            }
        }
        ProbeModels::Free(pinned) => {
            let mut routes = free_probe_upstreams(&keys, config, &key)?;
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
                if let Some(hosts) = routes.remove(model).filter(|hosts| used.is_disjoint(hosts)) {
                    used.extend(hosts.iter().cloned());
                    attempts.push((model, hosts));
                    if attempts.len() == MAX_FREE_PROBES {
                        break;
                    }
                }
            }
        }
    }
    drop(keys);
    if attempts.is_empty() {
        return Err(match probes {
            ProbeModels::Billed(_) => "new slot does not list the selected canonical billed model for the deploy probe key",
            ProbeModels::Free(_) => "new slot exposes no eligible free model for the deploy probe key and selected models; only use --probe-billed-model MODEL to authorize a potentially billed chat",
        }.into());
    }
    let count = attempts.len();
    for (index, (model, hosts)) in attempts.into_iter().enumerate() {
        let body = json!({"model": model, "messages": [{"role":"user","content":probe::PROMPT}],
            "max_tokens":probe::TOKEN_LIMIT, "stream":false})
        .to_string();
        let result = request(
            "POST",
            "/v1/chat/completions",
            Some(&body),
            Instant::now() + INFERENCE_TIMEOUT,
        );
        let (outcome, success, is_draining) = match result {
            Ok(response) if draining(&response) => ("candidate draining".to_owned(), false, true),
            Ok(response) if response.status != 200 => {
                (format!("HTTP {}", response.status), false, false)
            }
            Ok(response) => match completion_failure(&response) {
                Some(reason) => (format!("HTTP 200: {reason}"), false, false),
                None => ("HTTP 200: completion".to_owned(), true, false),
            },
            Err(_) => ("request failed".to_owned(), false, false),
        };
        eprintln!(
            "llmux2: readiness chat {}/{count} model={model:?} free_upstreams={hosts:?}: {outcome}",
            index + 1
        );
        if is_draining {
            return Err("new slot began draining during the inference probe".into());
        }
        if success {
            return Ok(());
        }
    }
    Err(format!("new slot readiness chat failed on all {count} selected model(s)").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        process::{Command, Stdio},
    };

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
        let routes = free_probe_upstreams(&keys, config.as_bytes(), KEY).unwrap();
        let wrong_key_routes = free_probe_upstreams(&keys, config.as_bytes(), "other-key").unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(routes.contains_key("probe"));
        assert!(wrong_key_routes.is_empty());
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
}
