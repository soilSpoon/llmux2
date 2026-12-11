//! `llmux2-reload` asks the running gateway to re-read its config and leg
//! state over `POST /admin/reload`, so a discovery run applies without a
//! redeploy. The exit code is the contract a systemd unit relies on: 0 only
//! when the gateway answered `reloaded: true`, 1 when it refused or was
//! unreachable, 2 for a usage error.
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llmux2-ops-reload-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn root(&self) -> PathBuf {
        self.0.join("llmux2")
    }
    fn key_file(&self, key: &str) -> PathBuf {
        let path = self.root().join("dashboard.key");
        fs::create_dir_all(self.root()).unwrap();
        fs::write(&path, format!("{key}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
    fn run(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_llmux2-reload"))
            .args(args)
            .env("HOME", &self.0)
            .output()
            .unwrap()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A loopback gateway stub answering one `POST /admin/reload`.
struct Gateway {
    listen: String,
    requests: std::sync::mpsc::Receiver<(String, Option<String>)>,
}
impl Gateway {
    fn start(status: u16, body: &str) -> Self {
        Self::start_on("127.0.0.1", status, body)
    }

    fn start_on(address: &str, status: u16, body: &str) -> Self {
        let listener = TcpListener::bind((address, 0)).unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let (send, requests) = std::sync::mpsc::channel();
        let body = body.to_string();
        let body_len = body.len();
        // Keep the listener alive for the test's lifetime; the thread owns
        // the stream, so the stub never needs the status or body afterwards.
        let server = listener.try_clone().unwrap();
        std::mem::forget(listener);
        thread::spawn(move || {
            if let Ok((stream, _)) = server.accept() {
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut authorization = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.trim().eq_ignore_ascii_case("authorization") {
                            authorization = Some(value.trim().to_string());
                        }
                    }
                }
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.0 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body_len
                )
                .unwrap();
                let _ = send.send((request_line, authorization));
            }
        });
        Self { listen, requests }
    }
    fn accepted(&self) -> (String, Option<String>) {
        self.requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("gateway received no request")
    }
}

#[test]
fn reload_posts_to_admin_reload_with_the_dashboard_key() {
    let home = Home::new();
    let gateway = Gateway::start(200, r#"{"reloaded":true,"models":[],"warnings":[]}"#);
    let output = home.run(&[
        "--listen",
        &gateway.listen.clone(),
        "--key-file",
        home.key_file("secret-dashboard-key").to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (request_line, authorization) = gateway.accepted();
    assert_eq!(request_line.trim(), "POST /admin/reload HTTP/1.0");
    assert_eq!(
        authorization.as_deref(),
        Some("Bearer secret-dashboard-key")
    );
}

#[test]
fn reload_refused_by_the_gateway_fails_the_unit() {
    let home = Home::new();
    let gateway = Gateway::start(
        400,
        r#"{"error":{"message":"Reload rejected: bad","type":"invalid_request_error","param":null,"code":"invalid_config"}}"#,
    );
    let output = home.run(&[
        "--listen",
        &gateway.listen.clone(),
        "--key-file",
        home.key_file("k").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("400"),
        "stderr must name the status: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn reload_without_a_running_gateway_fails() {
    let home = Home::new();
    // Bind and drop to claim a port that is then closed.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let output = home.run(&[
        "--listen",
        &format!("127.0.0.1:{port}"),
        "--key-file",
        home.key_file("k").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn reload_argument_errors_exit_two_without_a_request() {
    let home = Home::new();
    for (args, expected) in [
        (vec!["--listen"], "expected one argument"),
        (vec!["--other"], "unrecognized arguments"),
        (vec![], "required: --listen and --key-file"),
    ] {
        let output = home.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn reload_ignores_an_unreadable_key_file_and_fails_cleanly() {
    let home = Home::new();
    let gateway = Gateway::start(200, r#"{"reloaded":true}"#);
    let missing = home.root().join("absent.key");
    fs::create_dir_all(home.root()).unwrap();
    let output = home.run(&[
        "--listen",
        &gateway.listen.clone(),
        "--key-file",
        missing.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("absent.key"),
        "stderr must name the key file: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn reload_help_exits_zero() {
    let home = Home::new();
    let output = home.run(&["--help"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("usage: llmux2-reload"));
}

#[test]
fn pr289_reload_refuses_a_non_loopback_plaintext_target() {
    let home = Home::new();
    let output = home.run(&[
        "--listen",
        "192.0.2.1:9",
        "--key-file",
        home.key_file("secret-dashboard-key").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plain HTTP") && stderr.contains("loopback"),
        "the refusal must name the plaintext-key rule: {stderr}"
    );
    assert!(
        !stderr.contains("secret-dashboard-key"),
        "the refusal must not repeat the key: {stderr}"
    );
}

#[test]
fn pr289_reload_accepts_ipv4_mapped_loopback() {
    let home = Home::new();
    let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
    let gateway = Gateway::start_on(
        &mapped.to_string(),
        200,
        r#"{"reloaded":true,"models":[],"warnings":[]}"#,
    );
    assert!(
        gateway.listen.contains("::ffff:"),
        "fixture must use the mapped loopback listener: {}",
        gateway.listen
    );
    let output = home.run(&[
        "--listen",
        &gateway.listen.clone(),
        "--key-file",
        home.key_file("secret-dashboard-key").to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "IPv4-mapped loopback is still loopback: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, authorization) = gateway.accepted();
    assert_eq!(
        authorization.as_deref(),
        Some("Bearer secret-dashboard-key")
    );

    let output = home.run(&[
        "--listen",
        "[::ffff:192.0.2.1]:9",
        "--key-file",
        home.key_file("secret-dashboard-key").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plain HTTP") && stderr.contains("loopback"),
        "a non-loopback mapped address must stay refused: {stderr}"
    );
    assert!(
        !stderr.contains("secret-dashboard-key"),
        "the refusal must not repeat the key: {stderr}"
    );
}
