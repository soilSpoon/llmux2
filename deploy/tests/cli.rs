use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llmux2-ops-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn run(&self, guard: bool, args: &[&str]) -> Output {
        Command::new(if guard {
            env!("CARGO_BIN_EXE_llmux2-guard")
        } else {
            env!("CARGO_BIN_EXE_llmux2-deploy")
        })
        .args(args)
        .env("HOME", &self.0)
        .env("PATH", &self.0)
        .output()
        .unwrap()
    }
    fn systemctl(&self, text: &str) {
        executable(&self.0.join("systemctl"), text);
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

const CHAT_OK: (u16, &str) = (200, r#"{"choices":[{"message":{"content":"ok"}}]}"#);
const WORKERS_ONE_TOKEN: &str = r#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"prompt_tokens":70,"completion_tokens":1,"total_tokens":71}}"#;
type ModelReply = (&'static str, (u16, &'static str));

fn serve_handoff_probe(
    stream: &mut TcpStream,
    legacy: bool,
    models: &[ModelReply],
    expected_key: &str,
    billing: &str,
    billed_probe: bool,
) -> Option<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut request = BufReader::new(&mut *stream);
    let mut line = String::new();
    if request.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    let mut pid = None;
    let mut key = false;
    let mut free_only = false;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if request.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
            break;
        }
        let (name, value) = header.trim_end().split_once(": ").unwrap();
        match name.to_ascii_lowercase().as_str() {
            "x-llmux-health-pid" => pid = Some(value.to_owned()),
            "authorization" => key = value.strip_prefix("Bearer ") == Some(expected_key),
            "x-llmux-free-only" => free_only = value == "true",
            "content-length" => length = value.parse().unwrap(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    request.read_exact(&mut body).unwrap();
    let path = line.split_whitespace().nth(1).unwrap();
    let mut chat = None;
    let (status, body) = match path {
        "/healthz" => (200, "ok".to_owned()),
        "/v1/models" => {
            assert!(key);
            let entries: Vec<_> = models
                .iter()
                .filter(|_| !free_only || billing == "free")
                .map(|(id, _)| serde_json::json!({"id": id, "billing": billing}))
                .collect();
            (200, serde_json::json!({"data": entries}).to_string())
        }
        "/v1/chat/completions" => {
            assert!(key);
            assert_eq!(free_only, !billed_probe);
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let model = body["model"].as_str().unwrap();
            if model.starts_with("workers-probe-") {
                assert_eq!(body["max_tokens"], 1);
                assert_eq!(body["stream"], false);
                assert_eq!(body["messages"][0]["content"], "Hi");
            }
            let (_, (status, reply)) = models.iter().find(|(id, _)| *id == model).unwrap();
            chat = Some(model.to_owned());
            (*status, (*reply).to_owned())
        }
        _ => panic!("unexpected request path"),
    };
    write!(
        stream,
        "HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\n",
        body.len()
    )
    .unwrap();
    if !legacy && path == "/healthz" {
        if let Some(pid) = pid {
            write!(stream, "X-LLMux-Health-Pid: {pid}\r\n").unwrap();
        }
    }
    write!(stream, "\r\n{body}").unwrap();
    chat
}

fn handoff_probe_case(legacy: bool, models: Vec<ModelReply>) -> (Output, String, Vec<String>) {
    handoff_probe_case_options(legacy, models, false, "free", "", &[])
}

fn handoff_probe_case_options(
    legacy: bool,
    models: Vec<ModelReply>,
    use_candidate_key: bool,
    billing: &'static str,
    config_extra: &str,
    options: &[&str],
) -> (Output, String, Vec<String>) {
    handoff_probe_fixture(
        legacy,
        models,
        use_candidate_key,
        billing,
        config_extra,
        options,
        &[],
    )
}

fn handoff_probe_fixture(
    legacy: bool,
    models: Vec<ModelReply>,
    use_candidate_key: bool,
    billing: &'static str,
    config_extra: &str,
    options: &[&str],
    routes: &[(&str, &str, Option<&str>)],
) -> (Output, String, Vec<String>) {
    handoff_probe_fixture_with_log(
        legacy,
        models,
        use_candidate_key,
        billing,
        config_extra,
        options,
        routes,
        None,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
fn handoff_probe_fixture_with_log(
    legacy: bool,
    models: Vec<ModelReply>,
    use_candidate_key: bool,
    billing: &'static str,
    config_extra: &str,
    options: &[&str],
    routes: &[(&str, &str, Option<&str>)],
    request_log: Option<&str>,
    live_extra: &str,
) -> (Output, String, Vec<String>) {
    let home = Home::new();
    let root = home.0.join("llmux2");
    fs::create_dir_all(root.join("bin")).unwrap();
    let (key_file, key) = if use_candidate_key {
        ("other.key", "synthetic-candidate-key")
    } else {
        ("client.key", "synthetic-test-key")
    };
    let mut toml = format!("[server]\nclient_keys = ['file:{key_file}', 'file:restricted.key']\n");
    if let Some(log) = request_log {
        toml.push_str("request_log = 'requests.jsonl'\n");
        fs::write(root.join("requests.jsonl"), log).unwrap();
    }
    fs::write(root.join(key_file), format!("{key}\n")).unwrap();
    fs::write(root.join("key-copy"), format!("{key}\r\n")).unwrap();
    fs::write(root.join("restricted.key"), "synthetic-restricted-key\n").unwrap();
    for (model, _) in &models {
        let route = routes.iter().find(|(id, _, _)| id == model);
        let upstream = route.map_or_else(
            || format!("https://{model}.example.invalid/v1"),
            |(_, url, _)| (*url).into(),
        );
        toml.push_str(&format!("[[models]]\nname = '{model}'\n"));
        if let Some((_, _, Some(reference))) = route {
            toml.push_str(&format!("allowed_keys = ['{reference}']\n"));
        }
        let auth = if model.starts_with("workers-probe-") {
            "credential = 'workers'"
        } else {
            "auth = 'none'\nprovider = 'openai_compat'"
        };
        toml.push_str(&format!(
            "[[models.deployments]]\nid = '{model}-leg'\n\
             {auth}\nbase_url = '{upstream}'\n\
             upstream_model = '{model}'\nbilling = '{billing}'\n",
        ));
    }
    toml.push_str(config_extra);
    fs::write(root.join("llmux.toml"), &toml).unwrap();
    fs::write(root.join("llmux-a.toml"), toml + live_extra).unwrap();
    if !live_extra.is_empty() {
        // A model only the live slot carries is exactly what the sweep leaves
        // in dead-models.json. The inventory guard reads that file as the
        // evidence for the removal, so it carries the run the sweep recorded.
        fs::write(
            root.join("dead-models.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "run_id": "probe-test",
                "observed_at_unix": 1_700_000_000u64,
                "models": live_only_model_names(live_extra),
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    executable(
        &root.join("bin/llmux-server"),
        &format!("#!/bin/sh\necho {address}\n"),
    );
    home.systemctl(&format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/commands\"\ncase \"$2:$3\" in\nis-active:llmux2@a.service) echo active;;\nis-active:*) echo inactive; exit 3;;\nshow:*) printf 'ActiveState=active\\nNRestarts=0\\nMainPID={}\\n';;\nesac\n",
        std::process::id()
    ));
    fs::write(home.0.join("commands"), "").unwrap();
    let billed_probe = options.contains(&"--probe-billed-model");
    let worker = thread::spawn(move || {
        let mut chats = Vec::new();
        // An empty connection wakes accept after the helper exits.
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut marker = [0];
            if stream.peek(&mut marker).unwrap() == 0 {
                break;
            }
            chats.extend(serve_handoff_probe(
                &mut stream,
                legacy,
                &models,
                key,
                billing,
                billed_probe,
            ));
        }
        chats
    });
    let mut args = vec!["deploy"];
    args.extend_from_slice(options);
    let output = home.run(false, &args);
    drop(TcpStream::connect(address).unwrap());
    let chats = worker.join().unwrap();
    (
        output,
        fs::read_to_string(home.0.join("commands")).unwrap(),
        chats,
    )
}

#[test]
fn handoff_probe_rejects_a_healthy_candidate_whose_chat_returns_502() {
    // No second model is available, so a 502 must leave the old slot serving.
    let (output, calls, chats) = handoff_probe_case(false, vec![("probe", (502, "{}"))]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 502"));
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@b.service"));
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_tries_another_independent_free_upstream_after_502() {
    let (output, calls, chats) = handoff_probe_fixture(
        false,
        vec![
            ("probe", (502, "{}")),
            ("same-host", CHAT_OK),
            ("second", CHAT_OK),
        ],
        false,
        "free",
        "",
        &[],
        &[
            ("probe", "https://SHARED.example.invalid/v1", None),
            ("same-host", "https://shared.example.invalid/other", None),
        ],
    );
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert_eq!(chats, ["probe", "second"]);
    assert!(log
        .lines()
        .any(|l| l.contains("probe") && l.contains("HTTP 502")));
    assert!(log
        .lines()
        .any(|l| l.contains("second") && l.contains("HTTP 200")));
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_aborts_after_three_failed_free_chats() {
    let (output, calls, chats) = handoff_probe_case(
        false,
        vec![
            ("probe", (502, "secret-upstream-test-message")),
            ("second", (503, "{}")),
            ("third", (200, r#"{"choices":[{}]}"#)),
            ("fourth", CHAT_OK),
        ],
    );
    let log = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(chats, ["probe", "second", "third"]);
    assert!(log.contains("HTTP 502") && log.contains("HTTP 503") && log.contains("no completion"));
    assert!(!log.contains("secret-upstream-test-message"));
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_does_not_reserve_attempts_or_hosts_for_restricted_models() {
    let denied = (403, r#"{"error":{"code":"model_not_allowed"}}"#);
    let (output, calls, chats) = handoff_probe_fixture(
        false,
        vec![
            ("restricted", denied),
            ("restricted-two", denied),
            ("restricted-three", denied),
            ("probe", CHAT_OK),
        ],
        true,
        "free",
        "",
        &[],
        &[
            (
                "restricted",
                "https://shared.example.invalid/v1",
                Some("file:restricted.key"),
            ),
            (
                "restricted-two",
                "https://other.example.invalid/v1",
                Some("file:restricted.key"),
            ),
            (
                "restricted-three",
                "https://third.example.invalid/v1",
                Some("file:restricted.key"),
            ),
            (
                "probe",
                "https://shared.example.invalid/v1",
                Some("file:key-copy"),
            ),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_skips_workers_ai_even_when_a_model_has_another_free_leg() {
    let workers = "https://API.CLOUDFLARE.COM./client/v4/accounts/fake/ai/v1";
    let mixed_leg = format!(
        "[[models.deployments]]\nid = 'mixed-workers'\nauth = 'none'\nprovider = 'openai_compat'\n\
         base_url = '{workers}'\nupstream_model = 'mixed'\nbilling = 'free'\n"
    );
    let (output, calls, chats) = handoff_probe_fixture(
        false,
        vec![
            ("workers", (502, "{}")),
            ("safe", CHAT_OK),
            ("mixed", CHAT_OK),
        ],
        false,
        "free",
        &mixed_leg,
        &[
            "--probe-free-model",
            "workers",
            "--probe-free-model",
            "mixed",
            "--probe-free-model",
            "safe",
        ],
        &[("workers", workers, None)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["safe"]);
    assert!(calls.contains("stop llmux2@a.service"));

    let (output, _, chats) = handoff_probe_fixture(
        false,
        vec![("workers", CHAT_OK), ("safe", CHAT_OK)],
        false,
        "free",
        "",
        &[],
        &[("workers", workers, None)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["safe"]);
}

fn handoff_workers_probe(
    first: (u16, &'static str),
    log: Option<&str>,
) -> (Output, String, Vec<String>) {
    handoff_workers_probe_with_live_extra(first, log, "")
}

fn handoff_workers_probe_with_live_extra(
    first: (u16, &'static str),
    log: Option<&str>,
    live_extra: &str,
) -> (Output, String, Vec<String>) {
    const MODELS: [&str; 4] = [
        "workers-probe-one",
        "workers-probe-two",
        "workers-probe-three",
        "workers-probe-four",
    ];
    const URL: &str = "https://api.cloudflare.com/client/v4/accounts/synthetic/ai/v1";
    let mut models = MODELS.map(|model| (model, CHAT_OK));
    models[0].1 = first;
    handoff_probe_fixture_with_log(
        false,
        models.to_vec(),
        false,
        "free",
        "\n[[credentials]]\nid = 'workers'\nkind = 'api_key'\nprovider = 'openai_compat'\nkey = 'synthetic'\n\
         [credentials.quota]\nfixed = [{ unit = 'tokens', max = 6500, span_secs = 86400, anchor = '1970-01-01T00:00:00Z' }]\n",
        &[],
        &MODELS.map(|model| (model, URL, None)),
        log,
        live_extra,
    )
}

/// The model names a live-only config fragment declares, read the same way
/// the sweep names them in dead-models.json.
fn live_only_model_names(fragment: &str) -> Vec<String> {
    fragment
        .split("[[models]]")
        .skip(1)
        .filter_map(|block| {
            block.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("name = '")
                    .and_then(|rest| rest.rfind('\'').map(|end| rest[..end].to_owned()))
            })
        })
        .collect()
}

fn workers_usage(day_offset: u64, deployment: &str, tokens: Option<u64>) -> String {
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    serde_json::json!({
        "ts_ms": now - day_offset * 86_400_000,
        "outcome": "routed",
        "deployment": deployment,
        "legs": [{"deployment": deployment, "outcome": "routed"}],
        "usage": tokens.map(|input_tokens| serde_json::json!({"input_tokens": input_tokens})),
    })
    .to_string()
        + "\n"
}

#[test]
fn handoff_probe_uses_one_tiny_workers_request_with_headroom() {
    let log = workers_usage(1, "workers-probe-one-leg", Some(6500))
        + &workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe(CHAT_OK, Some(&log));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_accepts_workers_one_token_without_visible_content() {
    let whitespace = r#"{"choices":[{"message":{"content":" \n"},"finish_reason":"stop"}],"usage":{"completion_tokens":1}}"#;
    for reply in [WORKERS_ONE_TOKEN, whitespace] {
        assert_workers_probe_accepts(reply);
    }
}

fn assert_workers_probe_accepts(reply: &'static str) {
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe((200, reply), Some(&log));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_accepts_workers_output_tokens_without_finish_reason() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"content":""}}],"usage":{"input_tokens":70,"output_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_accepts_workers_null_finish_reason() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"content":" "},"finish_reason":null}],"usage":{"completion_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_accepts_workers_null_content() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"content":null},"finish_reason":"length"}],"usage":{"completion_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_accepts_workers_missing_content() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"role":"assistant"},"finish_reason":"stop"}],"usage":{"output_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_accepts_workers_reasoning_without_content() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"role":"assistant","reasoning_content":"one token"}}],"usage":{"output_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_accepts_workers_nonfailure_finish_reason() {
    assert_workers_probe_accepts(
        r#"{"choices":[{"message":{"content":""},"finish_reason":"eos"}],"usage":{"output_tokens":1}}"#,
    );
}

#[test]
fn handoff_probe_rejects_workers_empty_replies_without_successful_output() {
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    for reply in [
        "{",
        r#"{"choices":[],"usage":{"completion_tokens":1}}"#,
        r#"{"choices":[{"finish_reason":"length"}],"usage":{"completion_tokens":1}}"#,
        r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}]}"#,
        r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}],"usage":{"completion_tokens":0}}"#,
        r#"{"choices":[{"message":{"content":""}}],"usage":{"output_tokens":0}}"#,
        r#"{"choices":[{"message":{"content":""},"finish_reason":"error"}],"usage":{"completion_tokens":1}}"#,
        r#"{"choices":[{"message":{"content":""},"finish_reason":"content_filter"}],"usage":{"output_tokens":1}}"#,
        r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"content_filter"}],"usage":{"output_tokens":1}}"#,
        r#"{"choices":[{"message":{"content":""},"finish_reason":false}],"usage":{"output_tokens":1}}"#,
        r#"{"error":{"message":"failed"},"choices":[{"message":{"content":""},"finish_reason":"length"}],"usage":{"completion_tokens":1}}"#,
    ] {
        let (output, calls, chats) = handoff_workers_probe((200, reply), Some(&log));
        assert!(!output.status.success(), "{reply}");
        assert_eq!(chats, ["workers-probe-one"]);
        assert!(!calls.contains("stop llmux2@a.service"));
    }
}

#[test]
fn handoff_probe_rejects_workers_model_refusal() {
    let reply = r#"{"choices":[{"message":{"content":null,"refusal":"request refused"},"finish_reason":"stop"}],"usage":{"output_tokens":1}}"#;
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe((200, reply), Some(&log));
    assert!(!output.status.success());
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_rejects_workers_failed_finish_reason() {
    let reply = r#"{"choices":[{"message":{"content":null},"finish_reason":"failed"}],"usage":{"output_tokens":1}}"#;
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe((200, reply), Some(&log));
    assert!(!output.status.success());
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_logs_refusal_metadata_without_reply_text_or_credentials() {
    let reply = r#"{"choices":[{"message":{"content":"  ","reasoning":"private reasoning","reasoning_content":"never-print","refusal":"private refusal"},"finish_reason":"content_filter"},{"message":{"content":false},"finish_reason":"synthetic-test-key"}],"usage":{"prompt_tokens":70,"output_tokens":1,"synthetic-test-key":99}}"#;
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe((200, reply), Some(&log));
    assert!(!output.status.success());
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(!calls.contains("stop llmux2@a.service"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for hidden in [
        "never-print",
        "private reasoning",
        "private refusal",
        "synthetic-test-key",
    ] {
        assert!(!stderr.contains(hidden), "{stderr}");
    }
    let fields = stderr
        .lines()
        .find_map(|line| line.strip_prefix("llmux2: readiness chat refusal: "))
        .unwrap_or_else(|| panic!("{stderr}"));
    let fields: serde_json::Value = serde_json::from_str(fields).unwrap();
    assert_eq!(fields["status"], 200);
    assert_eq!(
        fields["usage"],
        serde_json::json!({"prompt_tokens":70,"output_tokens":1})
    );
    assert_eq!(fields["other_usage_keys"], 1);
    assert_eq!(fields["choices"][0]["finish_reason"], "content_filter");
    assert_eq!(fields["choices"][0]["content_type"], "string");
    assert_eq!(fields["choices"][0]["content_length"], 2);
    assert_eq!(
        fields["choices"][0]["message_fields"],
        serde_json::json!(["content", "reasoning", "reasoning_content", "refusal"])
    );
    assert_eq!(fields["choices"][0]["refusal_length"], 15);
    assert_eq!(fields["choices"][1]["finish_reason"], "other");
    assert_eq!(fields["choices"][1]["content_type"], "boolean");
}

#[test]
fn handoff_probe_skips_workers_when_siblings_share_nearly_spent_cap() {
    let log = workers_usage(0, "workers-probe-two-leg", Some(3000))
        + &workers_usage(0, "workers-probe-three-leg", Some(2851));
    let (output, calls, chats) = handoff_workers_probe(CHAT_OK, Some(&log));
    assert!(!output.status.success());
    assert!(chats.is_empty());
    assert!(!calls.contains("stop llmux2@a.service"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("daily token headroom"));
}

#[test]
fn handoff_probe_counts_workers_usage_from_removed_siblings() {
    let old_only = "
[[models]]
name = 'removed'
[[models.deployments]]
id = 'removed-workers-leg'
credential = 'workers'
base_url = 'https://api.cloudflare.com/client/v4/accounts/synthetic/ai/v1'
upstream_model = 'removed'
billing = 'free'
";
    let log = workers_usage(0, "removed-workers-leg", Some(5851));
    let (output, calls, chats) =
        handoff_workers_probe_with_live_extra(CHAT_OK, Some(&log), old_only);
    assert!(!output.status.success());
    assert!(chats.is_empty());
    assert!(!calls.contains("stop llmux2@a.service"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("daily token headroom"));
}

#[test]
fn handoff_probe_oversized_log_counts_workers_usage_at_the_reserve() {
    let mut log = oversized_workers_log_padding();
    let prefix_len = log.len();
    for (tokens, should_probe) in [(5850, true), (5851, false)] {
        log.truncate(prefix_len);
        log.push_str(&workers_usage(0, "workers-probe-two-leg", Some(tokens)));
        let (output, calls, chats) = handoff_workers_probe(CHAT_OK, Some(&log));
        if should_probe {
            assert_eq!(chats, ["workers-probe-one"], "{output:?}");
        } else {
            assert!(chats.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("daily token headroom"));
        }
        assert_eq!(output.status.success(), should_probe);
        assert_eq!(calls.contains("stop llmux2@a.service"), should_probe);
    }
}

fn oversized_workers_log_padding() -> String {
    let mut row = workers_usage(1, "workers-probe-one-leg", Some(6500));
    assert_eq!(row.pop(), Some('\n'));
    row.push_str(&" ".repeat(64 << 10));
    row.push('\n');
    row.repeat(540)
}

#[test]
fn handoff_probe_oversized_log_allows_workers_when_no_sibling_routed_today() {
    let log = oversized_workers_log_padding() + &workers_usage(0, "ordinary-leg", None);
    let (output, calls, chats) = handoff_workers_probe(CHAT_OK, Some(&log));
    assert_eq!(chats, ["workers-probe-one"], "{output:?}");
    assert!(output.status.success());
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_oversized_log_counts_late_stream_near_start() {
    let mut log = workers_usage(0, "ordinary-leg", None);
    log.push_str(&workers_usage(0, "workers-probe-two-leg", Some(5851)));
    log.push_str(&oversized_workers_log_padding());
    log.push_str(&workers_usage(1, "workers-probe-three-leg", Some(1)));
    let (output, calls, chats) = handoff_workers_probe(CHAT_OK, Some(&log));
    assert!(!output.status.success());
    assert!(chats.is_empty());
    assert!(!calls.contains("stop llmux2@a.service"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("daily token headroom"));
}

#[test]
fn handoff_probe_skips_workers_when_usage_is_unknown() {
    let incomplete = workers_usage(0, "workers-probe-four-leg", None);
    let unterminated = workers_usage(0, "workers-probe-four-leg", Some(1));
    for log in [
        None,
        Some(""),
        Some(incomplete.as_str()),
        Some(unterminated.trim_end()),
    ] {
        let (output, calls, chats) = handoff_workers_probe(CHAT_OK, log);
        assert!(!output.status.success());
        assert!(chats.is_empty());
        assert!(!calls.contains("stop llmux2@a.service"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("daily token usage unavailable"));
    }
}

#[test]
fn handoff_probe_does_not_retry_on_another_workers_leg() {
    let log = workers_usage(0, "workers-probe-two-leg", Some(50));
    let (output, calls, chats) = handoff_workers_probe((502, "{}"), Some(&log));
    assert!(!output.status.success());
    assert_eq!(chats, ["workers-probe-one"]);
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_uses_only_specified_free_models_in_order() {
    let (output, calls, chats) = handoff_probe_case_options(
        false,
        vec![
            ("unlisted", CHAT_OK),
            ("second", CHAT_OK),
            ("first", (502, "{}")),
        ],
        false,
        "free",
        "",
        &[
            "--probe-free-model",
            "first",
            "--probe-free-model",
            "second",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["first", "second"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_promotes_pre_pid_build_that_can_serve_chat() {
    let (output, calls, chats) = handoff_probe_case(true, vec![("probe", CHAT_OK)]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_rejects_200_without_a_chat_message() {
    let (output, calls, chats) =
        handoff_probe_case(false, vec![("probe", (200, r#"{"choices":[{}]}"#))]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no completion"));
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@b.service"));
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_keeps_requiring_visible_content_for_ordinary_free_routes() {
    let (output, calls, chats) =
        handoff_probe_case(false, vec![("probe", (200, WORKERS_ONE_TOKEN))]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no completion"));
    assert_eq!(chats, ["probe"]);
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_skips_models_not_allowed_for_its_key() {
    let denied = (403, r#"{"error":{"code":"model_not_allowed"}}"#);
    let (output, calls, chats) =
        handoff_probe_case(false, vec![("restricted", denied), ("probe", CHAT_OK)]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["restricted", "probe"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_uses_configured_key_when_default_file_is_missing() {
    let (output, calls, chats) =
        handoff_probe_case_options(false, vec![("probe", CHAT_OK)], true, "free", "", &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@a.service"));
}
#[test]
fn handoff_probe_accepts_a_billed_only_candidate_with_probe_opt_in() {
    let models = vec![("not-selected", CHAT_OK), ("probe", CHAT_OK)];
    let (output, calls, chats) =
        handoff_probe_case_options(false, models.clone(), false, "billed", "", &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        chats.is_empty(),
        "default probe must never call a billed model"
    );
    assert!(!calls.contains("stop llmux2@a.service"));

    let (output, calls, chats) = handoff_probe_case_options(
        false,
        models,
        false,
        "billed",
        "",
        &["--probe-billed-model", "probe"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(chats, ["probe"]);
    assert!(calls.contains("stop llmux2@a.service"));
}

#[test]
fn handoff_probe_refuses_a_billed_model_that_can_be_substituted() {
    let extra = "[[model_upgrades]]\nrequest = 'probe'\nsupply = 'substitute'\n";
    let (output, calls, chats) = handoff_probe_case_options(
        false,
        vec![("probe", CHAT_OK), ("substitute", CHAT_OK)],
        false,
        "billed",
        extra,
        &["--probe-billed-model", "probe"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("model upgrade"));
    assert!(chats.is_empty());
    assert!(!calls.contains("start llmux2@b.service"));
    assert!(!calls.contains("stop llmux2@a.service"));
}

#[test]
fn cli_help_and_argument_errors_do_not_touch_the_host() {
    let home = Home::new();
    for (guard, args) in [
        (false, vec!["--help"]),
        (false, vec!["deploy", "--help"]),
        (false, vec!["status", "-h"]),
        (true, vec!["-h"]),
    ] {
        let output = home.run(guard, &args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("usage:"));
    }
    for (guard, args, expected) in [
        (false, vec![], "required: command"),
        (false, vec!["other"], "invalid choice"),
        (false, vec!["deploy", "--binary"], "expected one argument"),
        (false, vec!["deploy", "--config"], "expected one argument"),
        (false, vec!["deploy", "--canary"], "expected one argument"),
        (false, vec!["deploy", "--canary=x"], "invalid value"),
        (false, vec!["deploy", "--canary=-1"], "invalid value"),
        (false, vec!["deploy", "--canary=nan"], "invalid value"),
        (false, vec!["deploy", "--canary=inf"], "invalid value"),
        (
            false,
            vec!["deploy", "--ack-billing-change", "--config=x:y"],
            "expected one argument",
        ),
        (false, vec!["deploy", "--other"], "unrecognized arguments"),
        // The operator-only bypass takes no value and is consumed on its own;
        // a value attached to it is not a recognized spelling.
        (
            false,
            vec!["deploy", "--allow-free-model-drop", "--other"],
            "unrecognized arguments: --other",
        ),
        (
            false,
            vec!["deploy", "--allow-free-model-drop=true"],
            "unrecognized arguments: --allow-free-model-drop=true",
        ),
        (false, vec!["status", "extra"], "unrecognized arguments"),
        (true, vec!["status"], "unrecognized arguments"),
    ] {
        let output = home.run(guard, &args);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
    assert!(!home.0.join("llmux2").exists());
}
#[test]
fn cli_status_treats_restarting_as_active_and_creates_private_root_and_lock() {
    let home = Home::new();
    home.systemctl("#!/bin/sh\n[ \"$1\" = --user ] && [ \"$2\" = is-active ] || exit 99\ncase \"$3\" in llmux2@a.service) echo activating;; llmux2@b.service) echo inactive;; *) exit 98;; esac\nexit 3\n");
    let output = home.run(false, &["status"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        serde_json::json!({"active":["a"],"healthy":false,"recorded":null})
    );
    assert!(text.contains("\n  \"active\": [\n    \"a\""));
    for (path, mode) in [("llmux2", 0o700), ("llmux2/deploy.lock", 0o600)] {
        assert_eq!(
            fs::metadata(home.0.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            mode
        );
    }
}
#[test]
fn cli_runtime_errors_have_prefix_and_exit_one() {
    for (script, expected) in [
        (
            "#!/bin/sh\necho denied >&2\nexit 4\n",
            "llmux2: systemctl is-active a failed: denied\n",
        ),
        (
            "#!/bin/sh\necho unexpected\nexit 3\n",
            "llmux2: unexpected unit state: unexpected\n",
        ),
    ] {
        let home = Home::new();
        home.systemctl(script);
        let output = home.run(false, &["status"]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
        assert!(output.stdout.is_empty());
    }
}
#[test]
fn cli_guard_without_a_record_is_silent() {
    let home = Home::new();
    home.systemctl("#!/bin/sh\necho inactive\nexit 3\n");
    let output = home.run(true, &[]);
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}
#[test]
fn cli_deploy_options_and_defaults_reach_the_checker_in_root() {
    let home = Home::new();
    let root = home.0.join("llmux2");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    let script = "#!/bin/sh\nprintf '%s|%s|%s' \"$PWD\" \"$1\" \"$2\" >&2\nexit 1\n";
    executable(&root.join("bin/llmux-server"), script);
    let output = home.run(false, &["deploy"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "llmux2: configuration validation failed: {}|--check|{}\n",
            root.display(),
            root.join("llmux.toml").display()
        )
    );
    let binary = home.0.join("custom server");
    executable(&binary, script);
    let config = home.0.join("custom config");
    let output = home.run(
        false,
        &[
            "deploy",
            "--binary",
            binary.to_str().unwrap(),
            &format!("--config={}", config.display()),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "llmux2: configuration validation failed: {}|--check|{}\n",
            root.display(),
            config.display()
        )
    );
}

#[test]
fn cli_deploy_checks_installed_copies_and_sends_show_properties_to_systemctl() {
    let home = Home::new();
    let root = home.0.join("llmux2");
    fs::create_dir(&root).unwrap();
    home.systemctl("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/commands\"\ncase \"$2\" in\nis-active) if [ \"$3\" = llmux2@a.service ]; then echo active; exit 0; else echo inactive; exit 3; fi;;\nshow) command -p cp \"$HOME/llmux2/bin/llmux-server-b\" \"$HOME/staged-bin\"; printf 'ActiveState=failed\\nNRestarts=0\\nMainPID=4321\\n';;\nesac\n");
    let binary = home.0.join("source-bin");
    executable(
        &binary,
        "#!/bin/sh\n[ \"$1\" = --check ] || exit 9\necho 127.0.0.1:8080\n",
    );
    let config = home.0.join("source.toml");
    // The deploy gate loads both configurations with the gateway's own
    // parser, so the fixture is a configuration the gateway accepts.
    let toml = "[server]\nlisten = '127.0.0.1:8090'\n\n[[models]]\nname = 'model'\n[[models.deployments]]\nid = 'leg'\nprovider = 'openai_responses'\nupstream_model = 'gpt-5-mini'\n";
    fs::write(&config, toml).unwrap();
    fs::write(root.join("llmux-a.toml"), toml).unwrap();
    let output = home.run(
        false,
        &[
            "deploy",
            "--binary",
            binary.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8(output.stderr).unwrap(),"llmux2: deployment failed; old slot unchanged: new slot did not remain active without restarts during settle window\n");
    let calls = fs::read_to_string(home.0.join("commands")).unwrap();
    assert!(calls
        .lines()
        .any(|line| line == "--user show -p ActiveState,NRestarts,MainPID llmux2@b.service"));
    assert!(calls
        .lines()
        .any(|line| line == "--user stop llmux2@b.service"));
    assert!(!calls
        .lines()
        .any(|line| line == "--user stop llmux2@a.service"));
    assert_eq!(
        fs::read(home.0.join("staged-bin")).unwrap(),
        fs::read(binary).unwrap()
    );
    assert!(!root.join("bin/llmux-server-b").exists());
    assert!(!root.join("llmux-b.toml").exists());
}

#[test]
fn billing_guard_cli_requires_exact_acknowledgment_for_each_flip() {
    let home = Home::new();
    let root = home.0.join("llmux2");
    fs::create_dir_all(root.join("bin")).unwrap();
    home.systemctl("#!/bin/sh\ncase \"$2:$3\" in\nis-active:llmux2@a.service) echo active; exit 0;;\nis-active:llmux2@b.service) echo inactive; exit 3;;\nstart:llmux2@b.service) command -p cp \"$HOME/llmux2/llmux-b.toml\" \"$HOME/started\"; exit 4;;\nesac\n");
    executable(
        &root.join("bin/llmux-server"),
        "#!/bin/sh\necho 127.0.0.1:8080\n",
    );
    let config = |first, second| {
        format!("[server]\nlisten = '127.0.0.1:8090'\n\n[[models]]\nname = 'model'\n[[models.deployments]]\nid = 'first'\nprovider = 'openai_responses'\nupstream_model = 'gpt-5-mini'\nbilling = '{first}'\n[[models.deployments]]\nid = '-second'\nprovider = 'openai_responses'\nupstream_model = 'gpt-5-mini'\nbilling = '{second}'\n")
    };
    fs::write(root.join("llmux-a.toml"), config("free", "billed")).unwrap();
    fs::write(root.join("llmux.toml"), config("billed", "free")).unwrap();

    for args in [
        vec!["deploy"],
        vec!["deploy", "--ack-billing-change", "first:free:billed"],
        vec![
            "deploy",
            "--ack-billing-change=first:billed:free",
            "--ack-billing-change=-second:billed:free",
        ],
        vec![
            "deploy",
            "--ack-billing-change=first:free:billed",
            "--ack-billing-change=-second:billed:free",
            "--ack-billing-change=removed:free:billed",
        ],
    ] {
        let output = home.run(false, &args);
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert!(error.contains("first: free -> billed"), "{error}");
        assert!(error.contains("-second: billed -> free"), "{error}");
        assert!(error.contains("--ack-billing-change"), "{error}");
        assert!(!home.0.join("started").exists());
        assert!(!root.join("llmux-b.toml").exists());
    }

    let output = home.run(
        false,
        &[
            "deploy",
            "--ack-billing-change=first:free:billed",
            "--ack-billing-change",
            "-second:billed:free",
        ],
    );
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("systemctl start b failed"), "{error}");
    assert!(home.0.join("started").exists());
    assert_eq!(
        fs::read_to_string(home.0.join("started")).unwrap(),
        config("billed", "free")
    );
    assert!(!root.join("llmux-b.toml").exists());
}

#[test]
fn held_drift_still_makes_the_gate_demand_the_acknowledgment() {
    let home = Home::new();
    let root = home.0.join("llmux2");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join("active.json"),
        b"{\"slot\":\"a\",\"listen\":\"127.0.0.1:8090\"}",
    )
    .unwrap();
    fs::write(root.join("import.env"), b"IMPORT_FLAGS=()\n").unwrap();
    fs::write(root.join("site.toml"), b"[server]\n").unwrap();
    fs::write(root.join("export.snapshot.json"), b"{\"credentials\":[]}").unwrap();
    fs::write(root.join("dead-models.json"), b"[]").unwrap();
    fs::write(root.join("bin/llmux-import"), b"stub").unwrap();
    home.systemctl("#!/bin/sh\ncase \"$2:$3\" in\nis-active:llmux2@a.service) echo active; exit 0;;\nis-active:llmux2@b.service) echo inactive; exit 3;;\nstart:llmux2@b.service) exit 4;;\nesac\n");
    executable(
        &root.join("bin/llmux-server"),
        "#!/bin/sh\necho 127.0.0.1:8080\n",
    );
    let credential = "[[credentials]]\nkind = \"api_key\"\nid = \"runcrate\"\nprovider = \"openai\"\nkey = \"test\"\n";
    let config = |reused_url: &str, reused_class: &str| {
        format!(
            "[server]\n\n{credential}\n[[models]]\nname = 'model'\naliases = []\n\n[[models.deployments]]\nid = 'reused-0'\nbase_url = '{reused_url}'\nupstream_model = 'u'\ncredential = 'runcrate'\nbilling = '{reused_class}'\n\n[[models.deployments]]\nid = 'steady-0'\nbase_url = 'http://127.0.0.1:9000'\nupstream_model = 'steady'\ncredential = 'runcrate'\nbilling = 'billed'\n"
        )
    };
    fs::write(
        root.join("llmux-a.toml"),
        config("https://api.runcrate.ai/v1", "billed"),
    )
    .unwrap();
    fs::write(
        root.join("llmux-next.toml"),
        config(
            "https://api.cloudflare.com/client/v4/accounts/a/ai/v1",
            "free",
        ),
    )
    .unwrap();
    let config = root.join("llmux-next.toml");
    let observe = |args: &[&str]| {
        home.run(
            false,
            &[
                "hold-drift",
                "--config",
                config.to_str().unwrap(),
                "--observed-at",
                "1766700000",
                "--import-env",
                root.join("import.env").to_str().unwrap(),
                "--snapshot",
                root.join("export.snapshot.json").to_str().unwrap(),
                "--site",
                root.join("site.toml").to_str().unwrap(),
                "--dead-models",
                root.join("dead-models.json").to_str().unwrap(),
                "--importer",
                root.join("bin/llmux-import").to_str().unwrap(),
            ]
            .iter()
            .copied()
            .chain(args.iter().copied())
            .collect::<Vec<_>>(),
        )
    };
    // The hold leaves the re-used id as the importer wrote it; the deploy
    // gate is the step that must refuse to stage it without an
    // acknowledgement, and the untouched lane must not be part of that ask.
    let output = observe(&[]);
    assert!(
        output.status.success(),
        "hold-drift failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deploy = |acks: &[&str]| {
        home.run(
            false,
            &["deploy"]
                .iter()
                .copied()
                .chain(["--config", config.to_str().unwrap()])
                .chain(acks.iter().copied())
                .collect::<Vec<_>>(),
        )
    };
    let output = deploy(&[]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("reused-0: billed -> free"),
        "the gate did not ask for the re-used id: {error}"
    );
    assert!(
        !error.contains("steady-0"),
        "the gate asked for a lane the hold never changed: {error}"
    );
    assert!(!root.join("llmux-b.toml").exists());
    let output = deploy(&["--ack-billing-change=reused-0:billed:free"]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("systemctl start b failed"), "{error}");
}

#[test]
fn cli_preserves_non_utf8_binary_and_config_paths() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let home = Home::new();
    let binary = home.0.join(OsString::from_vec(b"binary-\xff".to_vec()));
    let config = home
        .0
        .join(OsString::from_vec(b"config-\xfe.toml".to_vec()));
    fs::write(&config, b"non-utf8-path-config").unwrap();
    executable(&binary,"#!/bin/sh\n[ \"$1\" = --check ] || exit 9\n[ -f \"$2\" ] || exit 8\necho non-utf8-path-checker >&2\nexit 1\n");
    for inline in [false, true] {
        let mut args = vec![OsString::from("deploy")];
        for (flag, path) in [("--binary", &binary), ("--config", &config)] {
            if inline {
                let mut arg = OsString::from(format!("{flag}="));
                arg.push(path);
                args.push(arg);
            } else {
                args.extend([flag.into(), path.as_os_str().into()]);
            }
        }
        let output = Command::new(env!("CARGO_BIN_EXE_llmux2-deploy"))
            .args(args)
            .env("HOME", &home.0)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "llmux2: configuration validation failed: non-utf8-path-checker\n"
        );
    }
}
