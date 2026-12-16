//! `POST /admin/reload` on the running gateway, so a discovery run applies
//! its leg state without a redeploy. The dashboard key is read from a file
//! (`--key-file`), never from the environment or a flag value.
use crate::{normalize_mapped_ipv4, scoped_address_parts, socket_address, Result};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(5);
/// The reload response names every model; cap it like `host::http_get`.
const CAP: u64 = 4 * 1024 * 1024;

/// One reload pass; exits 1 when the gateway refuses or is unreachable.
pub fn run(listen: &str, key_file: &Path) -> Result<()> {
    let key = fs::read_to_string(key_file)
        .map_err(|e| format!("reading key_file {}: {e}", key_file.display()))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("dashboard key file {} is empty", key_file.display()).into());
    }
    let (status, body) = post_reload(listen, key)?;
    if status != 200 {
        return Err(format!(
            "reload at {listen} returned HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        )
        .into());
    }
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid /admin/reload response: {e}"))?;
    if value.get("reloaded").and_then(|v| v.as_bool()) != Some(true) {
        return Err(format!("reload at {listen} did not report reloaded: true: {value}").into());
    }
    for warning in value
        .get("warnings")
        .and_then(|w| w.as_array())
        .map(|w| w.as_slice())
        .unwrap_or_default()
    {
        if let Some(warning) = warning.as_str() {
            eprintln!("llmux2-reload: warning: {warning}");
        }
    }
    println!(
        "reloaded {} models",
        value
            .get("models")
            .and_then(|m| m.as_array())
            .map(Vec::len)
            .unwrap_or(0)
    );
    Ok(())
}

fn post_reload(listen: &str, bearer: &str) -> Result<(u16, Vec<u8>)> {
    let (host, scope, port) = scoped_address_parts(listen)?;
    if !normalize_mapped_ipv4(host).is_loopback() {
        return Err(
            "refusing to send the dashboard key over plain HTTP to a non-loopback address; use a loopback forward to the gateway"
                .into(),
        );
    }
    let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
    let address = socket_address(host, port, scope)?;
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let request = format!(
        "POST /admin/reload HTTP/1.0\r\nHost: {address}\r\nAuthorization: Bearer {bearer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    read_response(&mut BufReader::new(stream))
}

/// Minimal HTTP/1.0 response reader: status line, headers, fixed body.
fn read_response(reader: &mut impl BufRead) -> Result<(u16, Vec<u8>)> {
    let mut line = String::new();
    Read::by_ref(reader).take(65537).read_line(&mut line)?;
    let mut status = line.split_whitespace();
    if !status.next().is_some_and(|s| s.starts_with("HTTP/")) {
        return Err("malformed HTTP status line".into());
    }
    let code: u16 = status
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("malformed HTTP status code")?;
    let mut content_length = None;
    for _ in 0..100 {
        line.clear();
        Read::by_ref(reader).take(65537).read_line(&mut line)?;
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
        }
    }
    let mut body = Vec::new();
    Read::by_ref(reader)
        .take(content_length.unwrap_or(CAP).min(CAP))
        .read_to_end(&mut body)?;
    Ok((code, body))
}
