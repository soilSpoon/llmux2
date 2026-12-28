use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llmux2-ops-probe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn key(&self) -> PathBuf {
        let path = self.0.join("client.key");
        fs::write(&path, "probe-test-key\n").unwrap();
        path
    }
    fn state(&self) -> PathBuf {
        self.0.join("probe-state.json")
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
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

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
    declared_length: Option<usize>,
    hang: bool,
    trickle: Option<Duration>,
}
impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_string(),
            declared_length: None,
            hang: false,
            trickle: None,
        }
    }
    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: vec![],
            body: body.into(),
            declared_length: None,
            hang: false,
            trickle: None,
        }
    }
    fn truncated(body: &str, declared_length: usize) -> Self {
        Self {
            status: 200,
            headers: vec![],
            body: body.into(),
            declared_length: Some(declared_length),
            hang: false,
            trickle: None,
        }
    }
    fn hang() -> Self {
        Self {
            status: 200,
            headers: vec![],
            body: String::new(),
            declared_length: None,
            hang: true,
            trickle: None,
        }
    }
    fn trickle(status: u16, body: &str, interval: Duration) -> Self {
        Self {
            status,
            headers: vec![],
            body: body.into(),
            declared_length: None,
            hang: false,
            trickle: Some(interval),
        }
    }
}
struct Request {
    method: String,
    path: String,
    authorization: Option<String>,
    free_only: bool,
    body: Value,
}
struct Gateway {
    listen: String,
    requests: Arc<Mutex<Vec<Request>>>,
}
impl Gateway {
    fn start(replies: Vec<Reply>) -> (Self, mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (stop, stopped) = mpsc::channel();
        let capture = requests.clone();
        thread::spawn(move || loop {
            listener.set_nonblocking(true).unwrap();
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let request = read_request(&mut stream);
                    capture.lock().unwrap().push(request);
                    let reply = replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| Reply::text(500, "no scripted reply"));
                    if reply.hang {
                        // Never respond; poll stop so the test can shut down.
                        for _ in 0..1200 {
                            if stopped.try_recv().is_ok() {
                                return;
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                        return;
                    }
                    let mut response = format!("HTTP/1.1 {}\r\n", status_line(reply.status));
                    let mut headers = reply.headers;
                    headers.push((
                        "content-length".into(),
                        reply
                            .declared_length
                            .unwrap_or(reply.body.len())
                            .to_string(),
                    ));
                    headers.push(("connection".into(), "close".into()));
                    for (name, value) in headers {
                        response += &format!("{name}: {value}\r\n");
                    }
                    response += "\r\n";
                    response += &reply.body;
                    if let Some(interval) = reply.trickle {
                        for byte in response.as_bytes() {
                            if stream.write_all(&[*byte]).is_err() {
                                break;
                            }
                            let _ = stream.flush();
                            thread::sleep(interval);
                        }
                    } else {
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.try_recv().is_ok() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return,
            }
        });
        (Self { listen, requests }, stop)
    }
    fn paths(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }
    fn chat_models(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .filter_map(|r| r.body["model"].as_str().map(str::to_string))
            .collect()
    }
    fn authorized(&self) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path != "/healthz")
            .all(|r| r.authorization.as_deref() == Some("Bearer probe-test-key"))
    }
}
fn status_line(status: u16) -> &'static str {
    match status {
        200 => "200 OK",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        429 => "429 Too Many Requests",
        503 => "503 Service Unavailable",
        _ => "500 Internal Server Error",
    }
}
fn read_request(stream: &mut std::net::TcpStream) -> Request {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap().to_string(),
        parts.next().unwrap().to_string(),
    );
    let mut authorization = None;
    let mut free_only = false;
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_string());
            }
            if name.eq_ignore_ascii_case("x-llmux-free-only") {
                free_only = value.trim() == "true";
            }
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    Request {
        method,
        path,
        authorization,
        free_only,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    }
}
fn models_reply() -> Reply {
    Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"beta","object":"model","billing":"free"},
            {"id":"alpha","object":"model","billing":"free"},
            {"id":"gamma","object":"model","billing":"free"}
        ]}),
    )
}
/// Probe-mechanics tests rerun the same lane back to back; they switch the
/// per-lane daily budget off. Budget tests call `budgeted` instead.
fn listen_flag(home: &Home, gateway: &Gateway, extra: &[&str]) -> Output {
    let mut args = extra.to_vec();
    if !args.contains(&"--daily-cap") {
        args.extend(["--daily-cap", "0"]);
    }
    budgeted(home, gateway, &args)
}
fn budgeted(home: &Home, gateway: &Gateway, extra: &[&str]) -> Output {
    let mut args = vec![
        "--listen".into(),
        gateway.listen.clone(),
        "--key-file".into(),
        home.key().to_string_lossy().into_owned(),
        "--state-file".into(),
        home.state().to_string_lossy().into_owned(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    let output = Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
        .args(&args)
        .env("HOME", &home.0)
        .output()
        .unwrap();
    output
}
fn summary(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout was not JSON: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn probe_help_and_argument_errors() {
    let home = Home::new();
    let output = home.run(&["--help"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("usage:"));
    let output = home.run(&["--bogus"]);
    assert_eq!(output.status.code(), Some(2));
    let output = home.run(&["--timeout", "abc"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn nonpositive_or_unrepresentable_timeout_is_an_argument_error() {
    let home = Home::new();
    for args in [
        vec!["--timeout", "NaN"],
        vec!["--timeout", "inf"],
        vec!["--timeout=-1"],
        vec!["--timeout", "0"],
    ] {
        let output = home.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let output = home.run(&["--timeout", "5"]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn all_probe_formats_send_provider_compatible_token_limits() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"choices":[{}]})),
        Reply::json(200, json!({"output":[]})),
        Reply::json(200, json!({"content":[{"type":"text"}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--all-formats"]);
    stop.send(()).unwrap();
    assert_eq!(output.status.code(), Some(0));
    let requests = gateway.requests.lock().unwrap();
    let limits: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "POST")
        .map(|request| {
            let field = if request.path == "/v1/responses" {
                "max_output_tokens"
            } else {
                "max_tokens"
            };
            (request.path.as_str(), request.body[field].as_u64())
        })
        .collect();
    assert_eq!(limits.len(), 3);
    assert!(
        limits
            .iter()
            .all(|(_, limit)| limit.is_some_and(|n| n >= 16)),
        "probe token limits must be at least 16: {limits:?}"
    );
}

#[test]
fn healthy_gateway_probes_each_route_and_reports_json() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]})),
    ]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    assert_eq!(report["ok"], true);
    let names: Vec<_> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["healthz", "models", "chat:alpha"]);
    assert!(gateway.authorized());
    assert_eq!(
        gateway.paths(),
        [
            "GET /healthz",
            "GET /v1/models",
            "POST /v1/chat/completions"
        ]
    );
    stop.send(()).unwrap();
}

#[test]
fn rotation_walks_the_sorted_model_list_across_runs() {
    let home = Home::new();
    for (expected, code) in [("alpha", 0), ("beta", 0), ("gamma", 0), ("alpha", 0)] {
        let (gateway, stop) = Gateway::start(vec![
            Reply::text(200, "ok"),
            models_reply(),
            Reply::json(200, json!({"choices":[{}]})),
        ]);
        let output = listen_flag(&home, &gateway, &[]);
        assert_eq!(output.status.code(), Some(code));
        assert_eq!(gateway.chat_models(), [expected]);
        stop.send(()).unwrap();
    }
    let state: Value = serde_json::from_str(&fs::read_to_string(home.state()).unwrap()).unwrap();
    assert_eq!(state["next"], 1);
}

#[test]
fn failing_model_probe_exits_one_and_reports_status() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(429, json!({"error":{"message":"quota"}})),
    ]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["ok"], false);
    let chat = &report["checks"][2];
    assert_eq!(chat["status"], 429);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("probe-test-key"));
    stop.send(()).unwrap();
}

#[test]
fn unreachable_gateway_reports_error_and_exits_one() {
    let home = Home::new();
    let dead = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    };
    let output = listen_flag(
        &home,
        &Gateway {
            listen: dead,
            requests: Arc::new(Mutex::new(vec![])),
        },
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn explicit_models_probe_each_listed_model() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"choices":[{}]})),
        Reply::json(200, json!({"choices":[{}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--models", "gamma,alpha"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["gamma", "alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn all_formats_adds_responses_and_anthropic_probes() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"choices":[{}]})),
        Reply::json(200, json!({"output":[]})),
        Reply::json(200, json!({"content":[{"type":"text"}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--all-formats"]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    let names: Vec<_> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "healthz",
            "models",
            "chat:alpha",
            "responses:alpha",
            "anthropic:alpha"
        ]
    );
    assert_eq!(
        gateway.paths(),
        [
            "GET /healthz",
            "GET /v1/models",
            "POST /v1/chat/completions",
            "POST /v1/responses",
            "POST /v1/messages"
        ]
    );
    stop.send(()).unwrap();
}

#[test]
fn healthz_failure_never_sends_the_key() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![Reply::text(503, "no")]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["ok"], false);
    assert_eq!(gateway.paths(), ["GET /healthz"]);
    stop.send(()).unwrap();
}

#[test]
fn forbidden_model_is_skipped_not_failed() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(403, json!({"error":{"message":"model_not_allowed"}})),
    ]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    assert_eq!(report["ok"], true);
    assert_eq!(
        report["checks"][2]["skipped"],
        "key is not permitted for this model"
    );
    stop.send(()).unwrap();
}

#[test]
fn empty_model_catalog_fails_the_models_check() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        Reply::json(200, json!({"object":"list","data":[]})),
    ]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["checks"][1]["ok"], false);
    stop.send(()).unwrap();
}

#[test]
fn unusable_chat_body_fails_the_probe() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"unexpected": true})),
    ]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["checks"][2]["error"], "unusable chat response body");
    stop.send(()).unwrap();
}

#[test]
fn pinned_forbidden_model_fails() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(403, json!({"error":{"message":"model_not_allowed"}})),
    ]);
    let output = listen_flag(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["checks"][2]["ok"], false);
    assert!(report["checks"][2]["skipped"].is_null());
    stop.send(()).unwrap();
}

#[test]
fn format_probes_walk_past_key_restricted_models() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(403, json!({"error":{"message":"model_not_allowed"}})),
        Reply::json(403, json!({"error":{"message":"model_not_allowed"}})),
        Reply::json(200, json!({"output":[]})),
        Reply::json(403, json!({"error":{"message":"model_not_allowed"}})),
        Reply::json(200, json!({"content":[{"type":"text"}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--all-formats"]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    assert_eq!(report["ok"], true);
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "healthz",
            "models",
            "chat:alpha",
            "responses:alpha",
            "responses:beta",
            "anthropic:alpha",
            "anthropic:beta"
        ]
    );
    assert_eq!(
        report["checks"][3]["skipped"],
        "key is not permitted for this model"
    );
    assert_eq!(report["checks"][4]["ok"], true);
    stop.send(()).unwrap();
}

#[test]
fn empty_catalog_with_pinned_models_still_verifies() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        Reply::json(200, json!({"object":"list","data":[]})),
        Reply::json(200, json!({"choices":[{}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--models", "pinned"]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    assert_eq!(report["ok"], true);
    assert_eq!(report["checks"][1]["ok"], true);
    assert_eq!(report["checks"][2]["name"], "chat:pinned");
    stop.send(()).unwrap();
}

#[test]
fn empty_catalog_pinned_scarce_claude_is_not_healthy_evidence() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        Reply::json(200, json!({"object":"list","data":[]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--models", "claude-missing"]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["ok"], false);
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "chat:claude-missing")
        .unwrap();
    assert_eq!(check["ok"], false);
    assert_eq!(check["evidence"], "catalog_absent");
    assert!(check["error"]
        .as_str()
        .unwrap()
        .contains("absent from the authenticated catalog"));
    assert!(check.get("skipped").is_none());
    assert_eq!(gateway.paths(), ["GET /healthz", "GET /v1/models"]);
    stop.send(()).unwrap();
}

#[test]
fn empty_models_pin_is_an_argument_error() {
    let home = Home::new();
    let output = home.run(&["--models", ""]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--models"));
}

#[test]
fn truncated_body_fails_the_health_check() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![Reply::truncated("ok", 100)]);
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["checks"][0]["ok"], false);
    assert!(report["checks"][0]["error"]
        .as_str()
        .unwrap()
        .contains("failed to fill whole buffer"));
    stop.send(()).unwrap();
}

#[test]
fn trickling_response_still_fails_at_the_request_deadline() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::trickle(200, "ok", Duration::from_millis(50)),
        models_reply(),
        Reply::json(200, json!({"choices":[{}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--timeout", "1"]);
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    assert_eq!(report["checks"][0]["ok"], false);
    assert!(report["checks"][0]["error"]
        .as_str()
        .unwrap()
        .contains("deadline"));
    stop.send(()).unwrap();
}

#[test]
fn killed_probe_does_not_advance_the_rotation_cursor() {
    let home = Home::new();
    let (gateway, stop) =
        Gateway::start(vec![Reply::text(200, "ok"), models_reply(), Reply::hang()]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
        .args([
            "--listen".into(),
            gateway.listen.clone(),
            "--key-file".into(),
            home.key().to_string_lossy().into_owned(),
            "--state-file".into(),
            home.state().to_string_lossy().into_owned(),
            "--timeout".into(),
            "300".into(),
        ])
        .env("HOME", &home.0)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while gateway.paths().len() < 3 {
        assert!(
            Instant::now() < deadline,
            "probe never reached the chat probe"
        );
        thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    let _ = child.wait().unwrap();
    let state = fs::read_to_string(home.state())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    assert!(
        state.as_ref().is_none_or(|s| s["next"].as_u64() == Some(0)),
        "rotation cursor advanced before the probes completed"
    );
    stop.send(()).unwrap();
}

#[test]
fn consecutive_404s_mark_a_model_dead_after_the_threshold() {
    let home = Home::new();
    let dead = || Reply::json(404, json!({"error":{"code":"model_not_found"}}));
    let ok = || Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        dead(), // run 1: alpha 404
        Reply::text(200, "ok"),
        models_reply(),
        ok(), // run 2: beta ok
        Reply::text(200, "ok"),
        models_reply(),
        ok(), // run 3: gamma ok
        Reply::text(200, "ok"),
        models_reply(),
        dead(), // run 4: alpha 404 again
    ]);
    for (model, code, dead_count) in [
        ("alpha", 1, 0),
        ("beta", 0, 0),
        ("gamma", 0, 0),
        ("alpha", 1, 1),
    ] {
        let output = listen_flag(&home, &gateway, &[]);
        assert_eq!(output.status.code(), Some(code), "{model}");
        assert_eq!(gateway.chat_models().last().unwrap(), model);
        let report = summary(&output);
        assert_eq!(report["dead"].as_array().unwrap().len(), dead_count);
        if dead_count == 1 {
            assert_eq!(report["dead"], json!(["alpha"]));
        }
    }
    stop.send(()).unwrap();
}

#[test]
fn a_success_clears_the_failure_streak() {
    let home = Home::new();
    let dead = || Reply::json(404, json!({"error":{"code":"model_not_found"}}));
    let ok = || Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
        Reply::text(200, "ok"),
        models_reply(),
        ok(),
    ]);
    for (code, expected) in [(1, 0), (1, 1), (0, 0)] {
        let output = listen_flag(&home, &gateway, &["--models", "alpha"]);
        assert_eq!(output.status.code(), Some(code));
        let report = summary(&output);
        let dead_list: Vec<_> = report["dead"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::as_str)
            .collect();
        assert_eq!(dead_list.len(), expected, "{:?}", report["dead"]);
        if expected == 1 {
            assert_eq!(dead_list, [Some("alpha")]);
        }
    }
    stop.send(()).unwrap();
}

#[test]
fn transient_statuses_never_count_as_dead() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(429, json!({"error":{"message":"cooldown"}})),
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(502, json!({"error":{"message":"upstream_error"}})),
    ]);
    for _ in 0..2 {
        let output = listen_flag(&home, &gateway, &["--models", "alpha", "--dead-after", "1"]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(summary(&output)["dead"], json!([]));
    }
    stop.send(()).unwrap();
}

#[test]
fn a_non_404_failure_resets_the_streak() {
    let home = Home::new();
    let dead = || Reply::json(404, json!({"error":{"code":"model_not_found"}}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(429, json!({"error":{"message":"cooldown"}})),
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
    ]);
    // 429 then 404 is one consecutive 404, not two: the streak must not fire.
    for expected in [0, 0, 1] {
        let output = listen_flag(&home, &gateway, &["--models", "alpha"]);
        assert_eq!(summary(&output)["dead"].as_array().unwrap().len(), expected);
    }
    stop.send(()).unwrap();
}

#[test]
fn sweep_probes_every_listed_model_without_moving_the_cursor() {
    let home = Home::new();
    let ok = || Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok(),
        ok(),
        ok(),
        Reply::text(200, "ok"),
        models_reply(),
        ok(),
    ]);
    let output = listen_flag(&home, &gateway, &["--sweep"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha", "beta", "gamma"]);
    let state: Value = serde_json::from_str(&fs::read_to_string(home.state()).unwrap()).unwrap();
    assert_eq!(state["next"], json!(0));
    // A routine run afterwards still rotates from the untouched cursor.
    let output = listen_flag(&home, &gateway, &[]);
    assert_eq!(gateway.chat_models().last().unwrap(), "alpha");
    assert_eq!(summary(&output)["dead"], json!([]));
    stop.send(()).unwrap();
}

#[test]
fn sweep_never_probes_a_billed_model() {
    // The sweep must never spend on paid or quota-capped legs: only models
    // the gateway advertises as `billing = "free"` are probed, and a missing
    // or unrecognized marker counts as billed.
    let home = Home::new();
    let ok = || Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"beta","object":"model","billing":"billed"},
                {"id":"alpha","object":"model","billing":"free"},
                {"id":"gamma","object":"model"}
            ]}),
        ),
        ok(),
        Reply::text(200, "{\"output\":[]}"),
        Reply::text(200, "{\"content\":[{\"type\":\"text\"}]}"),
    ]);
    let output = listen_flag(&home, &gateway, &["--sweep", "--all-formats"]);
    assert_eq!(output.status.code(), Some(0));
    let probed: Vec<String> = gateway
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.starts_with("/v1/") && r.path != "/v1/models")
        .filter_map(|r| r.body["model"].as_str().map(str::to_string))
        .collect();
    assert_eq!(probed, ["alpha", "alpha", "alpha"]);
    // Every sweep probe carries x-llmux-free-only so the gateway never routes
    // it to a billed leg (OmniRoute fallbacks included); the models listing
    // itself is not a probe.
    let probes: Vec<bool> = gateway
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.starts_with("/v1/") && r.path != "/v1/models")
        .map(|r| r.free_only)
        .collect();
    assert!(probes.iter().all(|flag| *flag));
    let report = summary(&output);
    let skipped: Vec<_> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|check| {
            check["name"]
                .as_str()
                .filter(|_| check["skipped"].is_string())
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(skipped, ["chat:beta", "chat:gamma"]);
    stop.send(()).unwrap();
}

fn scarce_catalog_reply() -> Reply {
    Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"alpha","object":"model","billing":"free"},
            {"id":"claude-haiku-5.5","object":"model","billing":"free"}
        ]}),
    )
}

#[test]
fn scarce_claude_defaults_to_catalog_only_without_inference() {
    let home = Home::new();
    let ok = || Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        scarce_catalog_reply(),
        ok(),
        Reply::json(200, json!({"output":[]})),
        Reply::json(200, json!({"content":[{"type":"text"}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--sweep", "--all-formats"]);
    assert_eq!(output.status.code(), Some(0));
    let probed: Vec<String> = gateway
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.starts_with("/v1/") && r.path != "/v1/models")
        .filter_map(|r| r.body["model"].as_str().map(str::to_string))
        .collect();
    assert_eq!(probed, ["alpha", "alpha", "alpha"]);
    let report = summary(&output);
    let scarce = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "chat:claude-haiku-5.5")
        .unwrap();
    assert_eq!(scarce["skipped"], "scarce_claude");
    assert_eq!(scarce["evidence"], "catalog_only");
    stop.send(()).unwrap();
}

#[test]
fn pinned_present_scarce_claude_stays_catalog_only() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), scarce_catalog_reply()]);
    let output = listen_flag(&home, &gateway, &["--models", "claude-haiku-5.5"]);
    assert_eq!(output.status.code(), Some(0));
    let report = summary(&output);
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "chat:claude-haiku-5.5")
        .unwrap();
    assert_eq!(check["ok"], true);
    assert_eq!(check["skipped"], "scarce_claude");
    assert_eq!(check["evidence"], "catalog_only");
    assert_eq!(gateway.paths(), ["GET /healthz", "GET /v1/models"]);
    stop.send(()).unwrap();
}

#[test]
fn probe_scarce_flag_is_required_before_a_claude_inference_probe() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        scarce_catalog_reply(),
        Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]})),
        Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]})),
    ]);
    let output = listen_flag(&home, &gateway, &["--sweep", "--probe-scarce"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha", "claude-haiku-5.5"]);
    stop.send(()).unwrap();
}

#[test]
fn sweep_rejects_a_pinned_model_list() {
    let home = Home::new();
    let output = home.run(&["--sweep", "--models", "alpha"]);
    assert!(output.status.code().is_some_and(|code| code > 0));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("--sweep cannot be combined with --models"));
}

#[test]
fn sweep_accumulates_streaks_toward_the_dead_list() {
    let home = Home::new();
    let dead = || Reply::json(404, json!({"error":{"code":"model_not_found"}}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
        dead(),
        dead(),
    ]);
    let output = listen_flag(&home, &gateway, &["--sweep", "--dead-after", "1"]);
    assert_eq!(summary(&output)["dead"], json!(["alpha", "beta", "gamma"]));
    stop.send(()).unwrap();
}

#[test]
fn dead_file_writes_the_dead_model_list_with_its_run_evidence() {
    let home = Home::new();
    let dead_file = home.0.join("dead.json");
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(404, json!({"error":{"code":"model_not_found"}})),
    ]);
    let output = listen_flag(
        &home,
        &gateway,
        &[
            "--models",
            "alpha",
            "--dead-after",
            "1",
            "--dead-file",
            dead_file.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(summary(&output)["dead"], json!(["alpha"]));
    let written: Value = serde_json::from_str(&fs::read_to_string(dead_file).unwrap()).unwrap();
    assert_eq!(written["models"], json!(["alpha"]));
    assert_eq!(written["schema_version"], json!(1));
    assert!(
        written["run_id"]
            .as_str()
            .is_some_and(|run| !run.is_empty()),
        "the evidence must name the run that observed the lanes: {written}"
    );
    assert!(
        written["observed_at_unix"]
            .as_u64()
            .is_some_and(|at| at > 0),
        "the evidence must be dated: {written}"
    );
    stop.send(()).unwrap();
}

#[test]
fn dead_after_rejects_zero_and_nonnumeric_values() {
    let home = Home::new();
    for args in [
        vec!["--dead-after", "0"],
        vec!["--dead-after", "abc"],
        vec!["--dead-after=-1"],
    ] {
        let output = home.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn unsavable_rotation_cursor_still_reports_probe_results() {
    let home = Home::new();
    let blocker = home.0.join("blocker");
    fs::write(&blocker, "x").unwrap();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::json(200, json!({"choices":[{}]})),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
        .args([
            "--listen",
            &gateway.listen,
            "--key-file",
            &home.key().to_string_lossy(),
            "--state-file",
            &blocker.join("state.json").to_string_lossy(),
        ])
        .env("HOME", &home.0)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report = summary(&output);
    let checks = report["checks"].as_array().unwrap();
    // The budget ledger sits next to the state file, so it is unsavable too
    // and reported the same way.
    assert_eq!(checks.len(), 5);
    assert_eq!(checks[3]["name"], "rotation-state");
    assert_eq!(checks[3]["ok"], false);
    assert_eq!(checks[4]["name"], "probe-budget");
    assert_eq!(checks[4]["ok"], false);
    assert_eq!(checks[2]["ok"], true);
    stop.send(()).unwrap();
}

// --- WO-310: synthetic probes must not spend scarce free quota ---

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
const HOUR_MS: u64 = 3_600_000;
fn ok_chat() -> Reply {
    Reply::json(200, json!({"choices":[{"message":{"content":"ok"}}]}))
}
fn write_request_log(home: &Home, records: &[Value]) -> PathBuf {
    let dir = home.0.join("llmux2").join("logs");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("requests.jsonl");
    let mut text = String::from("{\"truncated\": partial line from a rotated tail\n");
    for record in records {
        text += &record.to_string();
        text.push('\n');
    }
    fs::write(&path, text).unwrap();
    path
}
fn routed(model: &str, ts_ms: u64) -> Value {
    json!({"ts_ms": ts_ms, "request_id": "r", "model": model, "client_key": "key_buyer",
           "image_count": 0, "attempts": 1, "legs": [], "latency_ms": 5, "outcome": "routed"})
}
/// The budget ledger lives next to the state file, shared by every probe unit
/// whose state file sits in the same directory.
fn ledger(home: &Home) -> PathBuf {
    home.0.join("probe-budget.json")
}
fn seed_budget(home: &Home, budget: Value) {
    fs::write(ledger(home), budget.to_string()).unwrap();
}
fn read_ledger(home: &Home) -> Value {
    serde_json::from_str(&fs::read_to_string(ledger(home)).unwrap()).unwrap()
}
fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} check in {report}"))
}

#[test]
fn recent_buyer_success_in_the_default_request_log_skips_the_probe() {
    let home = Home::new();
    let now = now_ms();
    // The default path is the production request log, so a deployed binary
    // needs no unit change to see buyer traffic.
    write_request_log(
        &home,
        &[
            routed("alpha", now - 10 * 60_000),
            json!({"ts_ms": now - 60_000, "model": "beta", "outcome": "error",
                   "error_kind": "all_candidates_exhausted"}),
            routed("gamma", now - 3 * HOUR_MS),
        ],
    );
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        ok_chat(),
    ]);
    let output = budgeted(&home, &gateway, &["--models", "alpha,beta,gamma"]);
    assert_eq!(output.status.code(), Some(0));
    // A failed buyer request and a success older than the window are not
    // evidence; only alpha's 10-minute-old success is.
    assert_eq!(gateway.chat_models(), ["beta", "gamma"]);
    let report = summary(&output);
    let alpha = check(&report, "chat:alpha");
    assert_eq!(alpha["ok"], true);
    assert_eq!(alpha["skipped"], "recent_success");
    assert_eq!(alpha["last_success_ms"], now - 10 * 60_000);
    stop.send(()).unwrap();
}

#[test]
fn recent_success_window_is_configurable_and_zero_disables_it() {
    let home = Home::new();
    let now = now_ms();
    let log = write_request_log(&home, &[routed("alpha", now - 90 * 60_000)]);
    let log = log.to_string_lossy().into_owned();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
    ]);
    let args = [
        "--models",
        "alpha",
        "--request-log",
        &log,
        "--daily-cap",
        "0",
    ];
    let wide = [&args[..], &["--recent-success-minutes", "120"]].concat();
    let output = budgeted(&home, &gateway, &wide);
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "recent_success"
    );
    assert!(gateway.chat_models().is_empty());
    let off = [&args[..], &["--recent-success-minutes", "0"]].concat();
    let output = budgeted(&home, &gateway, &off);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn the_probes_own_requests_are_not_buyer_evidence() {
    let home = Home::new();
    let now = now_ms();
    // The log line written by this probe's previous call falls inside the
    // window the probe recorded for itself, so it cannot vouch for the lane.
    write_request_log(&home, &[routed("alpha", now - 30 * 60_000)]);
    seed_budget(
        &home,
        json!({"alpha": {"probes": [[now - 30 * 60_000 - 800, now - 30 * 60_000 + 50]]}}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    let output = budgeted(&home, &gateway, &["--models", "alpha", "--daily-cap", "0"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn a_parked_lane_is_not_probed_until_its_reset() {
    let home = Home::new();
    let mut parked = Reply::json(429, json!({"error":{"message":"quota exhausted"}}));
    parked.headers.push(("retry-after".into(), "3600".into()));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        parked,
        Reply::text(200, "ok"),
        models_reply(),
    ]);
    let args = ["--models", "alpha", "--daily-cap", "0"];
    let output = budgeted(&home, &gateway, &args);
    assert_eq!(output.status.code(), Some(1));
    let before = now_ms();
    let output = budgeted(&home, &gateway, &args);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        gateway.chat_models(),
        ["alpha"],
        "the parked lane was re-probed"
    );
    let alpha = summary(&output);
    let alpha = check(&alpha, "chat:alpha");
    assert_eq!(alpha["skipped"], "parked");
    let until = alpha["parked_until_ms"].as_u64().unwrap();
    assert!(
        until > before + 3_500_000 && until <= before + 3_600_000,
        "{until}"
    );
    stop.send(()).unwrap();
}

#[test]
fn an_expired_park_probes_again() {
    let home = Home::new();
    seed_budget(
        &home,
        json!({"alpha": {"parked_until_ms": now_ms() - 1_000}}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    let output = budgeted(&home, &gateway, &["--models", "alpha", "--daily-cap", "0"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn the_default_daily_cap_spaces_probes_across_the_day() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        Reply::text(200, "ok"),
        models_reply(),
    ]);
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(output.status.code(), Some(0));
    // The default cap of 4 per day allows one probe per lane every ~6 hours,
    // so the hourly timer's next run leaves the lane alone.
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    let report = summary(&output);
    let alpha = check(&report, "chat:alpha");
    assert_eq!(alpha["skipped"], "daily_cap");
    assert_eq!(alpha["probes_24h"], 1);
    stop.send(()).unwrap();
}

#[test]
fn the_daily_cap_counts_probes_in_the_last_24_hours() {
    let home = Home::new();
    let now = now_ms();
    let window =
        |hours_ago: u64| json!([now - hours_ago * HOUR_MS, now - hours_ago * HOUR_MS + 900]);
    // Four probes 6+ hours apart: spacing alone would allow a fifth.
    seed_budget(
        &home,
        json!({
            "alpha": {"probes": [window(23), window(17), window(11), window(7)]},
            "beta": {"probes": [window(25), window(17), window(11), window(7)]},
        }),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    let output = budgeted(&home, &gateway, &["--models", "alpha,beta"]);
    assert_eq!(output.status.code(), Some(0));
    // beta's oldest probe aged out of the 24-hour window.
    assert_eq!(gateway.chat_models(), ["beta"]);
    let report = summary(&output);
    assert_eq!(check(&report, "chat:alpha")["skipped"], "daily_cap");
    assert_eq!(check(&report, "chat:alpha")["probes_24h"], 4);
    assert_eq!(
        read_ledger(&home)["beta"]["probes"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    stop.send(()).unwrap();
}

#[test]
fn a_recent_success_clears_the_dead_streak_but_a_pending_404_still_probes() {
    let home = Home::new();
    let dead = || Reply::json(404, json!({"error":{"code":"model_not_found"}}));
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        dead(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
    ]);
    let args = ["--models", "alpha", "--daily-cap", "0", "--dead-after", "2"];
    assert_eq!(budgeted(&home, &gateway, &args).status.code(), Some(1));
    // A buyer success from before this run's own probe window clears the
    // streak, but it cannot prove the leg that just 404-ed came back: the
    // probe still runs, so the lane's own attempt decides.
    write_request_log(&home, &[routed("alpha", now_ms() - 5 * 60_000)]);
    let output = budgeted(&home, &gateway, &args);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha", "alpha"]);
    assert_eq!(check(&summary(&output), "chat:alpha")["status"], json!(200));
    let state: Value = serde_json::from_str(&fs::read_to_string(home.state()).unwrap()).unwrap();
    assert!(state["failures"].get("alpha").is_none(), "{state}");
    stop.send(()).unwrap();
}

#[test]
fn budget_flags_reject_bad_values() {
    let home = Home::new();
    for args in [
        vec!["--daily-cap", "-1"],
        vec!["--daily-cap", "x"],
        vec!["--recent-success-minutes", "soon"],
    ] {
        assert_eq!(home.run(&args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn the_hourly_probe_and_the_sweep_share_one_budget_ledger() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        Reply::text(200, "ok"),
        models_reply(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
    ]);
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(output.status.code(), Some(0));
    // A second unit with its own state file in the same directory (the sweep)
    // sees the first unit's spend.
    let sweep_state = home.0.join("probe-sweep-state.json");
    let sweep_state = sweep_state.to_string_lossy().into_owned();
    let key = home.key().to_string_lossy().into_owned();
    let sweep = |extra: &[&str]| {
        let mut args = vec![
            "--listen",
            gateway.listen.as_str(),
            "--key-file",
            key.as_str(),
            "--state-file",
            sweep_state.as_str(),
            "--models",
            "alpha",
        ];
        args.extend_from_slice(extra);
        Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
            .args(&args)
            .env("HOME", &home.0)
            .output()
            .unwrap()
    };
    let output = sweep(&[]);
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "daily_cap"
    );
    assert_eq!(gateway.chat_models(), ["alpha"]);
    // The first unit's own request in the gateway log is synthetic traffic,
    // not buyer evidence for the second unit either.
    let window = read_ledger(&home)["alpha"]["probes"][0].clone();
    let middle = (window[0].as_u64().unwrap() + window[1].as_u64().unwrap()) / 2;
    write_request_log(&home, &[routed("alpha", middle)]);
    let output = sweep(&["--daily-cap", "0"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha", "alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn aliases_of_one_route_share_its_budget_and_evidence() {
    let home = Home::new();
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"alpha","billing":"free","root":"alpha"},
            {"id":"alpha-alias","billing":"free","root":"alpha"},
            {"id":"beta","billing":"free","root":"beta"},
            {"id":"beta-alias","billing":"free","root":"beta"}
        ]}),
    );
    // A buyer used beta under its alias spelling.
    write_request_log(&home, &[routed("beta-alias", now_ms() - 60_000)]);
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog, ok_chat()]);
    let output = budgeted(
        &home,
        &gateway,
        &["--models", "alpha,alpha-alias,beta,beta-alias"],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    let report = summary(&output);
    assert_eq!(check(&report, "chat:alpha-alias")["skipped"], "daily_cap");
    assert_eq!(check(&report, "chat:beta")["skipped"], "recent_success");
    assert_eq!(
        check(&report, "chat:beta-alias")["skipped"],
        "recent_success"
    );
    assert!(read_ledger(&home).get("alpha-alias").is_none());
    stop.send(()).unwrap();
}

/// Moves every recorded probe window `hours` into the past, as if the units
/// had run that long ago. The published 404 window ages with the units that
/// published it; a streak a unit still holds in its own state does not.
fn age_ledger(home: &Home, hours: u64) {
    let mut lanes = read_ledger(home);
    for lane in lanes.as_object_mut().unwrap().values_mut() {
        for window in lane["probes"].as_array_mut().into_iter().flatten() {
            for edge in window.as_array_mut().unwrap() {
                *edge = json!(edge.as_u64().unwrap() - hours * HOUR_MS);
            }
        }
        for key in ["first_ms", "last_ms"] {
            if let Some(at) = lane[key].as_u64() {
                lane[key] = json!(at.saturating_sub(hours * HOUR_MS));
            }
        }
    }
    fs::write(ledger(home), lanes.to_string()).unwrap();
}
fn not_found() -> Reply {
    Reply::json(404, json!({"error":{"code":"model_not_found"}}))
}

#[test]
fn a_dead_alias_marks_its_canonical_route_dead() {
    let home = Home::new();
    // `alpha` is an alias of `zeta` and sorts first, so it spends the lane's
    // slot each sweep; its 404s are the route's 404s.
    let catalog = || {
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"alpha","billing":"free","root":"zeta"},
                {"id":"zeta","billing":"free","root":"zeta"}
            ]}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        catalog(),
        not_found(),
        Reply::text(200, "ok"),
        catalog(),
        not_found(),
    ]);
    let dead_file = home.0.join("dead-models.json");
    let dead_arg = dead_file.to_string_lossy().into_owned();
    let args = ["--sweep", "--dead-file", dead_arg.as_str()];
    budgeted(&home, &gateway, &args);
    age_ledger(&home, 7);
    let output = budgeted(&home, &gateway, &args);
    assert_eq!(gateway.chat_models(), ["alpha", "alpha"]);
    // The importer drops a model by its own name and its aliases by target,
    // so the dead list names the canonical route.
    assert_eq!(summary(&output)["dead"], json!(["zeta"]));
    let written: Value = serde_json::from_str(&fs::read_to_string(&dead_file).unwrap()).unwrap();
    assert_eq!(written["models"], json!(["zeta"]));
    stop.send(()).unwrap();
}

#[test]
fn hourly_404s_reach_the_sweep_dead_file_even_when_the_sweep_skips_the_lane() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        ok_chat(),
    ]);
    budgeted(&home, &gateway, &["--models", "alpha"]);
    age_ledger(&home, 7);
    budgeted(&home, &gateway, &["--models", "alpha"]);
    // The sweep runs within alpha's spacing window, so it may not probe it,
    // but the hourly unit's deterministic 404s still count.
    let dead_file = home.0.join("dead-models.json");
    let output = Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
        .args([
            "--listen",
            &gateway.listen,
            "--key-file",
            &home.key().to_string_lossy(),
            "--state-file",
            &home.0.join("probe-sweep-state.json").to_string_lossy(),
            "--sweep",
            "--dead-file",
            &dead_file.to_string_lossy(),
        ])
        .env("HOME", &home.0)
        .output()
        .unwrap();
    let report = summary(&output);
    assert_eq!(check(&report, "chat:alpha")["skipped"], "daily_cap");
    assert_eq!(gateway.chat_models(), ["alpha", "alpha", "beta", "gamma"]);
    let written: Value = serde_json::from_str(&fs::read_to_string(&dead_file).unwrap()).unwrap();
    assert_eq!(written["models"], json!(["alpha"]));
    stop.send(()).unwrap();
}

#[test]
fn a_streak_from_an_older_state_file_keeps_counting() {
    let home = Home::new();
    // Older binaries kept the streak in each unit's state file.
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {"count": 1, "status": 404}}}).to_string(),
    )
    .unwrap();
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), not_found()]);
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(summary(&output)["dead"], json!(["alpha"]));
    // The unit's own streak stays in its own state file.
    let state: Value = serde_json::from_str(&fs::read_to_string(home.state()).unwrap()).unwrap();
    assert_eq!(state["failures"]["alpha"]["count"], 2, "{state}");
    stop.send(()).unwrap();
}

#[test]
fn a_streak_outlives_the_24_hour_budget_window() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
    ]);
    budgeted(&home, &gateway, &["--models", "alpha"]);
    // A week later (the sweep's cadence) an unrelated run prunes spent windows
    // but must keep alpha's pending 404 evidence.
    age_ledger(&home, 7 * 24);
    budgeted(&home, &gateway, &["--models", "beta", "--daily-cap", "0"]);
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(summary(&output)["dead"], json!(["alpha"]));
    stop.send(()).unwrap();
}

fn sweep_with(home: &Home, gateway: &Gateway, state: &str, extra: &[&str]) -> Output {
    let state = home.0.join(state);
    let dead = home.0.join("dead-models.json");
    Command::new(env!("CARGO_BIN_EXE_llmux2-probe"))
        .args([
            "--listen",
            &gateway.listen,
            "--key-file",
            &home.key().to_string_lossy(),
            "--state-file",
            &state.to_string_lossy(),
            "--dead-file",
            &dead.to_string_lossy(),
        ])
        .args(extra)
        .env("HOME", &home.0)
        .output()
        .unwrap()
}
/// The model list of the sweep's evidence object (`dead-models.json` also
/// carries the run_id and observed_at_unix the deploy guard requires).
fn dead_file(home: &Home) -> Value {
    let written: Value =
        serde_json::from_str(&fs::read_to_string(home.0.join("dead-models.json")).unwrap())
            .unwrap();
    written["models"].clone()
}

#[test]
fn a_billed_lane_buyers_use_never_reaches_the_dead_file() {
    let home = Home::new();
    let catalog = || {
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"alpha","billing":"free"},
                {"id":"delta","billing":"billed"}
            ]}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        catalog(),
        not_found(),
        Reply::text(200, "ok"),
        catalog(),
        not_found(),
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
    ]);
    // The routine unit (no --sweep) saw two 404s on the billed route...
    budgeted(&home, &gateway, &["--models", "delta"]);
    age_ledger(&home, 7);
    budgeted(&home, &gateway, &["--models", "delta"]);
    // ...then, an hour later, it recovered and served a buyer.
    age_ledger(&home, 1);
    write_request_log(&home, &[routed("delta", now_ms() - 60_000)]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &["--sweep"]);
    assert_eq!(check(&summary(&output), "chat:delta")["skipped"], "billed");
    assert_eq!(gateway.chat_models(), ["delta", "delta", "alpha"]);
    assert_eq!(dead_file(&home), json!([]));
    stop.send(()).unwrap();
}

#[test]
fn a_newer_success_from_another_unit_supersedes_an_older_streak() {
    let home = Home::new();
    // The routine unit's state still holds two 404s from before an upgrade.
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {"count": 2, "status": 404}}}).to_string(),
    )
    .unwrap();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        Reply::text(200, "ok"),
        models_reply(),
        Reply::text(200, "ok"),
        models_reply(),
    ]);
    // The sweep verifies recovery first.
    let output = sweep_with(
        &home,
        &gateway,
        "probe-sweep-state.json",
        &["--models", "alpha"],
    );
    assert_eq!(output.status.code(), Some(0));
    // The routine unit is then inside alpha's spacing window, so it cannot
    // probe; the sweep's newer success must still clear its old streak.
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    let report = summary(&output);
    assert_eq!(check(&report, "chat:alpha")["skipped"], "daily_cap");
    assert_eq!(report["dead"], json!([]));
    let output = sweep_with(
        &home,
        &gateway,
        "probe-sweep-state.json",
        &["--models", "alpha"],
    );
    assert_eq!(summary(&output)["dead"], json!([]));
    assert_eq!(dead_file(&home), json!([]));
    assert_eq!(gateway.chat_models(), ["alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn an_unwritable_ledger_never_loses_the_units_streak() {
    let home = Home::new();
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {"count": 1, "status": 404}}}).to_string(),
    )
    .unwrap();
    let blocked = home.0.join("ledger-dir");
    fs::create_dir(&blocked).unwrap();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
    ]);
    let output = budgeted(
        &home,
        &gateway,
        &[
            "--models",
            "alpha",
            "--budget-file",
            &blocked.to_string_lossy(),
        ],
    );
    assert_eq!(check(&summary(&output), "probe-budget")["ok"], false);
    // Fixed destination: the streak is still there and keeps counting.
    let output = budgeted(&home, &gateway, &["--models", "alpha", "--daily-cap", "0"]);
    assert_eq!(summary(&output)["dead"], json!(["alpha"]));
    let state: Value = serde_json::from_str(&fs::read_to_string(home.state()).unwrap()).unwrap();
    assert_eq!(state["failures"]["alpha"]["count"], 3, "{state}");
    stop.send(()).unwrap();
}

#[test]
fn a_unit_follows_each_newer_observation_it_could_not_probe() {
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
    ]);
    let sweep = |home: &Home| {
        sweep_with(
            home,
            &gateway,
            "probe-sweep-state.json",
            &["--models", "alpha"],
        )
    };
    sweep(&home);
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(summary(&output)["dead"], json!([]));
    age_ledger(&home, 7);
    sweep(&home);
    // The routine unit adopts the sweep's second 404 as well.
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    let report = summary(&output);
    assert_eq!(check(&report, "chat:alpha")["skipped"], "daily_cap");
    assert_eq!(report["dead"], json!(["alpha"]));
    assert_eq!(gateway.chat_models(), ["alpha", "alpha"]);
    stop.send(()).unwrap();
}

#[test]
fn a_stale_streak_on_a_lane_buyers_use_is_not_reported_dead() {
    let home = Home::new();
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"delta": {"count": 2, "status": 404}}}).to_string(),
    )
    .unwrap();
    write_request_log(&home, &[routed("delta", now_ms() - 60_000)]);
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    // This run never visits delta, but buyers just proved it serves.
    let output = budgeted(&home, &gateway, &["--models", "alpha"]);
    assert_eq!(summary(&output)["dead"], json!([]));
    stop.send(()).unwrap();
}

#[test]
fn a_recovery_another_unit_saw_clears_a_lane_the_sweep_skips_as_billed() {
    let home = Home::new();
    // The sweep holds an old streak for delta, which has since become billed;
    // the routine unit has just seen it serve again.
    fs::write(
        home.0.join("probe-sweep-state.json"),
        json!({"next": 0, "failures": {"delta": {"count": 2, "status": 404}}}).to_string(),
    )
    .unwrap();
    seed_budget(
        &home,
        json!({"delta": {"observed_ms": now_ms() - 60_000, "not_found": 0}}),
    );
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"alpha","billing":"free"},
            {"id":"delta","billing":"billed"}
        ]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog, ok_chat()]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &["--sweep"]);
    assert_eq!(check(&summary(&output), "chat:delta")["skipped"], "billed");
    assert_eq!(gateway.chat_models(), ["alpha"]);
    assert_eq!(dead_file(&home), json!([]));
    stop.send(()).unwrap();
}

#[test]
fn old_404s_of_a_name_that_became_an_alias_never_prune_it() {
    let home = Home::new();
    // delta was its own route and collected 404s; it is now an alias of the
    // healthy alpha, and buyers use it.
    seed_budget(
        &home,
        json!({"delta": {"observed_ms": now_ms() - 60_000, "not_found": 2}}),
    );
    fs::write(
        home.0.join("probe-sweep-state.json"),
        json!({"next": 0, "failures": {"delta": {"count": 2, "status": 404}}}).to_string(),
    )
    .unwrap();
    write_request_log(&home, &[routed("delta", now_ms() - 30_000)]);
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"alpha","billing":"free","root":"alpha"},
            {"id":"delta","billing":"free","root":"alpha"}
        ]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &["--sweep"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(gateway.chat_models().is_empty());
    assert_eq!(dead_file(&home), json!([]));
    stop.send(()).unwrap();
}

// --- WO-LLMUX2-DEAD-FREE-PROBE-COVERAGE-20261225: evidence floor for a dead
// free lane that no longer appears in the catalog (PR #398 design 5.1 D8) ---

#[test]
fn a_free_lane_hidden_from_the_catalog_is_still_swept_from_the_learned_targets() {
    // A lane that a 404 park (or PR #398's quarantine) hid from the free-only
    // catalog still has to be probed: otherwise its 404s never accumulate, the
    // prune never sees it, and the buyer catalog keeps a dead id forever. The
    // name was learned while it was still advertised, so --targets-file must
    // keep it in the evidence set even though this catalog omits it.
    let home = Home::new();
    let targets = home.0.join("probe-targets.json");
    fs::write(&targets, json!({"targets": ["omega"]}).to_string()).unwrap();
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[{"id":"alpha","object":"model","billing":"billed"}]}),
    );
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        catalog,
        Reply::json(
            404,
            json!({"error":{"type":"not_found_error","message":"model does not exist"}}),
        ),
    ]);
    let output = listen_flag(
        &home,
        &gateway,
        &["--sweep", "--targets-file", &targets.to_string_lossy()],
    );
    assert_eq!(gateway.chat_models(), ["omega"], "{:?}", summary(&output));
    assert_eq!(check(&summary(&output), "chat:omega")["status"], json!(404));
    stop.send(()).unwrap();
}

#[test]
fn a_gateway_unknown_model_404_is_not_dead_evidence() {
    // The gateway's own "Unknown model" 404 says the name is no longer
    // declared; it is not the provider saying "this model is not here".
    // Counting it would prune a lane that only left the catalog or config.
    let home = Home::new();
    let unknown = || {
        Reply::json(
            404,
            json!({"error":{"message":"Unknown model","type":"invalid_request_error","param":null,"code":"model_not_found"}}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        unknown(),
        Reply::text(200, "ok"),
        models_reply(),
        unknown(),
    ]);
    for _ in 0..2 {
        let output = listen_flag(&home, &gateway, &["--models", "alpha", "--dead-after", "1"]);
        assert_eq!(
            summary(&output)["dead"],
            json!([]),
            "{:?}",
            summary(&output)
        );
    }
    stop.send(()).unwrap();
}

#[test]
fn a_sweep_probes_no_more_lanes_than_the_run_cap() {
    // Widening the evidence set must not widen the provider spend: one run
    // makes at most --sweep-max inference calls and reports the rest as
    // `over_cap` instead of quietly probing every free lane.
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    let output = listen_flag(&home, &gateway, &["--sweep", "--sweep-max", "1"]);
    assert_eq!(gateway.chat_models(), ["alpha"], "{:?}", summary(&output));
    let over_cap = summary(&output)["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["skipped"] == "over_cap")
        .count();
    assert_eq!(over_cap, 2, "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn a_pending_404_is_probed_even_when_a_buyer_was_served_recently() {
    // A buyer served by a healthy sibling leg proves the model answers, not
    // that the leg a 404 parked (or a quarantine hid) came back. Skipping the
    // probe on that buyer traffic leaves the unresolved leg without the only
    // evidence that can reach it: its own attempt.
    let home = Home::new();
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {"count": 1, "status": 404}}}).to_string(),
    )
    .unwrap();
    write_request_log(&home, &[routed("alpha", now_ms() - 5 * 60_000)]);
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), ok_chat()]);
    let output = budgeted(&home, &gateway, &["--models", "alpha", "--daily-cap", "0"]);
    assert_eq!(gateway.chat_models(), ["alpha"], "{:?}", summary(&output));
    assert_eq!(check(&summary(&output), "chat:alpha")["status"], json!(200));
    stop.send(()).unwrap();
}

#[test]
fn a_buyer_success_between_two_404s_blocks_death() {
    // Two 404s far enough apart confirm death only when nobody was served in
    // between. The buyer at -3h sits outside the short recent-success skip
    // window (60 minutes) but inside the window the 404s opened, so the
    // confirmation lookup must read from the first 404, not from the skip
    // window: pruning a lane that answered is worse than keeping a dead id.
    let home = Home::new();
    let now = now_ms();
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {
            "count": 1, "status": 404,
            "first_ms": now - 7 * HOUR_MS,
            "last_ms": now - 7 * HOUR_MS
        }}})
        .to_string(),
    )
    .unwrap();
    write_request_log(&home, &[routed("alpha", now - 3 * HOUR_MS)]);
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), models_reply(), not_found()]);
    let output = budgeted(
        &home,
        &gateway,
        &[
            "--models",
            "alpha",
            "--daily-cap",
            "0",
            "--dead-after",
            "2",
            "--dead-min-gap-hours",
            "6",
        ],
    );
    assert_eq!(
        summary(&output)["dead"],
        json!([]),
        "{:?}",
        summary(&output)
    );
    stop.send(()).unwrap();
}

#[test]
fn a_confirmed_dead_lane_survives_a_gateway_local_404_after_prune() {
    // Two provider 404s earn the exclusion. Prune then takes the name out of
    // the declaration, so the next probe receives the gateway's own
    // "Unknown model" answer: not death evidence, but it must not erase an
    // exclusion that already exists either, or the snapshot import puts the
    // dead model back and the lane oscillates prune/import forever.
    let home = Home::new();
    let pruned = || {
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"beta","object":"model","billing":"free"},
                {"id":"gamma","object":"model","billing":"free"}
            ]}),
        )
    };
    let unknown = || {
        Reply::json(
            404,
            json!({"error":{"message":"Unknown model","type":"invalid_request_error","param":null,"code":"model_not_found"}}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        pruned(),
        unknown(),
    ]);
    let args = ["--models", "alpha", "--daily-cap", "0", "--dead-after", "2"];
    sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    assert_eq!(dead_file(&home), json!(["alpha"]));
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    assert_eq!(dead_file(&home), json!(["alpha"]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn a_sweep_rotates_targets_beyond_the_run_cap_across_weekly_runs() {
    // Six free lanes, a cap of two, and the sweep runs once a week: the lane
    // budget frees between runs, so nothing but progress kept between runs can
    // stop the first two names from taking every cap. Without it the tail of
    // the target set is never probed at all.
    let home = Home::new();
    let catalog = || {
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"alpha","object":"model","billing":"free"},
                {"id":"beta","object":"model","billing":"free"},
                {"id":"gamma","object":"model","billing":"free"},
                {"id":"delta","object":"model","billing":"free"},
                {"id":"epsilon","object":"model","billing":"free"},
                {"id":"zeta","object":"model","billing":"free"}
            ]}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
        ok_chat(),
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
        ok_chat(),
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
        ok_chat(),
    ]);
    let args = ["--sweep", "--sweep-max", "2"];
    for _ in 0..2 {
        sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
        age_ledger(&home, 7 * 24);
    }
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    assert_eq!(output.status.code(), Some(0), "{:?}", summary(&output));
    let mut probed = gateway.chat_models();
    probed.sort_unstable();
    probed.dedup();
    assert_eq!(
        probed,
        ["alpha", "beta", "delta", "epsilon", "gamma", "zeta"]
    );
    stop.send(()).unwrap();
}

#[test]
fn a_buyer_serve_between_two_404s_restarts_the_window() {
    // Monday's 404 opened a streak and a buyer was served on Tuesday. The
    // Wednesday and Thursday answers are 404 again with nobody served in
    // between, but the Tuesday serve still sits after Monday's first_ms and
    // blocks the pair forever: a lane that answered once and then went away
    // for two clean probes is never pruned. The serve describes the route
    // before those 404s, not after, so the window restarts at Wednesday's.
    let home = Home::new();
    fs::write(
        home.state(),
        json!({"next": 0, "failures": {"alpha": {
            "count": 1, "status": 404,
            "first_ms": now_ms() - 48 * HOUR_MS,
            "last_ms": now_ms() - 48 * HOUR_MS
        }}})
        .to_string(),
    )
    .unwrap();
    write_request_log(&home, &[routed("alpha", now_ms() - 24 * HOUR_MS)]);
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
    ]);
    let args = ["--models", "alpha", "--daily-cap", "0"];
    budgeted(&home, &gateway, &args);
    let output = budgeted(&home, &gateway, &args);
    assert_eq!(
        summary(&output)["dead"],
        json!(["alpha"]),
        "{:?}",
        summary(&output)
    );
    stop.send(()).unwrap();
}

#[test]
fn a_local_answer_without_a_provider_serve_keeps_the_exclusion() {
    // `not_found: 0` on the ledger is not a serve: the gateway's own
    // "Unknown model", a 429 and a 500 all publish it too. Only a time a
    // provider actually answered may lift a confirmation, or prune would
    // revive a dead lane on the strength of the gateway's own answer.
    let home = Home::new();
    fs::write(
        home.0.join("probe-sweep-state.json"),
        json!({"next": 0, "confirmed": {"alpha": now_ms() - 3 * HOUR_MS}}).to_string(),
    )
    .unwrap();
    seed_budget(
        &home,
        json!({"alpha": {
            "observed_ms": now_ms() - 60_000,
            "not_found": 0,
            "probes": [[now_ms() - 60_000, now_ms() - 60_000]]
        }}),
    );
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[{"id":"alpha","billing":"free"}]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &["--sweep"]);
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "daily_cap"
    );
    assert_eq!(dead_file(&home), json!(["alpha"]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn a_provider_serve_after_confirmation_lifts_the_exclusion() {
    // The sweep confirmed alpha dead on Monday. Tuesday's run probed it and
    // the provider answered, so the shared ledger records the time; but
    // Wednesday's run is spaced out and never probes alpha. Keeping the
    // confirmation would prune a lane that answered after we wrote it off,
    // so the shared serve lifts it before the gates run.
    let home = Home::new();
    fs::write(
        home.0.join("probe-sweep-state.json"),
        json!({"next": 0, "confirmed": {"alpha": now_ms() - 3 * HOUR_MS}}).to_string(),
    )
    .unwrap();
    seed_budget(
        &home,
        json!({"alpha": {
            "observed_ms": now_ms() - 60_000,
            "not_found": 0,
            "served_ms": now_ms() - 60_000,
            "probes": [[now_ms() - 60_000, now_ms() - 60_000]]
        }}),
    );
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[{"id":"alpha","billing":"free"}]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &["--sweep"]);
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "daily_cap"
    );
    assert_eq!(dead_file(&home), json!([]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn buyer_traffic_does_not_starve_a_capped_sweep_tail() {
    // Four free lanes and a cap of two. The first run probes alpha and beta
    // and turns away at gamma; a buyer then serves gamma, which moves it to
    // the back of the coldest-first order. Resuming at that lane spends the
    // next cap on alpha and beta, which already had a turn, so zeta -- the
    // one lane no run has probed -- is never reached. A capped run must
    // spend its cap on lanes that never had a turn, whatever buyer traffic
    // did to the order meanwhile.
    let home = Home::new();
    let catalog = || {
        Reply::json(
            200,
            json!({"object":"list","data":[
                {"id":"alpha","object":"model","billing":"free"},
                {"id":"beta","object":"model","billing":"free"},
                {"id":"gamma","object":"model","billing":"free"},
                {"id":"zeta","object":"model","billing":"free"}
            ]}),
        )
    };
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
        ok_chat(),
        Reply::text(200, "ok"),
        catalog(),
        ok_chat(),
        ok_chat(),
    ]);
    let args = ["--sweep", "--sweep-max", "2", "--daily-cap", "0"];
    sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    let first: Vec<String> = gateway.chat_models();
    // The lane the first run turned away answers a buyer between the runs.
    age_ledger(&home, 1);
    write_request_log(&home, &[routed("gamma", now_ms() - 60_000)]);
    let output = sweep_with(&home, &gateway, "probe-sweep-state.json", &args);
    assert_eq!(output.status.code(), Some(0), "{:?}", summary(&output));
    let second: Vec<String> = gateway.chat_models()[first.len()..].to_vec();
    // gamma is proven alive by its buyer, but zeta still needs a turn: the
    // cap may skip a lane a buyer just served, never one nobody probed.
    assert!(
        second.iter().any(|name| name == "zeta"),
        "second run probed {second:?} after {first:?}"
    );
    stop.send(()).unwrap();
}

/// Moves a state file's 404 window `hours` into the past, as if those answers
/// had arrived that long ago; the count stays as it is.
fn age_window(state: &std::path::Path, hours: u64) {
    let mut value: Value = serde_json::from_str(&fs::read_to_string(state).unwrap()).unwrap();
    for failure in value["failures"]
        .as_object_mut()
        .into_iter()
        .flat_map(|failures| failures.values_mut())
    {
        for key in ["first_ms", "last_ms"] {
            if let Some(at) = failure[key].as_u64() {
                failure[key] = json!(at.saturating_sub(hours * HOUR_MS));
            }
        }
    }
    fs::write(state, value.to_string()).unwrap();
}

/// Moves a recorded provider answer `hours` into the past; the probe windows
/// and the streak stay as they are.
fn age_served(home: &Home, hours: u64) {
    let mut lanes = read_ledger(home);
    for lane in lanes.as_object_mut().unwrap().values_mut() {
        if let Some(at) = lane["served_ms"].as_u64() {
            lane["served_ms"] = json!(at.saturating_sub(hours * HOUR_MS));
        }
    }
    fs::write(ledger(home), lanes.to_string()).unwrap();
}

#[test]
fn the_shared_streak_publishes_the_window_it_confirmed() {
    // A sibling unit only sees the ledger, so the consecutive-404 count has to
    // travel with the window it spans: a count alone cannot prove
    // --dead-min-gap-hours to a unit that skipped the lane for spacing.
    let home = Home::new();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
    ]);
    let routine = ["--models", "alpha", "--daily-cap", "0"];
    budgeted(&home, &gateway, &routine);
    age_window(&home.state(), 7);
    budgeted(&home, &gateway, &routine);
    let lanes = read_ledger(&home);
    let lane = &lanes["alpha"];
    let (first, last) = (lane["first_ms"].as_u64(), lane["last_ms"].as_u64());
    assert_eq!(lane["not_found"], json!(2), "{lanes}");
    assert!(
        first
            .zip(last)
            .is_some_and(|(first, last)| last.saturating_sub(first) >= 6 * HOUR_MS),
        "{lanes}"
    );
    stop.send(()).unwrap();
}

#[test]
fn a_budget_skipped_sweep_keeps_a_newer_pair_it_never_probed() {
    // Monday the sweep confirmed alpha dead. Tuesday the routine unit saw the
    // provider answer, so the ledger records served_ms; then two more
    // provider 404s seven hours apart re-earned the exclusion. Wednesday the
    // sweep is spaced out, so it sends nothing and only reads the ledger:
    // folding the streak's count without its window would lift the
    // confirmation and drop alpha from the dead list, even though the newer
    // pair meets the sweep's own six-hour rule.
    let home = Home::new();
    fs::write(
        home.0.join("probe-sweep-state.json"),
        json!({"confirmed": {"alpha": now_ms() - 24 * HOUR_MS}}).to_string(),
    )
    .unwrap();
    let (gateway, stop) = Gateway::start(vec![
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        not_found(),
        Reply::text(200, "ok"),
        models_reply(),
        ok_chat(),
        ok_chat(),
    ]);
    let routine = ["--models", "alpha", "--daily-cap", "0"];
    budgeted(&home, &gateway, &routine);
    // The recording point, not a hand-seeded ledger: the time a sibling unit
    // later reads is the one this run wrote.
    let lanes = read_ledger(&home);
    assert!(lanes["alpha"]["served_ms"].as_u64().is_some(), "{lanes}");
    age_served(&home, 8);
    budgeted(&home, &gateway, &routine);
    age_window(&home.state(), 7);
    budgeted(&home, &gateway, &routine);
    let output = sweep_with(
        &home,
        &gateway,
        "probe-sweep-state.json",
        &["--sweep", "--dead-min-gap-hours", "6"],
    );
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "daily_cap",
        "{:?}",
        summary(&output)
    );
    assert_eq!(dead_file(&home), json!(["alpha"]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn an_old_ledger_entry_without_a_window_never_confirms_a_lane() {
    // Ledgers written before the window travelled with the count still fold
    // in. With no timestamps they cannot prove the gap, so the lane stays off
    // the dead list instead of being pruned on a count alone.
    let home = Home::new();
    seed_budget(
        &home,
        json!({"alpha": {
            "observed_ms": now_ms() - 60_000,
            "not_found": 2,
            "probes": [[now_ms() - 60_000, now_ms() - 60_000]]
        }}),
    );
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[{"id":"alpha","billing":"free"}]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog]);
    let output = sweep_with(
        &home,
        &gateway,
        "probe-sweep-state.json",
        &["--sweep", "--dead-min-gap-hours", "6"],
    );
    assert_eq!(
        check(&summary(&output), "chat:alpha")["skipped"],
        "daily_cap"
    );
    assert_eq!(dead_file(&home), json!([]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}

#[test]
fn a_billed_lane_the_sweep_skips_is_not_confirmed_from_the_shared_ledger() {
    // The free-only sweep never sends a paid lane, so a streak another unit
    // left in the shared ledger is its only sight of it. That streak may
    // confirm a free lane the sweep skipped for spacing; it must never
    // confirm a paid one: those 404s were the other unit's calls, and the
    // sweep has none of its own to keep the claim in date. A prune driven by
    // them removes a paid model from a catalog nobody here can probe back.
    let home = Home::new();
    let (first, last) = (now_ms() - 8 * HOUR_MS, now_ms() - HOUR_MS);
    seed_budget(
        &home,
        json!({"delta": {
            "observed_ms": last,
            "not_found": 2,
            "first_ms": first,
            "last_ms": last,
            "probes": [[first, first], [last, last]]
        }}),
    );
    let catalog = Reply::json(
        200,
        json!({"object":"list","data":[
            {"id":"alpha","object":"model","billing":"free"},
            {"id":"delta","object":"model","billing":"billed"}
        ]}),
    );
    let (gateway, stop) = Gateway::start(vec![Reply::text(200, "ok"), catalog, ok_chat()]);
    let output = sweep_with(
        &home,
        &gateway,
        "probe-sweep-state.json",
        &["--sweep", "--dead-min-gap-hours", "6"],
    );
    assert_eq!(check(&summary(&output), "chat:delta")["skipped"], "billed");
    assert_eq!(dead_file(&home), json!([]), "{:?}", summary(&output));
    stop.send(()).unwrap();
}
