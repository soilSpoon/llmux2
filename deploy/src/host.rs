use crate::{alert::Monitor, scoped_address_parts, Result, Runtime};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
pub fn systemctl_args(action: &str, slot: &str) -> Vec<String> {
    let mut args = vec!["--user".into(), action.into()];
    if action == "show" {
        args.extend(["-p".into(), "ActiveState,NRestarts,MainPID".into()]);
    }
    args.push(format!("llmux2@{slot}.service"));
    args
}
pub fn unit_active(code: i32, state: &str) -> Result<bool> {
    if !matches!(code, 0 | 3) {
        return Err("invalid is-active exit code".into());
    }
    match state.trim() {
        "inactive" | "failed" => Ok(false),
        "active" | "reloading" | "activating" | "deactivating" | "refreshing" => Ok(true),
        state => Err(format!("unexpected unit state: {state}").into()),
    }
}
pub fn health(listen: &str) -> Result<bool> {
    let (host, scope, port) = scoped_address_parts(listen)?;
    let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
    let operation = || -> io::Result<bool> {
        let timeout = Duration::from_secs(2);
        let address = socket_address(host, port, scope)?;
        let mut stream = TcpStream::connect_timeout(&address, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        write!(stream, "GET /healthz HTTP/1.0\r\nHost: {address}\r\n\r\n")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
        let mut status = line.split_whitespace();
        if !status.next().is_some_and(|s| s.starts_with("HTTP/")) || status.next() != Some("200") {
            return Ok(false);
        }
        let mut content_length = None;
        let mut chunked = false;
        for _ in 0..100 {
            line.clear();
            Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
            if line.len() > 65536 || line.is_empty() {
                return Ok(false);
            }
            if line == "\r\n" || line == "\n" {
                return Ok(health_body(&mut reader, chunked, content_length)? == b"ok");
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = Some(
                        value
                            .trim()
                            .parse::<u64>()
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                    );
                }
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    chunked = value.trim().eq_ignore_ascii_case("chunked");
                }
            }
        }
        Ok(false)
    };
    Ok(operation().unwrap_or(false))
}
/// Every IP address currently assigned to a network interface on this host,
/// paired with the interface index that owns it. A fresh scan is deliberate:
/// interface addresses can change, and the bearer policy must not rely on a
/// stale address having remained local.
fn interface_addresses() -> Vec<(IpAddr, u32)> {
    unsafe {
        let mut interfaces = std::ptr::null_mut();
        if libc::getifaddrs(&mut interfaces) != 0 {
            return Vec::new();
        }
        let mut addresses = Vec::new();
        let mut current = interfaces;
        while !current.is_null() {
            let interface = &*current;
            if !interface.ifa_addr.is_null() {
                let index = libc::if_nametoindex(interface.ifa_name);
                let family = i32::from((*interface.ifa_addr).sa_family);
                if family == libc::AF_INET {
                    let socket = &*(interface.ifa_addr as *const libc::sockaddr_in);
                    addresses.push((
                        IpAddr::V4(Ipv4Addr::from(u32::from_be(socket.sin_addr.s_addr))),
                        index,
                    ));
                } else if family == libc::AF_INET6 {
                    let socket = &*(interface.ifa_addr as *const libc::sockaddr_in6);
                    addresses.push((IpAddr::V6(Ipv6Addr::from(socket.sin6_addr.s6_addr)), index));
                }
            }
            current = interface.ifa_next;
        }
        libc::freeifaddrs(interfaces);
        addresses
    }
}

pub(crate) fn normalize_mapped_ipv4(host: IpAddr) -> IpAddr {
    match host {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(host, IpAddr::V4),
        IpAddr::V4(_) => host,
    }
}

/// Plain HTTP is a safe bearer transport only when the operating system keeps
/// the connection on this host. Loopback is the normal case; an explicit LAN
/// address is equally host-local when the gateway and this ops tool are
/// co-located and that address is assigned to one of this machine's interfaces.
/// IPv4-mapped IPv6 spellings describe the same IPv4 interface address for
/// this check, while a scoped IPv6 target is local only when the named scope
/// is the interface that owns the address.
fn bearer_transport_is_host_local(host: IpAddr, scope: Option<&str>) -> bool {
    let host = normalize_mapped_ipv4(host);
    let required_scope = match scope {
        Some(scope) => match scope_index(scope) {
            Ok(index) => Some(index),
            Err(_) => return false,
        },
        None => None,
    };
    if required_scope.is_none() && host.is_loopback() {
        return true;
    }
    interface_addresses().iter().any(|(address, index)| {
        *address == host && required_scope.is_none_or(|scope| *index == scope)
    })
}

/// Authenticated GET against the gateway over plain host-local HTTP.
/// Returns the status code and full body (capped at 4 MiB).
pub fn http_get(listen: &str, path: &str, bearer: Option<&str>) -> Result<(u16, Vec<u8>)> {
    let (host, scope, port) = scoped_address_parts(listen)?;
    if bearer.is_some() && !bearer_transport_is_host_local(host, scope) {
        return Err(
            "refusing to send a bearer key over plain HTTP to an address that is neither loopback nor assigned to this machine with a matching interface scope; use a loopback forward to the gateway"
                .into(),
        );
    }
    let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
    let timeout = Duration::from_secs(2);
    let address = socket_address(host, port, scope)?;
    let mut stream = TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut request = format!("GET {path} HTTP/1.0\r\nHost: {address}\r\n");
    if let Some(token) = bearer {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
    let mut status = line.split_whitespace();
    if !status.next().is_some_and(|s| s.starts_with("HTTP/")) {
        return Err("malformed HTTP status line".into());
    }
    let code: u16 = status
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("malformed HTTP status code")?;
    let mut content_length = None;
    let mut chunked = false;
    for _ in 0..100 {
        line.clear();
        Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
        if line.len() > 65536 {
            return Err("malformed HTTP headers".into());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if line.is_empty() {
            return Err("connection closed in headers".into());
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                );
            }
            if name.trim().eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.trim().eq_ignore_ascii_case("chunked");
            }
        }
    }
    const CAP: u64 = 4 * 1024 * 1024;
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            Read::by_ref(&mut reader)
                .take(65537)
                .read_line(&mut size_line)?;
            let size = u64::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if size == 0 {
                break;
            }
            if body.len() as u64 + size > CAP {
                return Err("response body exceeds 4 MiB cap".into());
            }
            let start = body.len();
            body.resize(start + size as usize, 0);
            reader.read_exact(&mut body[start..])?;
            let mut crlf = [0; 2];
            reader.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err("invalid chunk terminator".into());
            }
        }
    } else {
        let length = content_length.unwrap_or(CAP).min(CAP);
        Read::by_ref(&mut reader)
            .take(length)
            .read_to_end(&mut body)?;
    }
    Ok((code, body))
}

fn health_body(
    reader: &mut impl BufRead,
    chunked: bool,
    length: Option<u64>,
) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::with_capacity(3);
    if !chunked {
        Read::by_ref(reader)
            .take(length.unwrap_or(3).min(3))
            .read_to_end(&mut prefix)?;
        return Ok(prefix);
    }
    loop {
        let mut line = String::new();
        Read::by_ref(reader).take(65537).read_line(&mut line)?;
        let size = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if size == 0 {
            return Ok(prefix);
        }
        let count = size.min((3 - prefix.len()) as u64) as usize;
        let start = prefix.len();
        prefix.resize(start + count, 0);
        reader.read_exact(&mut prefix[start..])?;
        if prefix.len() == 3 {
            return Ok(prefix);
        }
        let mut crlf = [0; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid chunk terminator",
            ));
        }
    }
}
fn scope_index(scope: &str) -> io::Result<u32> {
    if scope.bytes().all(|b| b.is_ascii_digit()) {
        return scope
            .parse::<u32>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
    }
    let name = std::ffi::CString::new(scope)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(index)
}

pub(crate) fn socket_address(
    host: IpAddr,
    port: u16,
    scope: Option<&str>,
) -> io::Result<SocketAddr> {
    let Some(scope) = scope else {
        return Ok(SocketAddr::new(host, port));
    };
    let IpAddr::V6(ip) = host else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPv4 address cannot have a scope id",
        ));
    };
    Ok(SocketAddr::V6(SocketAddrV6::new(
        ip,
        port,
        0,
        scope_index(scope)?,
    )))
}
pub struct Host {
    root: PathBuf,
}
impl Host {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}
impl Runtime for Host {
    fn systemctl(&mut self, action: &str, slot: &str) -> Result<Value> {
        let mut command = Command::new("systemctl");
        command.args(systemctl_args(action, slot));
        let result = run_command(&mut command, Duration::from_secs(130))?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        if action == "is-active" && matches!(result.status.code(), Some(0 | 3)) {
            return unit_active(result.status.code().unwrap(), &stdout).map(Value::Bool);
        }
        if !result.status.success() {
            return Err(format!(
                "systemctl {action} {slot} failed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )
            .into());
        }
        if action == "show" {
            let fields: serde_json::Map<String, Value> = stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(k, v)| (k.into(), json!(v)))
                .collect();
            return Ok(Value::Object(fields));
        }
        Ok(json!(true))
    }
    fn check(&mut self, binary: &Path, config: &Path) -> Result<String> {
        let result = run_command(
            Command::new(binary)
                .arg("--check")
                .arg(config)
                .current_dir(&self.root),
            Duration::from_secs(120),
        )?;
        if !result.status.success() {
            return Err(format!(
                "configuration validation failed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )
            .into());
        }
        Ok(String::from_utf8(result.stdout)?.trim().into())
    }
    fn health(&mut self, listen: &str) -> Result<bool> {
        health(listen)
    }
    fn slot_health(&mut self, listen: &str, pid: &str) -> Result<bool> {
        crate::handoff::health(listen, pid)
    }
    fn active_free_models(&mut self, listen: &str, config: &[u8]) -> Result<Option<usize>> {
        crate::handoff::active_free_models(&self.root, listen, config)
    }
    fn candidate_free_models(&mut self, listen: &str, pid: &str, config: &[u8]) -> Result<usize> {
        crate::handoff::candidate_free_models(&self.root, listen, pid, config)
    }
    fn slot_inference(
        &mut self,
        listen: &str,
        pid: &str,
        config: &[u8],
        live_config: &[u8],
        probes: crate::ProbeModels<'_>,
    ) -> Result<()> {
        crate::handoff::inference(&self.root, listen, pid, config, live_config, probes)
    }
    fn sleep(&mut self, seconds: f64) {
        thread::sleep(Duration::from_secs_f64(seconds));
    }
}
impl Monitor for Host {
    fn get(&mut self, listen: &str, path: &str, bearer: Option<&str>) -> Result<(u16, Vec<u8>)> {
        http_get(listen, path, bearer)
    }
    fn health(&mut self, listen: &str) -> Result<bool> {
        health(listen)
    }
}
fn capture(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}
fn run_command(command: &mut Command, timeout: Duration) -> Result<Output> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = capture(child.stdout.take().unwrap());
    let stderr = capture(child.stderr.take().unwrap());
    let mut operation = || -> Result<Output> {
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err("timeout".into());
            }
            thread::sleep(Duration::from_millis(1));
        };
        let stdout = stdout.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
        let stderr = stderr.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    match operation() {
        Ok(output) => Ok(output),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            if Instant::now() >= deadline {
                Err(format!(
                    "Command '[{}]' timed out after {} seconds",
                    std::iter::once(command.get_program())
                        .chain(command.get_args())
                        .map(|arg| format!(
                            "'{}'",
                            arg.to_string_lossy()
                                .replace('\\', "\\\\")
                                .replace('\'', "\\'")
                                .replace('\n', "\\n")
                                .replace('\r', "\\r")
                                .replace('\t', "\\t")
                        ))
                        .collect::<Vec<_>>()
                        .join(", "),
                    timeout.as_secs_f64()
                )
                .into())
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_health_socket_uses_numeric_and_named_interface_ids() {
        let ip = "fe80::1".parse().unwrap();
        let SocketAddr::V6(numeric) = socket_address(ip, 8080, Some("2")).unwrap() else {
            panic!()
        };
        assert_eq!(numeric.scope_id(), 2);
        assert_eq!(
            numeric.ip(),
            &"fe80::1".parse::<std::net::Ipv6Addr>().unwrap()
        );
        let SocketAddr::V6(named) = socket_address(ip, 8080, Some("lo")).unwrap() else {
            panic!()
        };
        assert_ne!(named.scope_id(), 0);
        assert!(socket_address(ip, 8080, Some("llmux-no-interface")).is_err());
        assert!(socket_address(ip, 8080, Some("4294967296")).is_err());
        assert!(socket_address(ip, 8080, Some("lo\0")).is_err());
    }
    #[test]
    fn subprocess_deadline_kills_and_reaps_a_stuck_command() {
        let error = run_command(
            Command::new("/bin/sh").args(["-c", "while :; do :; done"]),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Command '['/bin/sh', '-c', 'while :; do :; done']' timed out after 0.01 seconds"
        );
    }
    #[test]
    fn subprocess_drains_both_pipes_without_deadlocking() {
        let output = run_command(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "host::tests::chatty_process_fixture",
                    "--nocapture",
                ])
                .env("LLMUX_OPS_TEST_CHATTY", "1"),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(output.status.success());
        assert!(output
            .stdout
            .windows(8192)
            .any(|bytes| bytes == [b'o'; 8192]));
        assert_eq!(output.stderr, vec![b'e'; 262144]);
    }
    #[test]
    fn chatty_process_fixture() {
        if std::env::var_os("LLMUX_OPS_TEST_CHATTY").is_some() {
            io::stdout().write_all(&vec![b'o'; 262144]).unwrap();
            io::stderr().write_all(&vec![b'e'; 262144]).unwrap();
        }
    }
}
