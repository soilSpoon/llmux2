use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

const RELEASE_FILES: [&str; 17] = [
    "llmux-server",
    "llmux-import",
    "llmux2-deploy",
    "llmux2-guard",
    "llmux2-probe",
    "llmux2-alert",
    "llmux2-autodeploy",
    "llmux2-reload",
    "llmux2-prune.sh",
    "parked-legs.toml",
    "retire-credentials.toml",
    "export-filter.toml",
    "site-patch.toml",
    "dump-omniroute.js",
    "refresh-export.conf",
    "dump-omniroute.py",
    "refresh-export-host.conf",
];
const RELEASE_SYSTEMD_UNITS: [&str; 4] = [
    "llmux2-autodeploy.service",
    "llmux2-autodeploy.timer",
    "llmux2-discovery.service",
    "llmux2-discovery.timer",
];
const DISCOVERY_SYSTEMD_UNITS: [&str; 2] = ["llmux2-discovery.service", "llmux2-discovery.timer"];

struct Fixture {
    base: PathBuf,
    home: PathBuf,
    root: PathBuf,
    fakebin: PathBuf,
    target: String,
    old: String,
}

impl Fixture {
    fn new() -> Self {
        Self::with_discovery_root(true)
    }

    fn new_nondefault_root() -> Self {
        Self::with_discovery_root(false)
    }

    fn with_discovery_root(default_root: bool) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let home = base.join("home");
        let root = if default_root {
            home.join("llmux2")
        } else {
            base.join("deployment")
        };
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let target = "1".repeat(40);
        let old = "0".repeat(40);
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(root.join("build"), &old).unwrap();
        fs::write(root.join("mode"), "success").unwrap();
        fs::write(root.join("llmux-a.toml"), "# fixture config\n").unwrap();
        fs::write(root.join("bin/llmux-server-a"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            root.join("bin/llmux-server-a"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let listen = health_server(root.join("build"));
        fs::write(
            root.join("active.json"),
            serde_json::to_vec(&json!({"slot":"a","listen":listen})).unwrap(),
        )
        .unwrap();
        write_fake_deploy(&root, &target, &old);
        let fakebin = root.join("fakebin");
        fs::create_dir(&fakebin).unwrap();
        let fixture = Self {
            base,
            home,
            root,
            fakebin,
            target,
            old,
        };
        fixture.write_api_files();
        fixture.write_release_fixture();
        write_fake_curl(&fixture);
        write_fake_systemctl(&fixture);
        fixture
    }

    fn write_api_files(&self) {
        self.write_api("api-main.json", json!({"sha": self.target}));
        self.write_api(
            "api-checks.json",
            json!({
                "total_count": 4,
                "check_runs": [
                    {"name":"check","status":"completed","conclusion":"success"},
                    {"name":"coverage","status":"completed","conclusion":"success"},
                    {"name":"advisories","status":"completed","conclusion":"success"},
                    {"name":"tlc","status":"completed","conclusion":"success"}
                ]
            }),
        );
        self.write_api(
            "api-run.json",
            json!({
                "id": 42,
                "event": "push",
                "head_branch": "main",
                "head_sha": self.target,
                "status": "completed",
                "conclusion": "success",
                "path": ".github/workflows/deploy-release.yml"
            }),
        );
        self.write_api("api-compare.json", json!({"status":"ahead"}));
    }

    fn write_release_fixture(&self) {
        let package_parent = self.root.join("package-src");
        let package = package_parent.join(format!("llmux2-{}-aarch64-linux-gnu", self.target));
        fs::create_dir_all(&package).unwrap();
        let mut files = Vec::new();
        for name in RELEASE_FILES {
            let path = package.join(name);
            let text = if name == "llmux-server" {
                format!("#!/bin/sh\necho 'llmux-server 0.1.0 ({})\n'\n", self.target)
            } else if name == "llmux2-deploy" {
                fs::read_to_string(self.root.join("bin/llmux2-deploy")).unwrap()
            } else {
                "#!/bin/sh\nexit 0\n".to_owned()
            };
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            files.push(json!({"name":name,"sha256":sha256(&path)}));
        }
        let package_systemd = package.join("systemd");
        fs::create_dir(&package_systemd).unwrap();
        let mut systemd_files = Vec::new();
        for name in RELEASE_SYSTEMD_UNITS {
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("systemd")
                .join(name);
            let path = package_systemd.join(name);
            fs::copy(&source, &path).unwrap();
            systemd_files.push(json!({"name":name,"sha256":sha256(&path)}));
        }
        let tarball = self.root.join("release.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&package_parent)
            .arg(format!("llmux2-{}-aarch64-linux-gnu", self.target))
            .status()
            .unwrap();
        assert!(status.success());
        let manifest = json!({
            "schema_version": 1,
            "commit_sha": self.target,
            "workflow_run_id": 42,
            "workflow_path": ".github/workflows/deploy-release.yml",
            "required_checks": ["check", "coverage", "advisories", "tlc"],
            "tarball": {
                "name": "llmux2-main-aarch64-linux-gnu.tar.gz",
                "sha256": sha256(&tarball),
                "size": fs::metadata(&tarball).unwrap().len()
            },
            "files": files,
            "systemd_files": systemd_files
        });
        fs::write(
            self.root.join("latest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        self.write_api(
            "api-release.json",
            json!({
                "assets": [
                    {"name":"latest.json","browser_download_url":"https://download.test/latest.json"},
                    {"name":"llmux2-main-aarch64-linux-gnu.tar.gz","browser_download_url":"https://download.test/release.tar.gz"}
                ]
            }),
        );
    }

    fn write_api(&self, name: &str, value: Value) {
        fs::write(self.root.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn run(&self) -> Output {
        let original_path = std::env::var("PATH").unwrap();
        Command::new(env!("CARGO_BIN_EXE_llmux2-autodeploy"))
            .arg("--root")
            .arg(&self.root)
            .arg("--canary")
            .arg("0")
            .env(
                "PATH",
                format!("{}:{original_path}", self.fakebin.display()),
            )
            .env("HOME", &self.home)
            .output()
            .unwrap()
    }

    fn deploy_calls(&self) -> String {
        fs::read_to_string(self.root.join("deploy-calls")).unwrap_or_default()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("autodeploy-state.json")).unwrap()).unwrap()
    }

    fn user_systemd_dir(&self) -> PathBuf {
        self.home.join(".config/systemd/user")
    }

    fn systemctl_calls(&self) -> String {
        fs::read_to_string(self.home.join("systemctl-calls")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn sha256(path: &Path) -> String {
    let output = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

fn health_server(build_file: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(copy) => copy,
                Err(_) => continue,
            });
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) if line == "\r\n" || line == "\n" => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            let build = fs::read_to_string(&build_file).unwrap_or_else(|_| "DOWN".into());
            let (status, header) = if build == "DOWN" {
                (500, String::new())
            } else {
                (200, format!("X-LLMux-Build: {build}\r\n"))
            };
            let body = "ok";
            let _ = write!(
                stream,
                "HTTP/1.0 {status} fixture\r\nContent-Length: {}\r\n{header}\r\n{body}",
                body.len()
            );
        }
    });
    listen
}

fn write_fake_deploy(root: &Path, target: &str, old: &str) {
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{root}/deploy-calls'
if [ "$LLMUX2_OPS_ROOT" != '{root}' ]; then
  echo "fixture root mismatch: $LLMUX2_OPS_ROOT" >&2
  exit 42
fi
mode=$(cat '{root}/mode' 2>/dev/null || printf success)
# An operator transition lands between the agent's generation capture and the
# serial check, i.e. before this deploy process verifies the expected generation.
if [ "$mode" = intervene ]; then
  printf '#!/bin/sh\necho operator\n' > '{root}/bin/llmux-server-b'
  chmod 700 '{root}/bin/llmux-server-b'
  printf '# operator config\n' > '{root}/llmux-b.toml'
  printf '{{"slot":"b","listen":"%s"}}' "$(cat '{root}/listen')" > '{root}/active.json'
fi
# Mirror the serial deploy: the expected active generation is verified under
# deploy.lock before any mutation. A mismatch is the serial path's refusal.
expected_slot=
expected_binary=
expected_config=
alt_slot=
alt_binary=
alt_config=
binary=
config=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --binary) binary="$2" ;;
    --config) config="$2" ;;
    --expected-active-slot) expected_slot="$2" ;;
    --expected-active-binary-sha256) expected_binary="$2" ;;
    --expected-active-config-sha256) expected_config="$2" ;;
    --expected-active-alt-slot) alt_slot="$2" ;;
    --expected-active-alt-binary-sha256) alt_binary="$2" ;;
    --expected-active-alt-config-sha256) alt_config="$2" ;;
  esac
  shift
done
slot=$(sed -n 's/.*"slot" *: *"\([ab]\)".*/\1/p' '{root}/active.json')
actual_binary=$(sha256sum '{root}/bin/llmux-server-'"$slot" | cut -d' ' -f1)
actual_config=$(sha256sum '{root}/llmux-'"$slot"'.toml' | cut -d' ' -f1)
matches() {{
  [ "$slot" = "$1" ] && [ "$actual_binary" = "$2" ] && [ "$actual_config" = "$3" ]
}}
if ! matches "$expected_slot" "$expected_binary" "$expected_config"; then
  if [ -z "$alt_slot" ] || ! matches "$alt_slot" "$alt_binary" "$alt_config"; then
    echo "fixture: active generation changed before deployment: expected $expected_slot, found $slot" >&2
    exit 3
  fi
fi
# A later operator transition can land after the candidate mutation but before
# the rollback attempt. Model that race only after the candidate's generation
# check has passed; the rollback invocation then sees the operator generation.
if [ "$mode" = intervene-after-candidate ]; then
  case "$binary" in
    *rollback*) ;;
    *)
      printf '#!/bin/sh\necho operator\n' > '{root}/bin/llmux-server-b'
      chmod 700 '{root}/bin/llmux-server-b'
      printf '# operator config\n' > '{root}/llmux-b.toml'
      printf '{{"slot":"b","listen":"%s"}}' "$(cat '{root}/listen')" > '{root}/active.json'
      printf DOWN > '{root}/build'
      echo 'fixture operator transition landed after candidate mutation' >&2
      exit 1
      ;;
  esac
fi
case "$binary" in
  *rollback*)
    if [ "$mode" = rollbackfail ]; then exit 1; fi
    rollback_tmp='{root}/.rollback-config.tmp'
    cp "$config" "$rollback_tmp"
    mv "$rollback_tmp" '{root}/llmux-'"$slot"'.toml'
    printf '%s' '{old}' > '{root}/build'
    exit 0
    ;;
esac
case "$mode" in
  success)
    printf '%s' '{target}' > '{root}/build'
    exit 0
    ;;
  fail)
    echo 'fixture deployment failed' >&2
    exit 1
    ;;
  break)
    printf DOWN > '{root}/build'
    echo 'fixture transition broke health' >&2
    exit 1
    ;;
  badverify)
    exit 0
    ;;
  rollbackfail)
    printf DOWN > '{root}/build'
    exit 1
    ;;
  postactive)
    printf '%s' '{target}' > '{root}/build'
    echo 'fixture post-active config failure' >&2
    exit 1
    ;;
  race)
    printf '%s' '{target}' > '{root}/build'
    echo 'fixture serialized transition reported failure' >&2
    exit 1
    ;;
esac
exit 0
"#,
        root = root.display(),
        old = old,
        target = target
    );
    let path = root.join("bin/llmux2-deploy");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_fake_systemctl(fixture: &Fixture) {
    let path = fixture.fakebin.join("systemctl");
    fs::write(
        &path,
        "#!/bin/sh
printf '%s\n' \"$*\" >> \"$HOME/systemctl-calls\"
if [ -f \"$HOME/systemctl-fail-enable\" ] && [ \"$*\" = \"--user enable --now llmux2-discovery.timer\" ]; then
  exit 1
fi
exit 0
",
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_fake_curl(fixture: &Fixture) {
    let root = fixture.root.display();
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{root}/curl-calls'
url=
for arg in "$@"; do url="$arg"; done
if [ "$url" = "--version" ]; then
  echo 'curl fixture'
  exit 0
fi
case "$url" in
  *download.test/latest.json)
    cat '{root}/latest.json'
    exit 0
    ;;
  *download.test/release.tar.gz)
    cat '{root}/release.tar.gz'
    exit 0
    ;;
esac
case "$url" in
  *'/commits/main')
    cat '{root}/api-main.json'
    ;;
  *'/check-runs'*)
    cat '{root}/api-checks.json'
    ;;
  *'/releases/tags/'*)
    cat '{root}/api-release.json'
    ;;
  *'/actions/runs/'*)
    cat '{root}/api-run.json'
    ;;
  *'/compare/'*)
    cat '{root}/api-compare.json'
    ;;
  *)
    echo "unexpected fixture url: $url" >&2
    exit 22
    ;;
esac
printf '\n__LLMUX2_HTTP_STATUS__:200'
"#,
        root = root
    );
    let path = fixture.fakebin.join("curl");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn deploys_exact_candidate_and_records_success() {
    let fixture = Fixture::new();
    let active_config_sha = sha256(&fixture.root.join("llmux-a.toml"));
    let active_binary_sha = sha256(&fixture.root.join("bin/llmux-server-a"));
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    let state = fixture.state();
    assert_eq!(
        state["last_deployed_sha"].as_str(),
        Some(fixture.target.as_str())
    );
    assert!(fixture.deploy_calls().contains("--canary 0"));
    assert!(fixture.deploy_calls().contains("llmux-a.toml"));
    assert!(fixture.deploy_calls().contains("--expected-active-slot a"));
    assert!(fixture.deploy_calls().contains(&format!(
        "--expected-active-binary-sha256 {active_binary_sha}"
    )));
    assert!(fixture.deploy_calls().contains(&format!(
        "--expected-active-config-sha256 {active_config_sha}"
    )));
    assert!(fixture.root.join("rollback/llmux-server").is_file());
    assert!(fixture.root.join("rollback/llmux.toml").is_file());
    // The prune wrapper and the hash of its installed bytes land together, so
    // the wrapper's startup self-check has something to prove itself against.
    let wrapper = fixture.root.join("bin/llmux2-prune.sh");
    assert!(
        wrapper.is_file(),
        "the release must install the prune wrapper"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("bin/llmux2-prune.sh.sha256"))
            .unwrap()
            .trim(),
        sha256(&wrapper),
        "the installed hash must be the hash of the installed wrapper"
    );
    // The reviewed parked-legs list lands the same way: the bytes, the mode
    // that marks it as data, and the hash prune proves before reading it.
    let parked = fixture.root.join("bin/parked-legs.toml");
    assert!(
        parked.is_file(),
        "the release must install the parked-legs list"
    );
    assert_eq!(
        fs::metadata(&parked).unwrap().permissions().mode() & 0o777,
        0o600,
        "the installed list is data, not a program"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("bin/parked-legs.toml.sha256"))
            .unwrap()
            .trim(),
        sha256(&parked),
        "the installed hash must be the hash of the installed list"
    );
    assert!(fixture.root.join("bin/llmux2-autodeploy").is_file());
    assert!(fixture
        .root
        .join("releases")
        .join(&fixture.target)
        .join("llmux-server")
        .is_file());
    for unit in DISCOVERY_SYSTEMD_UNITS {
        let installed = fixture.user_systemd_dir().join(unit);
        assert!(installed.is_file(), "fresh deploy must install {unit}");
        assert_eq!(
            fs::read_to_string(&installed).unwrap(),
            fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("systemd")
                    .join(unit)
            )
            .unwrap(),
            "the installed {unit} must be the verified release unit"
        );
        assert_eq!(
            fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o600,
            "{unit} is not a secret, but user units are kept private like the rest of this installation"
        );
    }
    assert_eq!(
        fixture.systemctl_calls(),
        "--user daemon-reload\n--user enable --now llmux2-discovery.timer\n",
        "a fresh deploy installs and enables the discovery timer once"
    );
}

#[test]
fn failed_discovery_activation_retries_after_the_same_bytes_are_in_place() {
    let fixture = Fixture::new();
    fs::write(fixture.home.join("systemctl-fail-enable"), "").unwrap();

    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1), "{}", lossy(&first.stderr));
    for unit in DISCOVERY_SYSTEMD_UNITS {
        assert!(
            fixture.user_systemd_dir().join(unit).is_file(),
            "the failed activation already wrote {unit}"
        );
    }
    let first_calls = fixture.systemctl_calls();
    assert_eq!(
        first_calls, "--user daemon-reload\n--user enable --now llmux2-discovery.timer\n",
        "the first attempt reaches activation after both writes"
    );
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(
        fixture.root.join("autodeploy-state.json"),
        serde_json::to_vec_pretty(&state).unwrap(),
    )
    .unwrap();
    fs::remove_file(fixture.home.join("systemctl-fail-enable")).unwrap();

    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0), "{}", lossy(&second.stderr));
    assert_eq!(
        fixture.systemctl_calls(),
        first_calls.repeat(2),
        "the retry must activate the timer even when the unit bytes already match"
    );
}

#[test]
fn nondefault_root_does_not_activate_the_default_discovery_timer() {
    let fixture = Fixture::new_nondefault_root();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    for unit in DISCOVERY_SYSTEMD_UNITS {
        assert!(
            !fixture.user_systemd_dir().join(unit).exists(),
            "a nondefault root must not claim the default user's {unit}"
        );
    }
    assert_eq!(
        fixture.systemctl_calls(),
        "",
        "a nondefault root must not enable the default discovery timer"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("default root"),
        "the skipped activation is visible to the operator: {combined}"
    );
}

#[test]
fn already_current_release_installs_discovery_units_once_and_keeps_the_timer() {
    let fixture = Fixture::new();
    // The first deployment of this change is performed by the prior agent,
    // which knows the binary tools but not the discovery unit pair. Model the
    // next poll: the gateway already serves current main and the binaries are
    // present, while the user-systemd discovery installation is absent.
    for name in RELEASE_FILES {
        if name == "llmux2-deploy" {
            continue;
        }
        let path = fixture.root.join("bin").join(name);
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(fixture.root.join("build"), &fixture.target).unwrap();

    let first = fixture.run();
    assert_eq!(first.status.code(), Some(0), "{}", lossy(&first.stderr));
    assert!(
        fixture.deploy_calls().is_empty(),
        "the already-current repair must not repeat the slot transition: {}",
        fixture.deploy_calls()
    );
    for unit in DISCOVERY_SYSTEMD_UNITS {
        assert_eq!(
            fs::read_to_string(fixture.user_systemd_dir().join(unit)).unwrap(),
            fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("systemd")
                    .join(unit)
            )
            .unwrap(),
            "repair must install the exact {unit}"
        );
    }
    let calls_after_first = fixture.systemctl_calls();
    assert_eq!(
        calls_after_first, "--user daemon-reload\n--user enable --now llmux2-discovery.timer\n",
        "the repair enables the timer exactly once"
    );
    let deploy_calls_after_first = fixture.deploy_calls();

    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0), "{}", lossy(&second.stderr));
    assert_eq!(
        fixture.systemctl_calls(),
        calls_after_first,
        "reapplying the same release must not install or enable a duplicate timer"
    );
    assert_eq!(
        fixture.deploy_calls(),
        deploy_calls_after_first,
        "reapplying the same release must not rerun the deployment"
    );
    assert!(
        fixture
            .user_systemd_dir()
            .join("llmux2-discovery.timer")
            .is_file(),
        "the discovery timer remains installed"
    );
}

#[test]
fn pr289_already_current_release_installs_tools_the_prior_agent_omitted() {
    let fixture = Fixture::new();
    // The first upgrade to the release carrying llmux2-reload is performed by
    // the old agent. That process can only copy the tool names it was compiled
    // with, so the new agent starts its next poll with the gateway already
    // current and every old tool installed except the new reload command.
    for name in RELEASE_FILES {
        if name == "llmux2-reload" || name == "llmux2-deploy" {
            continue;
        }
        let path = fixture.root.join("bin").join(name);
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(fixture.root.join("build"), &fixture.target).unwrap();

    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    assert!(
        fixture.root.join("bin/llmux2-reload").is_file(),
        "the already-current shortcut must not leave the new release tool uninstalled"
    );
    assert!(
        fixture
            .root
            .join("releases")
            .join(&fixture.target)
            .join("llmux2-reload")
            .is_file(),
        "the missing tool must come from the verified staged release"
    );
    let curl_calls = fs::read_to_string(fixture.root.join("curl-calls")).unwrap();
    assert!(
        curl_calls.contains("download.test/latest.json")
            && curl_calls.contains("download.test/release.tar.gz"),
        "the repair must use the verified release download path: {curl_calls}"
    );
    assert_eq!(
        fixture.deploy_calls(),
        "",
        "tool completion must not repeat the slot transition"
    );
    let state = fixture.state();
    assert_eq!(state["failure"], Value::Null);
    assert_eq!(state["last_deployed_sha"], fixture.target);
}

#[test]
fn a_stale_installed_tool_is_replaced_from_the_release_by_its_hash() {
    let fixture = Fixture::new_nondefault_root();
    // Model the box after the release that first carried the prune wrapper:
    // the prior agent staged the release with the eight names it knew, copied
    // them, and the prune wrapper on disk is still the older one it inherited.
    let package = fixture
        .root
        .join("package-src")
        .join(format!("llmux2-{}-aarch64-linux-gnu", fixture.target));
    let staged = fixture.root.join("releases").join(&fixture.target);
    fs::create_dir_all(staged.join("systemd")).unwrap();
    for name in RELEASE_FILES {
        let source = package.join(name);
        let installed = fixture.root.join("bin").join(name);
        fs::copy(&source, &installed).unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
        if name != "llmux2-prune.sh" {
            fs::copy(&source, staged.join(name)).unwrap();
        }
    }
    for unit in RELEASE_SYSTEMD_UNITS {
        fs::copy(
            package.join("systemd").join(unit),
            staged.join("systemd").join(unit),
        )
        .unwrap();
    }
    let stale_wrapper = fixture.root.join("bin/llmux2-prune.sh");
    fs::write(&stale_wrapper, "#!/bin/sh\n# an older prune wrapper\n").unwrap();
    fs::set_permissions(&stale_wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    // A same-named tool whose bytes drifted from the release must also be
    // replaced, not merely counted as present.
    let stale_reload = fixture.root.join("bin/llmux2-reload");
    fs::write(&stale_reload, "#!/bin/sh\n# an older reload\n").unwrap();
    fs::set_permissions(&stale_reload, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(fixture.root.join("build"), &fixture.target).unwrap();

    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    for name in ["llmux2-prune.sh", "llmux2-reload"] {
        assert_eq!(
            fs::read_to_string(fixture.root.join("bin").join(name)).unwrap(),
            fs::read_to_string(package.join(name)).unwrap(),
            "{name} must be replaced with the released bytes"
        );
    }
    let sidecar = fixture.root.join("bin/llmux2-prune.sh.sha256");
    assert_eq!(
        fs::read_to_string(&sidecar).unwrap().trim(),
        sha256(&package.join("llmux2-prune.sh")),
        "the install publishes the hash of the bytes it installed"
    );
    assert_eq!(
        fixture.deploy_calls(),
        "",
        "an installed-tool repair must not repeat the slot transition"
    );
    assert_eq!(fixture.state()["failure"], Value::Null);

    // The next poll sees matching bytes and does not reinstall anything.
    let first_install = fs::read(&stale_wrapper).unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0), "{}", lossy(&second.stderr));
    assert_eq!(
        fs::read(&stale_wrapper).unwrap(),
        first_install,
        "a matching install is left in place"
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("already serving current main"),
        "the second poll takes the already-current path: {}",
        lossy(&second.stdout)
    );
}

#[test]
fn failed_transition_restores_preserved_pair() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "break").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    let state = fixture.state();
    assert_eq!(
        state["failure"]["sha"].as_str(),
        Some(fixture.target.as_str())
    );
    assert_eq!(state["failure"]["recovery"], "recovered");
    assert_eq!(
        fs::read_to_string(fixture.root.join("build")).unwrap(),
        fixture.old
    );
    assert!(fixture.deploy_calls().lines().count() >= 2);
}

#[test]
fn verification_failure_rolls_back_and_backs_off_retry() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "badverify").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1), "{}", lossy(&output.stdout));
    let state = fixture.state();
    assert_eq!(state["failure"]["recovery"], "recovered");
    let calls = fixture.deploy_calls().lines().count();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&second.stdout).contains("backoff still active"));
    assert_eq!(fixture.deploy_calls().lines().count(), calls);
}

#[test]
fn extract_dirs_are_removed_and_release_retention_is_bounded() {
    let fixture = Fixture::new();
    for sha in ["2".repeat(40), "3".repeat(40), "4".repeat(40)] {
        fs::create_dir_all(fixture.root.join("releases").join(sha)).unwrap();
    }
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    assert!(!fixture
        .root
        .join("autodeploy-work")
        .join(format!("extract-{}", fixture.target))
        .exists());
    let release_count = fs::read_dir(fixture.root.join("releases"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.len() == 40)
        .count();
    assert!(release_count <= 2, "release dirs were not bounded");
    assert!(fixture.root.join("releases").join(&fixture.target).is_dir());
}

#[test]
fn release_workflow_checks_out_exact_head_before_running_repo_scripts() {
    let workflow = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/deploy-release.yml"),
    )
    .unwrap();
    let scripts = [
        ".github/scripts/wait-main-checks.sh",
        ".github/scripts/package-arm64-release.py",
        ".github/scripts/publish-autodeploy-release.sh",
    ];
    let mut seen_scripts = Vec::new();
    let mut checked_out = false;
    let mut exact_ref = false;
    for line in workflow.lines() {
        if line.starts_with("  ")
            && !line.starts_with("    ")
            && line.trim_end().ends_with(':')
            && !line.starts_with("  permissions")
            && !line.starts_with("  concurrency")
            && !line.starts_with("  group")
        {
            checked_out = false;
            exact_ref = false;
        }
        if line.trim_start().starts_with("- uses: actions/checkout@v7") {
            checked_out = true;
        }
        if checked_out && line.trim() == "ref: ${{ github.sha }}" {
            exact_ref = true;
        }
        if let Some(script) = scripts.iter().find(|script| line.contains(**script)) {
            assert!(checked_out, "{script} runs before checkout");
            assert!(exact_ref, "{script} checkout is not pinned to github.sha");
            seen_scripts.push(*script);
        }
    }
    assert_eq!(seen_scripts.len(), scripts.len());
}

#[test]
fn pending_checks_are_a_quiet_noop() {
    let fixture = Fixture::new();
    fixture.write_api(
        "api-checks.json",
        json!({
            "total_count": 1,
            "check_runs": [{"name":"check","status":"in_progress","conclusion":null}]
        }),
    );
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("waiting for checks"));
    assert!(!fixture.root.join("autodeploy-state.json").exists());
}

#[test]
fn diverged_candidate_is_refused_before_deploy() {
    let fixture = Fixture::new();
    fixture.write_api("api-compare.json", json!({"status":"diverged"}));
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("diverged"));
    assert_eq!(fixture.deploy_calls(), "");
}

#[test]
fn tarball_hash_mismatch_is_refused_before_deploy() {
    let fixture = Fixture::new();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("latest.json")).unwrap()).unwrap();
    manifest["tarball"]["sha256"] = json!("2".repeat(64));
    fs::write(
        fixture.root.join("latest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("sha256 mismatch"));
    assert_eq!(fixture.deploy_calls(), "");
}

#[test]
fn plain_failed_transition_does_not_rollback_healthy_previous_build() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "fail").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    let state = fixture.state();
    assert_eq!(state["failure"]["recovery"], "not_needed");
    assert_eq!(fixture.deploy_calls().lines().count(), 1);
}

#[test]
fn rollback_failure_is_recorded_and_reported() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "rollbackfail").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    let state = fixture.state();
    assert_eq!(state["failure"]["recovery"], "failed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("rollback attempted"));
}

#[test]
fn help_and_argument_errors_use_distinct_exit_codes() {
    let help = Command::new(env!("CARGO_BIN_EXE_llmux2-autodeploy"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("--release-tag"));
    let bad = Command::new(env!("CARGO_BIN_EXE_llmux2-autodeploy"))
        .arg("--canary")
        .arg("nan")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn healthy_candidate_with_postactive_error_is_not_recorded_as_success() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "postactive").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1), "{}", lossy(&output.stderr));
    let state = fixture.state();
    // Candidate is healthy and serving the target, but the deploy command failed
    // after writing active.json: this is an incomplete, not successful, transition.
    assert_eq!(
        fs::read_to_string(fixture.root.join("build")).unwrap(),
        fixture.target
    );
    assert_eq!(
        state["failure"]["sha"].as_str(),
        Some(fixture.target.as_str())
    );
    assert_eq!(state["failure"]["recovery"], "incomplete");
    assert!(state["last_deployed_sha"].as_str() != Some(fixture.target.as_str()));
    // Only the deploy attempt ran; a healthy candidate is not rolled back.
    assert_eq!(fixture.deploy_calls().lines().count(), 1);
}

#[test]
fn next_poll_does_not_overwrite_incomplete_failure() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "postactive").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));
    let calls_after_first = fixture.deploy_calls().lines().count();

    // The candidate is now healthy and serving main, but the preserved incomplete
    // failure must survive the next poll and not be reported as already_current.
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&second.stdout).contains("backoff still active"));
    let state = fixture.state();
    assert_eq!(
        state["failure"]["sha"].as_str(),
        Some(fixture.target.as_str())
    );
    assert_eq!(state["failure"]["recovery"], "incomplete");
    assert_eq!(fixture.deploy_calls().lines().count(), calls_after_first);
}

#[test]
fn genuine_serial_race_is_flagged_incomplete_not_silently_cleared() {
    let fixture = Fixture::new();
    // A serialized concurrent transition completed the bits, but this agent's child
    // still reported failure; health alone must not clear the failure.
    fs::write(fixture.root.join("mode"), "race").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    let state = fixture.state();
    assert_eq!(
        state["failure"]["sha"].as_str(),
        Some(fixture.target.as_str())
    );
    assert_eq!(state["failure"]["recovery"], "incomplete");
    assert!(state["last_deployed_sha"].as_str() != Some(fixture.target.as_str()));
}

#[test]
fn incomplete_release_tool_installation_is_recorded_and_retried_without_redeploying() {
    let fixture = Fixture::new();
    let blocked_destination = fixture.root.join("bin/llmux2-alert");
    fs::create_dir(&blocked_destination).unwrap();

    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1), "{}", lossy(&first.stderr));
    let state = fixture.state();
    assert_eq!(state["failure"]["sha"], fixture.target);
    assert_eq!(state["failure"]["recovery"], "installation_incomplete");
    assert!(state["last_deployed_sha"].as_str() != Some(fixture.target.as_str()));
    assert!(fixture.root.join("bin/llmux-server").is_file());
    let calls_after_deploy = fixture.deploy_calls();

    fs::remove_dir(&blocked_destination).unwrap();
    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();

    let second = fixture.run();
    assert_eq!(second.status.code(), Some(0), "{}", lossy(&second.stderr));
    let state = fixture.state();
    assert_eq!(state["failure"], Value::Null);
    assert_eq!(state["last_deployed_sha"], fixture.target);
    assert_eq!(fixture.deploy_calls(), calls_after_deploy);
    for name in RELEASE_FILES {
        assert!(fixture.root.join("bin").join(name).is_file(), "{name}");
    }
}

#[test]
fn failed_recovery_retry_retains_the_original_known_good_rollback_pair() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "rollbackfail").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));

    let rollback_binary = fixture.root.join("rollback/llmux-server");
    let rollback_config = fixture.root.join("rollback/llmux.toml");
    let original_binary = fs::read(&rollback_binary).unwrap();
    let original_config = fs::read(&rollback_config).unwrap();
    let active_binary = fixture.root.join("bin/llmux-server-a");
    fs::remove_file(&active_binary).unwrap();
    fs::write(&active_binary, b"unverified contamination").unwrap();
    replace_file_atomically(
        &fixture.root.join("llmux-a.toml"),
        "# unverified operator contamination\n",
    );

    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(1));
    assert_eq!(fs::read(&rollback_binary).unwrap(), original_binary);
    assert_eq!(fs::read(&rollback_config).unwrap(), original_config);
    assert_eq!(fixture.state()["failure"]["recovery"], "failed");
}

#[test]
fn incomplete_recovery_retry_retains_the_original_known_good_rollback_pair() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "postactive").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(fixture.state()["failure"]["recovery"], "incomplete");

    let rollback_binary = fixture.root.join("rollback/llmux-server");
    let rollback_config = fixture.root.join("rollback/llmux.toml");
    let original_binary = fs::read(&rollback_binary).unwrap();
    let original_config = fs::read(&rollback_config).unwrap();
    replace_file_atomically(
        &fixture.root.join("llmux-a.toml"),
        "# unverified operator contamination\n",
    );

    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(fixture.root.join("mode"), "break").unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(1));
    assert_eq!(fs::read(&rollback_binary).unwrap(), original_binary);
    assert_eq!(fs::read(&rollback_config).unwrap(), original_config);
}

#[test]
fn new_candidate_after_failed_recovery_retains_the_original_known_good_rollback_pair() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "rollbackfail").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(fixture.state()["failure"]["recovery"], "failed");

    let rollback_binary = fixture.root.join("rollback/llmux-server");
    let rollback_config = fixture.root.join("rollback/llmux.toml");
    let original_binary = fs::read(&rollback_binary).unwrap();
    let original_config = fs::read(&rollback_config).unwrap();
    replace_file_atomically(
        &fixture.root.join("llmux-a.toml"),
        "# unverified active candidate\n",
    );

    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["sha"] = json!("f".repeat(40));
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(fixture.root.join("mode"), "break").unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(1));
    assert_eq!(fs::read(&rollback_binary).unwrap(), original_binary);
    assert_eq!(fs::read(&rollback_config).unwrap(), original_config);
}

#[test]
fn candidate_refuses_an_intervening_manual_transition_before_mutation() {
    // An operator moves production to slot b between the agent's generation capture
    // and the serial check. The candidate deploy is refused before mutation, so no
    // rollback is needed and the operator's transition survives untouched.
    let fixture = Fixture::new();
    fs::write(fixture.root.join("listen"), active_listen(&fixture.root)).unwrap();
    fs::write(fixture.root.join("mode"), "intervene").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1), "{}", lossy(&output.stdout));
    let active: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("active.json")).unwrap()).unwrap();
    assert_eq!(active["slot"], "b", "operator transition was overwritten");
    assert!(fs::read_to_string(fixture.root.join("bin/llmux-server-b"))
        .unwrap()
        .contains("operator"));
    assert_eq!(fixture.state()["failure"]["recovery"], "not_needed");
    let calls = fixture.deploy_calls();
    assert_eq!(calls.lines().count(), 1, "only the candidate deploy runs");
    assert!(
        calls.contains("--expected-active-slot a"),
        "candidate must present the original generation"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("rollback"))
            .count(),
        0,
        "a refused pre-mutation candidate must not trigger rollback"
    );
}

#[test]
fn rollback_refuses_to_overwrite_an_intervening_manual_transition() {
    // The candidate mutates production, then an operator transition lands before
    // rollback. The rollback must present only the original and own-candidate
    // generations, so the serial check refuses the operator generation.
    let fixture = Fixture::new();
    fs::write(fixture.root.join("listen"), active_listen(&fixture.root)).unwrap();
    fs::write(fixture.root.join("mode"), "intervene-after-candidate").unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1), "{}", lossy(&output.stdout));
    let active: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("active.json")).unwrap()).unwrap();
    assert_eq!(active["slot"], "b", "operator transition was overwritten");
    assert!(fs::read_to_string(fixture.root.join("bin/llmux-server-b"))
        .unwrap()
        .contains("operator"));
    let state = fixture.state();
    assert_eq!(state["failure"]["recovery"], "failed");
    let calls = fixture.deploy_calls();
    let rollback_calls = calls
        .lines()
        .filter(|line| line.contains("rollback"))
        .count();
    assert_eq!(rollback_calls, 1, "rollback must be attempted exactly once");
    let rollback_call = calls
        .lines()
        .find(|line| line.contains("rollback"))
        .unwrap();
    assert!(
        rollback_call.contains("--expected-active-slot a"),
        "rollback must present the original generation"
    );
    assert!(
        rollback_call.contains("--expected-active-alt-slot b"),
        "rollback must also accept the agent's own candidate generation"
    );
}

#[test]
fn retry_after_a_healthy_operator_config_change_recaptures_the_rollback_pair() {
    // An attempt fails while the previous build stays healthy (not_needed). The
    // operator then deploys a new config to the same slot. The retry must recapture
    // the rollback pair from the operator's generation, not the pre-operator one.
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "fail").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(fixture.state()["failure"]["recovery"], "not_needed");
    replace_file_atomically(&fixture.root.join("llmux-a.toml"), "# operator config v2\n");
    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(fixture.root.join("mode"), "break").unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(1));
    let rollback_config = fs::read_to_string(fixture.root.join("rollback/llmux.toml")).unwrap();
    assert_eq!(
        rollback_config, "# operator config v2\n",
        "rollback pair is stale"
    );
    assert_eq!(fixture.state()["failure"]["recovery"], "recovered");
    assert_eq!(
        fs::read_to_string(fixture.root.join("llmux-a.toml")).unwrap(),
        "# operator config v2\n",
        "restored active config is stale"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("build")).unwrap(),
        fixture.old
    );
}

#[test]
fn retry_after_a_recovered_operator_config_change_recaptures_the_rollback_pair() {
    // A rollback can recover the old healthy build. If the operator then replaces
    // the active config atomically, a later retry of the same candidate must still
    // capture that newer operator state instead of retaining the pre-operator pair.
    let fixture = Fixture::new();
    fs::write(fixture.root.join("mode"), "break").unwrap();
    let first = fixture.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(fixture.state()["failure"]["recovery"], "recovered");
    replace_file_atomically(
        &fixture.root.join("llmux-a.toml"),
        "# operator config after recovery\n",
    );
    let state_path = fixture.root.join("autodeploy-state.json");
    let mut state = fixture.state();
    state["failure"]["next_attempt_epoch"] = json!(0);
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let second = fixture.run();
    assert_eq!(second.status.code(), Some(1));
    let rollback_config = fs::read_to_string(fixture.root.join("rollback/llmux.toml")).unwrap();
    assert_eq!(
        rollback_config, "# operator config after recovery\n",
        "rollback pair is stale after recovered retry"
    );
    assert_eq!(fixture.state()["failure"]["recovery"], "recovered");
    assert_eq!(
        fs::read_to_string(fixture.root.join("llmux-a.toml")).unwrap(),
        "# operator config after recovery\n",
        "restored active config is stale after recovered retry"
    );
}

fn replace_file_atomically(path: &Path, contents: &str) {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents).unwrap();
    fs::rename(&temporary, path).unwrap();
}

fn active_listen(root: &Path) -> String {
    let active: Value =
        serde_json::from_slice(&fs::read(root.join("active.json")).unwrap()).unwrap();
    active["listen"].as_str().unwrap().to_owned()
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn the_release_packages_and_installs_the_retired_credential_declaration() {
    // The packager and the autodeploy validator are two independent lists.
    // The guard reads the declaration from bin/ and proves its released hash,
    // so a release without it either ships nothing the guard can read or
    // rejects a tarball that carries it.
    let packaging = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/scripts/package-arm64-release.py"),
    )
    .unwrap();
    assert!(
        packaging.contains("\"retire-credentials.toml\""),
        "package-arm64-release.py must package retire-credentials.toml"
    );
    let autodeploy =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/autodeploy.rs"))
            .unwrap();
    assert!(
        autodeploy.contains("\"retire-credentials.toml\""),
        "autodeploy must install and hash retire-credentials.toml"
    );
}

#[test]
fn arm64_release_packages_and_manifests_the_discovery_units() {
    // The unit files are operational inputs as much as the binaries are.
    // They must be inside the tarball and covered by latest.json, or the
    // autodeploy repair path has no trusted bytes to install.
    let packaging = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/scripts/package-arm64-release.py"),
    )
    .unwrap();
    for unit in RELEASE_SYSTEMD_UNITS {
        assert!(
            packaging.contains(&format!("\"{unit}\"")),
            "package-arm64-release.py must package {unit}"
        );
    }
    assert!(
        packaging.contains("systemd_files"),
        "the inner release manifest must carry systemd unit hashes"
    );
    let publish = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/scripts/publish-autodeploy-release.sh"),
    )
    .unwrap();
    assert!(
        publish.contains("systemd_files"),
        "latest.json must propagate the systemd unit hashes"
    );
}

#[test]
fn pr289_arm64_release_ships_the_reload_command() {
    // The packager and the autodeploy validator are two independent lists.
    // Both must know llmux2-reload or one side either omits it from the
    // tarball or rejects a tarball that carries it.
    let packaging = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/scripts/package-arm64-release.py"),
    )
    .unwrap();
    assert!(
        packaging.contains("\"llmux2-reload\""),
        "package-arm64-release.py must package llmux2-reload"
    );
    let autodeploy =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/autodeploy.rs"))
            .unwrap();
    assert!(
        autodeploy.contains("\"llmux2-reload\""),
        "autodeploy must accept and install llmux2-reload"
    );
}

/// A release whose repository no longer carries the retire declaration: the
/// documented way a completed retirement ends. The packager omits the file, so
/// this rebuilds the fixture's package, tarball and manifest the same way.
fn release_without_the_retire_declaration(fixture: &Fixture) {
    let package = fixture
        .root
        .join("package-src")
        .join(format!("llmux2-{}-aarch64-linux-gnu", fixture.target));
    fs::remove_file(package.join("retire-credentials.toml")).unwrap();
    let tarball = fixture.root.join("release.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(package.parent().unwrap())
        .arg(format!("llmux2-{}-aarch64-linux-gnu", fixture.target))
        .status()
        .unwrap();
    assert!(status.success());
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("latest.json")).unwrap()).unwrap();
    manifest["files"]
        .as_array_mut()
        .unwrap()
        .retain(|file| file["name"].as_str() != Some("retire-credentials.toml"));
    manifest["tarball"]["sha256"] = json!(sha256(&tarball));
    manifest["tarball"]["size"] = json!(fs::metadata(&tarball).unwrap().len());
    fs::write(
        fixture.root.join("latest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

/// The declaration is the one optional release file: a release that has
/// cleared the entry must validate and install, and the copy the previous
/// release left behind must leave with the code that read it. Every other file
/// stays required and is installed from the released bytes.
#[test]
fn a_release_without_the_retire_declaration_installs_and_clears_it() {
    let fixture = Fixture::new_nondefault_root();
    // Model the box after the completed retirement: the previous release
    // installed the declaration and its sidecar.
    fs::write(
        fixture.root.join("bin/retire-credentials.toml"),
        "schema_version = 1\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("bin/retire-credentials.toml.sha256"),
        "an older hash\n",
    )
    .unwrap();
    release_without_the_retire_declaration(&fixture);
    fs::write(fixture.root.join("build"), &fixture.target).unwrap();

    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    assert!(
        !fixture.root.join("bin/retire-credentials.toml").exists(),
        "the installed declaration outlived the release that cleared the entry"
    );
    assert!(
        !fixture
            .root
            .join("bin/retire-credentials.toml.sha256")
            .exists(),
        "the installed sidecar outlived the release that cleared the entry"
    );
    let package = fixture
        .root
        .join("package-src")
        .join(format!("llmux2-{}-aarch64-linux-gnu", fixture.target));
    for name in RELEASE_FILES {
        if name == "retire-credentials.toml" {
            continue;
        }
        let installed = fixture.root.join("bin").join(name);
        assert!(installed.is_file(), "{name} must still be installed");
        assert_eq!(
            sha256(&installed),
            sha256(&package.join(name)),
            "{name} must be installed from the released bytes"
        );
    }
    assert_eq!(
        fixture.deploy_calls(),
        "",
        "completing the tool installation must not repeat the slot transition"
    );
}

/// The optional rule does not weaken a release that still carries the
/// declaration: it installs and publishes its released hash exactly as before.
#[test]
fn a_release_with_the_retire_declaration_still_installs_it() {
    let fixture = Fixture::new_nondefault_root();
    fs::write(fixture.root.join("build"), &fixture.target).unwrap();

    let output = fixture.run();
    assert_eq!(output.status.code(), Some(0), "{}", lossy(&output.stderr));
    let package = fixture
        .root
        .join("package-src")
        .join(format!("llmux2-{}-aarch64-linux-gnu", fixture.target));
    let declaration = fixture.root.join("bin/retire-credentials.toml");
    assert!(
        declaration.is_file(),
        "a release that carries the declaration must install it"
    );
    assert_eq!(
        sha256(&declaration),
        sha256(&package.join("retire-credentials.toml")),
        "the installed declaration must be the released bytes"
    );
    let sidecar = fixture.root.join("bin/retire-credentials.toml.sha256");
    assert_eq!(
        fs::read_to_string(&sidecar).unwrap().trim(),
        sha256(&declaration),
        "the install publishes the hash of the bytes it installed"
    );
    assert_eq!(
        fixture.deploy_calls(),
        "",
        "completing the tool installation must not repeat the slot transition"
    );
}
