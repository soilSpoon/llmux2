//! Pull-based production deployment agent for trusted `main` release candidates.
//!
//! The host deliberately receives no GitHub credential and no new inbound access. It
//! polls public GitHub metadata, verifies that the candidate came from the trusted
//! workflow on `main`, validates the exact artifact bits, then delegates the slot
//! transition to the existing `llmux2-deploy` serial path.

use crate::{address_parts, atomic_write, host::socket_address, scoped_address_parts, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DEFAULT_REPO: &str = "soilSpoon/llmux2";
const DEFAULT_TAG: &str = "main-autodeploy";
const REQUIRED_CHECKS: [&str; 4] = ["check", "coverage", "advisories", "tlc"];
const EXPECTED_WORKFLOW: &str = ".github/workflows/deploy-release.yml";
const RELEASE_FILES: [&str; 17] = [
    "llmux-server",
    "llmux-import",
    "llmux2-deploy",
    "llmux2-guard",
    "llmux2-probe",
    "llmux2-alert",
    "llmux2-autodeploy",
    "llmux2-reload",
    // The prune wrapper is guarded by a startup self-hash, so it ships with
    // the binaries and is installed where the prune unit runs it.
    "llmux2-prune.sh",
    // The reviewed parked-legs list: the wrapper refuses a copy that does not
    // match its released hash, and the deploy inventory guard reads it to
    // accept the legs a regeneration left out on purpose.
    "parked-legs.toml",
    // The reviewed retire declaration: the guard refuses a copy that does not
    // match its released hash, and reads it to accept a whole credential's
    // supply leaving the candidate in one entry.
    "retire-credentials.toml",
    // The export filter's rules: `llmux2-deploy export-filter` reads them from
    // bin/, so a site's producer step names no rules path.
    "export-filter.toml",
    // The regeneration rules a site installs at ~/llmux2/site-patch.toml. The
    // release ships a copy under bin/; the root file is the site's and is never
    // overwritten by a release.
    "site-patch.toml",
    // The only snapshot producer: the dump the prune drop-in runs, and the
    // drop-in a site installs on its own prune unit. Nothing starts them.
    "dump-omniroute.js",
    "refresh-export.conf",
    // The same producer read on the host, for a site whose container cannot be
    // asked: reads the database with the vendored APSW wheel named in
    // producer/HOST.md, and its drop-in records the host source. Nothing starts
    // them, and the container pair above stays until a site cuts over.
    "dump-omniroute.py",
    "refresh-export-host.conf",
];
/// Release files a release may omit. A completed retirement ends by clearing
/// the declaration from the repository: that release still validates and
/// installs, and the install clears the copy the previous release left, so the
/// retired credential's permission does not outlive the code that read it.
const OPTIONAL_RELEASE_FILES: [&str; 1] = ["retire-credentials.toml"];

fn optional_release_file(name: &str) -> bool {
    OPTIONAL_RELEASE_FILES.contains(&name)
}

/// Release files whose released hash a run proves against a sidecar beside
/// them: the wrapper before it runs anything, and the two lists the guard reads
/// to decide which removals a deploy may accept.
const HASH_SIDECARS: [&str; 3] = [
    "llmux2-prune.sh",
    "parked-legs.toml",
    "retire-credentials.toml",
];
const RELEASE_SYSTEMD_UNITS: [&str; 4] = [
    "llmux2-autodeploy.service",
    "llmux2-autodeploy.timer",
    "llmux2-discovery.service",
    "llmux2-discovery.timer",
];
const DISCOVERY_SYSTEMD_UNITS: [&str; 2] = ["llmux2-discovery.service", "llmux2-discovery.timer"];

#[derive(Debug, Clone)]
struct Options {
    root: PathBuf,
    repo: String,
    tag: String,
    canary: f64,
}

impl Default for Options {
    fn default() -> Self {
        let home = std::env::var_os("HOME").unwrap_or_default();
        Self {
            root: PathBuf::from(home).join("llmux2"),
            repo: DEFAULT_REPO.into(),
            tag: DEFAULT_TAG.into(),
            canary: 30.0,
        }
    }
}

fn usage() -> &'static str {
    "usage: llmux2-autodeploy [-h] [--root DIR] [--repo OWNER/REPO] [--release-tag TAG] [--canary SECONDS]"
}

fn parse(args: &[String]) -> std::result::Result<Action, String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(Action::Help);
    }
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let (flag, inline) = args[index]
            .split_once('=')
            .map_or((args[index].as_str(), None), |(flag, value)| {
                (flag, Some(value.to_owned()))
            });
        let value = |index: &mut usize, name: &str| -> std::result::Result<String, String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            *index += 1;
            args.get(*index)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match flag {
            "--root" => options.root = PathBuf::from(value(&mut index, flag)?),
            "--repo" => {
                let repo = value(&mut index, flag)?;
                if !repo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
                    || !repo.contains('/')
                {
                    return Err("--repo must be OWNER/REPO".into());
                }
                options.repo = repo;
            }
            "--release-tag" => {
                let tag = value(&mut index, flag)?;
                if tag.is_empty()
                    || !tag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                {
                    return Err(
                        "--release-tag must contain only letters, digits, dot, underscore or dash"
                            .into(),
                    );
                }
                options.tag = tag;
            }
            "--canary" => {
                let text = value(&mut index, flag)?;
                options.canary = text
                    .parse::<f64>()
                    .map_err(|_| "--canary must be nonnegative seconds".to_string())?;
                if !options.canary.is_finite() || options.canary < 0.0 || options.canary > 3600.0 {
                    return Err("--canary must be between 0 and 3600 seconds".into());
                }
            }
            _ => return Err(format!("unrecognized argument: {}", args[index])),
        }
        index += 1;
    }
    Ok(Action::Run(options))
}

enum Action {
    Help,
    Run(Options),
}

pub fn main_entry() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args) {
        Ok(Action::Help) => {
            println!(
                "{}\n\nPoll trusted main release candidates and deploy them through llmux2-deploy.",
                usage()
            );
            0
        }
        Ok(Action::Run(options)) => match execute(&options) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("ALERT llmux2-autodeploy: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("{}\nllmux2-autodeploy: error: {error}", usage());
            2
        }
    }
}

fn execute(options: &Options) -> Result<()> {
    check_dependencies()?;
    fs::create_dir_all(&options.root)?;
    fs::set_permissions(&options.root, fs::Permissions::from_mode(0o700))?;
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(options.root.join("autodeploy.lock"))?;
    lock.lock()?;

    let state_path = options.root.join("autodeploy-state.json");
    let mut state = read_state(&state_path);
    let protected_release = (state["failure"]["recovery"].as_str()
        == Some("installation_incomplete"))
    .then(|| state["failure"]["sha"].as_str())
    .flatten();
    prune_release_dirs(&options.root, 2, protected_release)?;
    clean_extract_dirs(&options.root.join("autodeploy-work"))?;

    let active = active_pair(&options.root)?;
    let generation = active_generation(&active)?;
    let before = health_build(&active.listen);

    if let Some(build) = before.build.as_deref() {
        println!("autodeploy: serving build {build} on slot {}", active.slot);
    } else {
        println!("autodeploy: serving build unknown on slot {}", active.slot);
    }

    let main = github_api(options, "/commits/main")?;
    let sha = string_field(&main, "sha", "main commit")?.to_owned();
    let current_main = before.ok && before.build.as_deref() == Some(sha.as_str());
    let failure_for_sha = state["failure"]["sha"].as_str() == Some(sha.as_str());
    let installation_incomplete =
        failure_for_sha && state["failure"]["recovery"].as_str() == Some("installation_incomplete");
    let release_dir = options.root.join("releases").join(&sha);
    let discovery_units_need_install = discovery_activation_supported(&options.root)
        && discovery_units_missing_or_stale(&release_dir);
    // The candidate manifest is fetched before the current-main shortcut because
    // a tool path that exists is not an installed release tool: the bytes must
    // match the released hash. A stale file otherwise survives every poll as
    // "already current".
    let Some((manifest, assets)) = fetch_candidate(options, &sha)? else {
        return Ok(());
    };
    let stale_tools = release_tools_that_do_not_match(&options.root, &manifest);
    let repair_release_tools = current_main
        && (!failure_for_sha || installation_incomplete)
        && (!stale_tools.is_empty() || discovery_units_need_install || installation_incomplete);
    // A serving build is not success while its release tools are incompletely installed.
    // Retry only that installation; do not repeat the slot transition. When the
    // staged release itself predates a newly added tool, fall through and stage
    // it again through the normal verified download path first.
    if current_main
        && installation_incomplete
        && !backoff_active(&state, &sha)
        && release_tools_staged(&release_dir, &manifest)
    {
        return complete_release_tool_installation(
            &options.root,
            &release_dir,
            &mut state,
            &state_path,
            &sha,
        );
    }
    // A preserved incomplete failure for this sha (candidate healthy but the serial
    // transition did not verify complete) must not be overwritten by the shortcut.
    // Likewise, an already-current gateway whose tool set is incomplete (for
    // example after the first upgrade carried a tool the prior agent did not
    // know) must continue through the verified release path instead of taking it.
    if current_main && !failure_for_sha && stale_tools.is_empty() && !discovery_units_need_install {
        state["last_deployed_sha"] = json!(sha);
        state["last_deployed_at"] = json!(now_epoch());
        state["failure"] = Value::Null;
        write_event(
            &mut state,
            "already_current",
            "serving build already matches main",
        );
        save_state(&state_path, &state)?;
        println!("autodeploy: already serving current main {sha}");
        return Ok(());
    }

    let baseline = before
        .build
        .as_deref()
        .filter(|build| is_sha(build))
        .or_else(|| {
            state["last_deployed_sha"]
                .as_str()
                .filter(|build| is_sha(build))
        })
        .map(str::to_owned);
    if let Some(baseline) = baseline.as_deref() {
        if baseline != sha {
            let compare = github_api(options, &format!("/compare/{baseline}...{sha}"))?;
            let status = compare["status"].as_str().unwrap_or("");
            if status != "ahead" && status != "identical" {
                return Err(format!(
                    "refusing out-of-order deployment: {sha} is {status} relative to serving/state baseline {baseline}"
                )
                .into());
            }
        }
    }

    match check_state(&github_api(
        options,
        &format!("/commits/{sha}/check-runs?per_page=100"),
    )?) {
        CheckState::Ready => println!("autodeploy: required checks passed for {sha}"),
        CheckState::Pending(names) => {
            println!(
                "autodeploy: waiting for checks for {sha}: {}",
                names.join(", ")
            );
            return Ok(());
        }
        CheckState::Failed(names) => {
            println!(
                "autodeploy: required checks not successful for {sha}: {}",
                names.join(", ")
            );
            return Ok(());
        }
    }

    if backoff_active(&state, &sha) {
        println!("autodeploy: backoff still active for {sha}");
        return Ok(());
    }

    let run_id = manifest["workflow_run_id"]
        .as_u64()
        .ok_or("manifest workflow_run_id is not an integer")?;
    let run = github_api(options, &format!("/actions/runs/{run_id}"))?;
    validate_workflow_run(&run, &sha)?;

    let tarball = manifest["tarball"]
        .as_object()
        .ok_or("manifest tarball is missing")?;
    let tar_name = tarball["name"]
        .as_str()
        .ok_or("manifest tarball name is missing")?;
    let tar_asset = assets
        .iter()
        .find(|asset| asset["name"].as_str() == Some(tar_name))
        .ok_or_else(|| format!("release asset {tar_name} is missing"))?;
    let tar_url = tar_asset["browser_download_url"]
        .as_str()
        .ok_or("tarball asset has no browser_download_url")?;

    let work = options.root.join("autodeploy-work");
    fs::create_dir_all(&work)?;
    fs::set_permissions(&work, fs::Permissions::from_mode(0o700))?;
    let download = work.join(tar_name);
    download_file(tar_url, &download)?;
    validate_tarball(&download, tarball)?;

    let extract = work.join(format!("extract-{sha}"));
    if extract.exists() {
        fs::remove_dir_all(&extract)?;
    }
    fs::create_dir_all(&extract)?;
    run_status(
        Command::new("tar")
            .arg("-xzf")
            .arg(&download)
            .arg("-C")
            .arg(&extract),
        "extract release tarball",
    )?;
    let package = extract.join(format!("llmux2-{sha}-aarch64-linux-gnu"));
    let release_dir = options.root.join("releases").join(&sha);
    let stage_result = stage_release(&package, &release_dir, &manifest);
    let extract_cleanup = fs::remove_dir_all(&extract);
    stage_result?;
    extract_cleanup?;
    prune_release_dirs(&options.root, 2, Some(&sha))?;

    if repair_release_tools {
        return complete_release_tool_installation(
            &options.root,
            &release_dir,
            &mut state,
            &state_path,
            &sha,
        );
    }

    // Only an uncertain recovery may retain the prior pair. A retry whose last
    // failure still had a verified healthy service (`not_needed`) or whose rollback
    // was verified (`recovered`) must capture the current active pair again, so an
    // operator's atomic config replacement is not undone by a stale rollback.
    let has_uncertain_recovery = state
        .get("failure")
        .is_some_and(|failure| !failure.is_null())
        && !matches!(
            state["failure"]["recovery"].as_str(),
            Some("not_needed" | "recovered")
        );
    let retain_known_good_rollback_pair = has_uncertain_recovery;
    let rollback = preserve_rollback_pair(&active, &before, retain_known_good_rollback_pair)?;
    let deploy_tool = release_dir.join("llmux2-deploy");
    let deploy_log = run_capture(&mut deployment_command(
        options,
        &deploy_tool,
        &release_dir.join("llmux-server"),
        &active.config,
        options.canary,
        &generation,
        None,
    ));
    let after = health_build(&active.listen);
    match deploy_log {
        Ok(output) => {
            if after.ok && after.build.as_deref() == Some(sha.as_str()) {
                if let Err(error) = install_release_tools(&options.root, &release_dir) {
                    let message = format!("release tool installation failed: {error}");
                    record_failure(&mut state, &sha, &message, Recovery::InstallationIncomplete);
                    save_state(&state_path, &state)?;
                    return Err(message.into());
                }
                state["last_deployed_sha"] = json!(sha);
                state["last_deployed_at"] = json!(now_epoch());
                state["failure"] = Value::Null;
                write_event(
                    &mut state,
                    "deployed",
                    &format!("deployed {sha}; rollback pair {}", rollback.display()),
                );
                save_state(&state_path, &state)?;
                println!(
                    "autodeploy: deployed and verified {sha}; stdout tail: {}",
                    tail(&String::from_utf8_lossy(&output.stdout), 500)
                );
                return Ok(());
            }
            let error = format!(
                "deployment command succeeded but serving verification failed: health={} build={:?}, expected {sha}",
                after.ok, after.build
            );
            let recovered = attempt_rollback(
                options,
                &deploy_tool,
                &rollback,
                &before,
                &mut state,
                &generation,
                &release_dir.join("llmux-server"),
            );
            record_failure(&mut state, &sha, &error, recovered);
            save_state(&state_path, &state)?;
            Err(error.into())
        }
        Err(error) => {
            // A non-zero deploy exit is the serial path's "not verified complete"
            // signal: `Deployment::deploy` returns success only after active.json plus
            // enable/disable all succeed (deploy/src/lib.rs). Never turn candidate
            // health alone into success, or a post-active config failure is masked.
            let recovery = if after.ok && after.build.as_deref() == Some(sha.as_str()) {
                // Candidate is serving, but the transition reported an error after
                // writing active.json (e.g. enable/disable failed). Do not roll back a
                // healthy candidate and do not clear the failure; surface the
                // incomplete deployment so the next poll keeps the failure.
                Recovery::Incomplete
            } else if after.ok && before.build.is_some() && after.build == before.build {
                Recovery::NotNeeded
            } else {
                attempt_rollback(
                    options,
                    &deploy_tool,
                    &rollback,
                    &before,
                    &mut state,
                    &generation,
                    &release_dir.join("llmux-server"),
                )
            };
            let message = format!(
                "deployment failed: {}; recovery: {}",
                error,
                recovery.describe()
            );
            record_failure(&mut state, &sha, &message, recovery);
            save_state(&state_path, &state)?;
            Err(message.into())
        }
    }
}

fn fetch_candidate(options: &Options, sha: &str) -> Result<Option<(Value, Vec<Value>)>> {
    let release = match github_api_optional(options, &format!("/releases/tags/{}", options.tag))? {
        Some(release) => release,
        None => {
            println!("autodeploy: release tag {} does not exist yet", options.tag);
            return Ok(None);
        }
    };
    let assets = release["assets"].as_array().cloned().unwrap_or_default();
    let Some(latest_asset) = assets
        .iter()
        .find(|asset| asset["name"].as_str() == Some("latest.json"))
    else {
        println!("autodeploy: no latest.json candidate is published yet");
        return Ok(None);
    };
    let latest_url = latest_asset["browser_download_url"]
        .as_str()
        .ok_or("latest.json asset has no browser_download_url")?
        .to_owned();
    let latest_bytes = download_bytes(&latest_url, 1024 * 1024)?;
    let manifest: Value = serde_json::from_slice(&latest_bytes)?;
    if manifest["commit_sha"].as_str() != Some(sha) {
        println!(
            "autodeploy: candidate {:?} is not current main {sha}; build is pending or out of date",
            manifest["commit_sha"].as_str()
        );
        return Ok(None);
    }
    validate_manifest(&manifest, sha)?;
    Ok(Some((manifest, assets)))
}

fn check_dependencies() -> Result<()> {
    for command in ["curl", "tar", "sha256sum"] {
        let status = Command::new(command)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !matches!(status, Ok(status) if status.success()) {
            return Err(format!("required host command `{command}` is unavailable").into());
        }
    }
    Ok(())
}

#[derive(Debug)]
struct ActiveGeneration {
    slot: String,
    binary_sha256: String,
    config_sha256: String,
}

fn active_generation(active: &ActivePair) -> Result<ActiveGeneration> {
    Ok(ActiveGeneration {
        slot: active.slot.clone(),
        binary_sha256: sha256sum(&active.binary)?,
        config_sha256: sha256sum(&active.config)?,
    })
}

fn deployment_command(
    options: &Options,
    deploy_tool: &Path,
    binary: &Path,
    config: &Path,
    canary: f64,
    expected: &ActiveGeneration,
    expected_alternate: Option<&ActiveGeneration>,
) -> Command {
    let mut command = Command::new(deploy_tool);
    command
        .arg("deploy")
        .arg("--binary")
        .arg(binary)
        .arg("--config")
        .arg(config)
        .arg("--canary")
        .arg(canary.to_string())
        .arg("--expected-active-slot")
        .arg(&expected.slot)
        .arg("--expected-active-binary-sha256")
        .arg(&expected.binary_sha256)
        .arg("--expected-active-config-sha256")
        .arg(&expected.config_sha256);
    if let Some(alternate) = expected_alternate {
        command
            .arg("--expected-active-alt-slot")
            .arg(&alternate.slot)
            .arg("--expected-active-alt-binary-sha256")
            .arg(&alternate.binary_sha256)
            .arg("--expected-active-alt-config-sha256")
            .arg(&alternate.config_sha256);
    }
    command.env("LLMUX2_OPS_ROOT", &options.root);
    command
}

#[derive(Debug)]
struct ActivePair {
    slot: String,
    listen: String,
    config: PathBuf,
    binary: PathBuf,
}

fn active_pair(root: &Path) -> Result<ActivePair> {
    let record: Value = serde_json::from_slice(&fs::read(root.join("active.json"))?)?;
    let slot = record["slot"]
        .as_str()
        .filter(|slot| matches!(*slot, "a" | "b"))
        .ok_or("active.json does not record slot a or b")?
        .to_owned();
    let listen = record["listen"]
        .as_str()
        .ok_or("active.json does not record listen")?
        .to_owned();
    address_parts(&listen)?;
    let config = root.join(format!("llmux-{slot}.toml"));
    let binary = root.join(format!("bin/llmux-server-{slot}"));
    if !config.is_file() {
        return Err(format!("active slot config {} is missing", config.display()).into());
    }
    if !binary.is_file() {
        return Err(format!("active slot binary {} is missing", binary.display()).into());
    }
    Ok(ActivePair {
        slot,
        listen,
        config,
        binary,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HealthBuild {
    ok: bool,
    build: Option<String>,
}

fn health_build(listen: &str) -> HealthBuild {
    health_build_result(listen).unwrap_or(HealthBuild {
        ok: false,
        build: None,
    })
}

fn listen_socket_address(listen: &str) -> Result<SocketAddr> {
    let (host, scope, port) = scoped_address_parts(listen)?;
    let port = u16::try_from(port).map_err(|_| "Port out of range 0-65535")?;
    Ok(socket_address(host, port, scope)?)
}

fn health_build_result(listen: &str) -> Result<HealthBuild> {
    let addr = listen_socket_address(listen)?;
    let timeout = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET /healthz HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|part| part.parse::<u16>().ok())
        .unwrap_or(0);
    let mut build = None;
    for _ in 0..100 {
        line.clear();
        Read::by_ref(&mut reader).take(65537).read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("x-llmux-build") {
                build = Some(value.trim().to_owned());
            }
        }
    }
    Ok(HealthBuild {
        ok: status == 200,
        build,
    })
}

fn github_api(options: &Options, path: &str) -> Result<Value> {
    github_api_optional(options, path)?
        .ok_or_else(|| format!("GitHub API returned 404 for {path}").into())
}

fn github_api_optional(options: &Options, path: &str) -> Result<Option<Value>> {
    let url = format!("https://api.github.com/repos/{}{}", options.repo, path);
    let (status, body) = curl_text(&url, true)?;
    if status == 404 {
        return Ok(None);
    }
    if status != 200 {
        return Err(format!("GitHub API {path} returned HTTP {status}").into());
    }
    Ok(Some(serde_json::from_slice(&body)?))
}

fn curl_text(url: &str, github: bool) -> Result<(u16, Vec<u8>)> {
    let marker = "\n__LLMUX2_HTTP_STATUS__:%{http_code}";
    let mut command = Command::new("curl");
    command
        .arg("-sS")
        .arg("--max-time")
        .arg("30")
        .arg("--retry")
        .arg("2")
        .arg("-H")
        .arg("User-Agent: llmux2-autodeploy")
        .arg("-w")
        .arg(marker);
    if github {
        command
            .arg("-H")
            .arg("Accept: application/vnd.github+json")
            .arg("-H")
            .arg("X-GitHub-Api-Version: 2022-11-28");
    }
    command.arg(url);
    let output = run_capture(&mut command)?;
    let text = String::from_utf8(output.stdout)?;
    let (body, status) = text
        .rsplit_once("\n__LLMUX2_HTTP_STATUS__:")
        .ok_or("curl did not emit an HTTP status marker")?;
    let status = status.trim().parse::<u16>()?;
    Ok((status, body.as_bytes().to_vec()))
}

fn download_bytes(url: &str, cap: usize) -> Result<Vec<u8>> {
    let output = run_capture(
        Command::new("curl")
            .arg("-fsSL")
            .arg("--max-time")
            .arg("60")
            .arg("--retry")
            .arg("2")
            .arg("-H")
            .arg("User-Agent: llmux2-autodeploy")
            .arg(url),
    )?;
    if output.stdout.len() > cap {
        return Err(format!("download exceeds {cap} byte cap").into());
    }
    Ok(output.stdout)
}

fn download_file(url: &str, path: &Path) -> Result<()> {
    atomic_write(
        path,
        |output| {
            let mut command = Command::new("curl")
                .arg("-fsSL")
                .arg("--max-time")
                .arg("600")
                .arg("--retry")
                .arg("2")
                .arg("-H")
                .arg("User-Agent: llmux2-autodeploy")
                .arg(url)
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            let mut stdout = command
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("curl stdout missing"))?;
            let mut total = 0_u64;
            let mut block = [0_u8; 65536];
            loop {
                let count = stdout.read(&mut block)?;
                if count == 0 {
                    break;
                }
                total += count as u64;
                if total > 512 * 1024 * 1024 {
                    let _ = command.kill();
                    return Err(io::Error::other("download exceeds 512 MiB cap"));
                }
                output.write_all(&block[..count])?;
            }
            let status = command.wait()?;
            if !status.success() {
                return Err(io::Error::other("curl download failed"));
            }
            Ok(())
        },
        0o600,
    )?;
    Ok(())
}

fn clean_extract_dirs(work: &Path) -> Result<()> {
    let entries = match fs::read_dir(work) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir()
            && name.starts_with("extract-")
            && is_sha(&name["extract-".len()..])
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn prune_release_dirs(root: &Path, keep: usize, protect: Option<&str>) -> Result<()> {
    let releases = root.join("releases");
    let entries = match fs::read_dir(&releases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() && is_sha(&name) {
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            dirs.push((entry.path(), name, modified));
        }
    }
    dirs.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    let has_protected =
        protect.is_some_and(|protected| dirs.iter().any(|(_, name, _)| name.as_str() == protected));
    let ordinary_keep = if has_protected {
        keep.saturating_sub(1)
    } else {
        keep
    };
    let mut ordinary_kept = 0_usize;
    for (path, name, _) in dirs {
        if Some(name.as_str()) == protect {
            continue;
        }
        if ordinary_kept >= ordinary_keep {
            fs::remove_dir_all(path)?;
        } else {
            ordinary_kept += 1;
        }
    }
    Ok(())
}

fn validate_tarball(path: &Path, tarball: &serde_json::Map<String, Value>) -> Result<()> {
    let expected_sha = tarball["sha256"]
        .as_str()
        .ok_or("manifest tarball sha256 is missing")?;
    let expected_size = tarball["size"]
        .as_u64()
        .ok_or("manifest tarball size is missing")?;
    let actual_size = fs::metadata(path)?.len();
    if actual_size != expected_size {
        return Err(
            format!("tarball size mismatch: expected {expected_size}, got {actual_size}").into(),
        );
    }
    let actual_sha = sha256sum(path)?;
    if actual_sha != expected_sha {
        return Err("tarball sha256 mismatch".into());
    }
    Ok(())
}

fn sha256sum(path: &Path) -> Result<String> {
    let output = run_capture(Command::new("sha256sum").arg(path))?;
    String::from_utf8(output.stdout)?
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "sha256sum produced no digest".into())
}

fn stage_release(package: &Path, release_dir: &Path, manifest: &Value) -> Result<()> {
    if !package.is_dir() {
        return Err(format!("release package {} is missing", package.display()).into());
    }
    let files = manifest["files"]
        .as_array()
        .ok_or("manifest files list is missing")?;
    let mut expected = BTreeMap::new();
    for file in files {
        let name = file["name"]
            .as_str()
            .ok_or("manifest file entry lacks name")?;
        let sha = file["sha256"]
            .as_str()
            .ok_or("manifest file entry lacks sha256")?;
        if !is_hex_sha256(sha) {
            return Err(format!("manifest sha256 for {name} is invalid").into());
        }
        expected.insert(name.to_owned(), sha.to_owned());
    }
    for required in RELEASE_FILES {
        // The retire declaration is the one optional file: a release that
        // clears the entry is the normal end of a completed retirement.
        if optional_release_file(required) {
            continue;
        }
        if !expected.contains_key(required) {
            return Err(format!("manifest does not include {required}").into());
        }
    }
    let systemd_files = manifest["systemd_files"]
        .as_array()
        .ok_or("manifest systemd_files list is missing")?;
    let mut expected_systemd = BTreeMap::new();
    for file in systemd_files {
        let name = file["name"]
            .as_str()
            .ok_or("manifest systemd file entry lacks name")?;
        let sha = file["sha256"]
            .as_str()
            .ok_or("manifest systemd file entry lacks sha256")?;
        if !is_hex_sha256(sha) {
            return Err(format!("manifest sha256 for systemd unit {name} is invalid").into());
        }
        expected_systemd.insert(name.to_owned(), sha.to_owned());
    }
    for required in RELEASE_SYSTEMD_UNITS {
        if !expected_systemd.contains_key(required) {
            return Err(format!("manifest does not include systemd unit {required}").into());
        }
    }
    fs::create_dir_all(release_dir)?;
    fs::set_permissions(release_dir, fs::Permissions::from_mode(0o700))?;
    for (name, sha) in expected {
        if !RELEASE_FILES.contains(&name.as_str()) {
            continue;
        }
        let source = package.join(&name);
        if sha256sum(&source)? != sha {
            return Err(format!("extracted {name} sha256 mismatch").into());
        }
        let target = release_dir.join(&name);
        let mut input = File::open(&source)?;
        atomic_write(
            &target,
            |output| io::copy(&mut input, output).map(|_| ()),
            0o700,
        )?;
    }
    let package_systemd = package.join("systemd");
    let release_systemd = release_dir.join("systemd");
    fs::create_dir_all(&release_systemd)?;
    fs::set_permissions(&release_systemd, fs::Permissions::from_mode(0o700))?;
    for (name, sha) in expected_systemd {
        if !RELEASE_SYSTEMD_UNITS.contains(&name.as_str()) {
            continue;
        }
        let source = package_systemd.join(&name);
        if sha256sum(&source)? != sha {
            return Err(format!("extracted systemd unit {name} sha256 mismatch").into());
        }
        let target = release_systemd.join(&name);
        let mut input = File::open(&source)?;
        atomic_write(
            &target,
            |output| io::copy(&mut input, output).map(|_| ()),
            0o600,
        )?;
    }
    let version = run_capture(Command::new(release_dir.join("llmux-server")).arg("--version"))?;
    let version_text = String::from_utf8_lossy(&version.stdout);
    let sha = manifest["commit_sha"].as_str().unwrap_or_default();
    if !version_text.contains(sha) {
        return Err(format!(
            "staged llmux-server --version does not contain {sha}: {}",
            version_text.trim()
        )
        .into());
    }
    println!(
        "autodeploy: staged verified release in {}",
        release_dir.display()
    );
    Ok(())
}

fn preserve_rollback_pair(
    active: &ActivePair,
    before: &HealthBuild,
    retain_existing: bool,
) -> Result<PathBuf> {
    let stamp = now_epoch();
    let dir = active
        .config
        .parent()
        .unwrap_or(Path::new("."))
        .join("rollback");
    let existing_record = fs::read(dir.join("rollback.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if retain_existing {
        if existing_record.is_some()
            && dir.join("llmux-server").is_file()
            && dir.join("llmux.toml").is_file()
        {
            return Ok(dir);
        }
        return Err("cannot retain known-good rollback pair for uncertain recovery retry".into());
    }
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    hardlink_or_copy(&active.binary, &dir.join("llmux-server"), 0o700)?;
    hardlink_or_copy(&active.config, &dir.join("llmux.toml"), 0o600)?;
    let record = json!({
        "slot": active.slot.clone(),
        "listen": active.listen.clone(),
        "build": before.build.clone(),
        "healthy": before.ok,
        "captured_at": stamp,
    });
    let record_bytes = serde_json::to_vec_pretty(&record)
        .map_err(|error| io::Error::other(format!("serialize rollback record: {error}")))?;
    atomic_write(
        &dir.join("rollback.json"),
        |output| output.write_all(&record_bytes),
        0o600,
    )?;
    Ok(dir)
}

fn hardlink_or_copy(source: &Path, target: &Path, mode: u32) -> Result<()> {
    if target.exists() {
        fs::remove_file(target)?;
    }
    match fs::hard_link(source, target) {
        Ok(()) => {}
        Err(_) => {
            fs::copy(source, target)?;
        }
    }
    fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    NotNeeded,
    Recovered,
    Failed,
    Incomplete,
    InstallationIncomplete,
}

impl Recovery {
    fn key(self) -> &'static str {
        match self {
            Recovery::NotNeeded => "not_needed",
            Recovery::Recovered => "recovered",
            Recovery::Failed => "failed",
            Recovery::Incomplete => "incomplete",
            Recovery::InstallationIncomplete => "installation_incomplete",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Recovery::NotNeeded => "not needed; previous build is still serving",
            Recovery::Recovered => "previous binary/config restored and health verified",
            Recovery::Failed => "rollback attempted but verification failed",
            Recovery::Incomplete => {
                "candidate is serving but the transition did not verify complete (enable/disable or post-active bookkeeping failed); operator inspection required"
            }
            Recovery::InstallationIncomplete => {
                "candidate is serving but release-tool installation is incomplete; retry installation before marking current"
            }
        }
    }
}

fn attempt_rollback(
    options: &Options,
    deploy_tool: &Path,
    rollback: &Path,
    before: &HealthBuild,
    state: &mut Value,
    original_generation: &ActiveGeneration,
    candidate_binary: &Path,
) -> Recovery {
    // Never re-baseline on an active generation read after our own transition.
    // The serial deploy re-checks both known-safe states while holding deploy.lock.
    let candidate_sha256 = match sha256sum(candidate_binary) {
        Ok(sha) => sha,
        Err(_) => {
            write_event(
                state,
                "rollback_failed",
                "candidate generation unreadable before rollback",
            );
            return Recovery::Failed;
        }
    };
    let original_slot = original_generation.slot.as_str();
    let own_candidate = ActiveGeneration {
        slot: if original_slot == "a" {
            "b".into()
        } else {
            "a".into()
        },
        binary_sha256: candidate_sha256,
        config_sha256: original_generation.config_sha256.clone(),
    };
    let result = run_capture(&mut deployment_command(
        options,
        deploy_tool,
        &rollback.join("llmux-server"),
        &rollback.join("llmux.toml"),
        0.0,
        original_generation,
        Some(&own_candidate),
    ));
    let Ok(_) = result else {
        write_event(state, "rollback_failed", "rollback command failed");
        return Recovery::Failed;
    };
    let active = match active_pair(&options.root) {
        Ok(active) => active,
        Err(_) => {
            write_event(
                state,
                "rollback_failed",
                "active record unreadable after rollback",
            );
            return Recovery::Failed;
        }
    };
    let health = health_build(&active.listen);
    let saved_build = fs::read(rollback.join("rollback.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|record| record["build"].as_str().map(str::to_owned));
    let previous_build = saved_build.or_else(|| before.build.clone());
    let verified = health.ok
        && previous_build
            .as_deref()
            .is_none_or(|old| health.build.as_deref() == Some(old));
    if verified {
        write_event(
            state,
            "rollback_recovered",
            "previous binary/config restored",
        );
        Recovery::Recovered
    } else {
        write_event(
            state,
            "rollback_failed",
            "rollback health/build verification failed",
        );
        Recovery::Failed
    }
}

fn released_tool_hashes(manifest: &Value) -> BTreeMap<&str, &str> {
    manifest["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            let name = file["name"].as_str()?;
            let sha = file["sha256"].as_str()?;
            RELEASE_FILES.contains(&name).then_some((name, sha))
        })
        .collect()
}

/// Every installed release tool must exist *and* hold the bytes the verified
/// manifest released. Existence alone let an older wrapper or binary stay on
/// the box while the agent reported "already current".
fn release_tools_that_do_not_match(root: &Path, manifest: &Value) -> Vec<&'static str> {
    let expected = released_tool_hashes(manifest);
    let mut stale = Vec::new();
    for name in RELEASE_FILES {
        let Some(expected_sha) = expected.get(name) else {
            // A release that omits the optional declaration still has to clear
            // the installed copy; absent from both is a complete installation.
            if optional_release_file(name) && !root.join("bin").join(name).exists() {
                continue;
            }
            stale.push(name);
            continue;
        };
        let installed = root.join("bin").join(name);
        let bytes_match =
            crate::file_sha256(&installed).is_ok_and(|actual| actual == *expected_sha);
        // The prune wrapper and the parked list refuse to run when their
        // sidecar names other bytes, so an absent or stale sidecar is an
        // incomplete installation too.
        let sidecar_matches =
            !HASH_SIDECARS.contains(&name) || sidecar_matches(root, name, expected_sha);
        if !bytes_match || !sidecar_matches {
            stale.push(name);
        }
    }
    stale
}

fn sidecar_matches(root: &Path, name: &str, expected_sha: &str) -> bool {
    fs::read_to_string(root.join("bin").join(format!("{name}.sha256")))
        .map(|sidecar| sidecar.trim() == expected_sha)
        .unwrap_or(false)
}

fn user_systemd_dir() -> Result<PathBuf> {
    let home =
        std::env::var_os("HOME").ok_or("HOME is not set for the user-systemd installation")?;
    if home.is_empty() {
        return Err("HOME is empty for the user-systemd installation".into());
    }
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn discovery_activation_supported(root: &Path) -> bool {
    canonical_or_original(root) == canonical_or_original(&Options::default().root)
}

fn expected_discovery_activation(release_dir: &Path) -> Option<Vec<u8>> {
    let mut expected = Vec::new();
    for name in DISCOVERY_SYSTEMD_UNITS {
        expected.extend_from_slice(name.as_bytes());
        expected.push(0);
        expected.extend_from_slice(&fs::read(release_dir.join("systemd").join(name)).ok()?);
        expected.push(0);
    }
    Some(expected)
}

fn discovery_activation_marker(target_dir: &Path) -> PathBuf {
    target_dir.join(".llmux2-discovery-activated")
}

fn discovery_units_missing_or_stale(release_dir: &Path) -> bool {
    let Ok(target_dir) = user_systemd_dir() else {
        return true;
    };
    let Some(expected_activation) = expected_discovery_activation(release_dir) else {
        return true;
    };
    DISCOVERY_SYSTEMD_UNITS.into_iter().any(|name| {
        let source = release_dir.join("systemd").join(name);
        let target = target_dir.join(name);
        match (fs::read(&source), fs::read(&target)) {
            (Ok(expected), Ok(actual)) => expected != actual,
            _ => true,
        }
    }) || fs::read(discovery_activation_marker(&target_dir)).ok() != Some(expected_activation)
}

fn release_tools_staged(release_dir: &Path, manifest: &Value) -> bool {
    let expected_tools = released_tool_hashes(manifest);
    let expected_systemd: BTreeMap<&str, &str> = manifest["systemd_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            let name = file["name"].as_str()?;
            let sha = file["sha256"].as_str()?;
            RELEASE_SYSTEMD_UNITS.contains(&name).then_some((name, sha))
        })
        .collect();
    RELEASE_FILES
        .into_iter()
        .all(|name| match expected_tools.get(name) {
            Some(sha) => {
                crate::file_sha256(&release_dir.join(name)).is_ok_and(|actual| actual == *sha)
            }
            None => optional_release_file(name),
        })
        && RELEASE_SYSTEMD_UNITS.into_iter().all(|name| {
            expected_systemd.get(name).is_some_and(|sha| {
                crate::file_sha256(&release_dir.join("systemd").join(name))
                    .is_ok_and(|actual| actual == *sha)
            })
        })
}

fn complete_release_tool_installation(
    root: &Path,
    release_dir: &Path,
    state: &mut Value,
    state_path: &Path,
    sha: &str,
) -> Result<()> {
    match install_release_tools(root, release_dir) {
        Ok(()) => {
            state["last_deployed_sha"] = json!(sha);
            state["last_deployed_at"] = json!(now_epoch());
            state["failure"] = Value::Null;
            write_event(
                state,
                "release_tools_installed",
                "release tool installation completed; serving build reverified",
            );
            save_state(state_path, state)?;
            println!("autodeploy: completed release tool installation for {sha}");
            Ok(())
        }
        Err(error) => {
            let message = format!("release tool installation failed: {error}");
            record_failure(state, sha, &message, Recovery::InstallationIncomplete);
            save_state(state_path, state)?;
            Err(message.into())
        }
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn install_release_tools(root: &Path, release_dir: &Path) -> Result<()> {
    for name in RELEASE_FILES {
        let source = release_dir.join(name);
        let destination = root.join("bin").join(name);
        if optional_release_file(name) && !source.is_file() {
            // The release cleared the entry: the declaration and its sidecar
            // leave with the code that read them, so a retired credential's
            // permission cannot outlive the release.
            remove_if_present(&destination)?;
            remove_if_present(&root.join("bin").join(format!("{name}.sha256")))?;
            continue;
        }
        fs::create_dir_all(destination.parent().unwrap())?;
        // The reviewed data file is not a program: it keeps its own mode so
        // nobody reads it as one.
        let mode = if name.ends_with(".toml") {
            0o600
        } else {
            0o700
        };
        let mut input = File::open(&source)?;
        atomic_write(
            &destination,
            |output| io::copy(&mut input, output).map(|_| ()),
            mode,
        )?;
    }
    // The prune wrapper, the parked-legs list and the retire declaration each
    // verify themselves against their released hash before the run uses them,
    // so the install publishes the hash of the exact bytes it just installed.
    // A local edit then disagrees with that file and the reader refuses it.
    for name in HASH_SIDECARS {
        if optional_release_file(name) && !release_dir.join(name).is_file() {
            continue;
        }
        let hash = crate::file_sha256(&root.join("bin").join(name))?;
        atomic_write(
            &root.join("bin").join(format!("{name}.sha256")),
            |output| output.write_all(format!("{hash}\n").as_bytes()),
            0o600,
        )?;
    }
    // Re-read what the install wrote: a copy that silently kept older bytes
    // must fail the installation instead of being recorded as deployed.
    for name in RELEASE_FILES {
        if optional_release_file(name) && !release_dir.join(name).is_file() {
            continue;
        }
        let released = crate::file_sha256(&release_dir.join(name))?;
        let installed = crate::file_sha256(&root.join("bin").join(name))?;
        if installed != released {
            return Err(
                format!("installed {name} sha256 does not match the released bytes").into(),
            );
        }
    }
    let discovery_message = if discovery_activation_supported(root) {
        if install_discovery_units(release_dir)? {
            "; discovery user units installed and timer enabled"
        } else {
            "; discovery user units already current"
        }
    } else {
        "; discovery activation skipped outside the default root"
    };
    println!(
        "autodeploy: installed release tools under {}{}",
        root.join("bin").display(),
        discovery_message
    );
    Ok(())
}

fn install_discovery_units(release_dir: &Path) -> Result<bool> {
    let target_dir = user_systemd_dir()?;
    fs::create_dir_all(&target_dir)?;
    fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o700))?;
    let expected_activation = expected_discovery_activation(release_dir)
        .ok_or("release discovery systemd units are incomplete")?;
    let mut changed = false;
    for name in DISCOVERY_SYSTEMD_UNITS {
        let expected = fs::read(release_dir.join("systemd").join(name))?;
        let target = target_dir.join(name);
        let current = fs::read(&target).ok();
        if current.as_deref() != Some(expected.as_slice()) {
            atomic_write(&target, |output| output.write_all(&expected), 0o600)?;
            changed = true;
        }
    }
    let marker = discovery_activation_marker(&target_dir);
    let activation_pending = fs::read(&marker).ok() != Some(expected_activation.clone());
    if changed || activation_pending {
        run_status(
            Command::new("systemctl").arg("--user").arg("daemon-reload"),
            "reload user systemd units",
        )?;
        run_status(
            Command::new("systemctl")
                .arg("--user")
                .arg("enable")
                .arg("--now")
                .arg("llmux2-discovery.timer"),
            "enable the discovery timer",
        )?;
        atomic_write(
            &marker,
            |output| output.write_all(&expected_activation),
            0o600,
        )?;
    }
    Ok(changed || activation_pending)
}

#[derive(Debug, PartialEq, Eq)]
enum CheckState {
    Ready,
    Pending(Vec<String>),
    Failed(Vec<String>),
}

fn check_state(report: &Value) -> CheckState {
    let mut latest: BTreeMap<String, (u64, String, String)> = BTreeMap::new();
    for run in report["check_runs"].as_array().into_iter().flatten() {
        let Some(name) = run["name"].as_str() else {
            continue;
        };
        if !REQUIRED_CHECKS.contains(&name) {
            continue;
        }
        let id = run["id"].as_u64().unwrap_or(0);
        let status = run["status"].as_str().unwrap_or("missing").to_owned();
        let conclusion = run["conclusion"].as_str().unwrap_or("").to_owned();
        let replace = latest.get(name).is_none_or(|(old_id, _, _)| id >= *old_id);
        if replace {
            latest.insert(name.to_owned(), (id, status, conclusion));
        }
    }
    let mut pending = Vec::new();
    let mut failed = Vec::new();
    for required in REQUIRED_CHECKS {
        match latest.get(required) {
            None => pending.push(format!("{required}:missing")),
            Some((_, status, _)) if status != "completed" => {
                pending.push(format!("{required}:{status}"));
            }
            Some((_, _, conclusion)) if conclusion != "success" => {
                failed.push(format!("{required}:{conclusion}"));
            }
            _ => {}
        }
    }
    if !failed.is_empty() {
        CheckState::Failed(failed)
    } else if !pending.is_empty() {
        CheckState::Pending(pending)
    } else {
        CheckState::Ready
    }
}

fn validate_manifest(manifest: &Value, sha: &str) -> Result<()> {
    if manifest["schema_version"].as_u64() != Some(1) {
        return Err("unsupported latest.json schema_version".into());
    }
    if manifest["commit_sha"].as_str() != Some(sha) {
        return Err(format!(
            "latest candidate {:?} does not match current main {sha}",
            manifest["commit_sha"].as_str()
        )
        .into());
    }
    if manifest["workflow_path"].as_str() != Some(EXPECTED_WORKFLOW) {
        return Err("latest.json did not come from the expected workflow path".into());
    }
    let required: BTreeSet<_> = manifest["required_checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if required != REQUIRED_CHECKS.into_iter().collect() {
        return Err("latest.json required check set mismatch".into());
    }
    let files = manifest["files"]
        .as_array()
        .ok_or("latest.json lacks files")?;
    for name in RELEASE_FILES {
        if optional_release_file(name) {
            continue;
        }
        if !files.iter().any(|file| file["name"].as_str() == Some(name)) {
            return Err(format!("latest.json lacks file {name}").into());
        }
    }
    let systemd_files = manifest["systemd_files"]
        .as_array()
        .ok_or("latest.json lacks systemd_files")?;
    for name in RELEASE_SYSTEMD_UNITS {
        if !systemd_files
            .iter()
            .any(|file| file["name"].as_str() == Some(name))
        {
            return Err(format!("latest.json lacks systemd unit {name}").into());
        }
    }
    Ok(())
}

fn validate_workflow_run(run: &Value, sha: &str) -> Result<()> {
    if run["event"].as_str() != Some("push")
        || run["head_branch"].as_str() != Some("main")
        || run["head_sha"].as_str() != Some(sha)
        || run["path"].as_str() != Some(EXPECTED_WORKFLOW)
        || run["conclusion"].as_str() != Some("success")
    {
        return Err("release candidate workflow run is not a successful trusted main push".into());
    }
    Ok(())
}

fn read_state(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_default()).unwrap_or_else(|_| json!({}))
}

fn save_state(path: &Path, state: &Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state)?;
    atomic_write(path, |output| output.write_all(&bytes), 0o600)?;
    Ok(())
}

fn write_event(state: &mut Value, kind: &str, detail: &str) {
    if !state.is_object() {
        *state = json!({});
    }
    state["last_event"] = json!({
        "kind": kind,
        "detail": detail,
        "at": now_epoch(),
    });
}

fn record_failure(state: &mut Value, sha: &str, error: &str, recovery: Recovery) {
    let prior = if state["failure"]["sha"].as_str() == Some(sha) {
        state["failure"]["count"].as_u64().unwrap_or(0)
    } else {
        0
    };
    let count = prior + 1;
    let delay = (300 * count).min(1800);
    state["failure"] = json!({
        "sha": sha,
        "count": count,
        "last_error": error,
        "recovery": recovery.key(),
        "next_attempt_epoch": now_epoch() + delay,
    });
    write_event(state, "deploy_failed", error);
}

fn backoff_active(state: &Value, sha: &str) -> bool {
    state["failure"]["sha"].as_str() == Some(sha)
        && state["failure"]["next_attempt_epoch"]
            .as_u64()
            .is_some_and(|deadline| deadline > now_epoch())
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_sha(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_hex_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn string_field<'a>(value: &'a Value, field: &str, context: &str) -> Result<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| format!("{context} lacks string field {field}").into())
}

fn run_status(command: &mut Command, context: &str) -> Result<()> {
    let status = command
        .status()
        .map_err(|error| format!("failed to start {context}: {error}"))?;
    if !status.success() {
        return Err(format!("{context} exited with {status}").into());
    }
    Ok(())
}

fn run_capture(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .map_err(|error| format!("failed to start {:?}: {error}", command.get_program()))?;
    if !output.status.success() {
        return Err(format!(
            "{:?} exited with {}; stderr tail: {}",
            command.get_program(),
            output.status,
            tail(&String::from_utf8_lossy(&output.stderr), 500)
        )
        .into());
    }
    Ok(output)
}

fn tail(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_state_uses_only_the_latest_run_for_each_required_context() {
        let report = json!({"check_runs":[
            {"name":"check","id":1,"status":"completed","conclusion":"failure"},
            {"name":"check","id":2,"status":"completed","conclusion":"success"},
            {"name":"coverage","id":3,"status":"completed","conclusion":"success"},
            {"name":"advisories","id":4,"status":"completed","conclusion":"success"},
            {"name":"tlc","id":5,"status":"completed","conclusion":"success"},
            {"name":"pr-policy","id":6,"status":"completed","conclusion":"failure"}
        ]});
        assert_eq!(check_state(&report), CheckState::Ready);
    }

    #[test]
    fn check_state_reports_missing_and_pending_without_confusing_failure() {
        let report = json!({"check_runs":[
            {"name":"check","id":2,"status":"in_progress","conclusion":null},
            {"name":"coverage","id":3,"status":"completed","conclusion":"success"},
            {"name":"advisories","id":4,"status":"completed","conclusion":"failure"}
        ]});
        assert_eq!(
            check_state(&report),
            CheckState::Failed(vec!["advisories:failure".into()])
        );
    }

    #[test]
    fn manifest_must_match_exact_sha_workflow_checks_and_files() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let files = RELEASE_FILES
            .iter()
            .map(|name| json!({"name":name,"sha256":"a".repeat(64),"size":1}))
            .collect::<Vec<_>>();
        let systemd_files = RELEASE_SYSTEMD_UNITS
            .iter()
            .map(|name| json!({"name":name,"sha256":"a".repeat(64),"size":1}))
            .collect::<Vec<_>>();
        let manifest = json!({
            "schema_version":1,
            "commit_sha":sha,
            "workflow_run_id":123,
            "workflow_path":EXPECTED_WORKFLOW,
            "required_checks":REQUIRED_CHECKS,
            "tarball":{"name":"x.tar.gz","sha256":"b".repeat(64),"size":1},
            "files":files,
            "systemd_files":systemd_files,
        });
        validate_manifest(&manifest, sha).unwrap();
        let wrong_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert!(validate_manifest(&manifest, wrong_sha).is_err());
    }

    #[test]
    fn workflow_run_must_be_successful_push_to_main_at_exact_sha() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let run = json!({
            "event":"push","head_branch":"main","head_sha":sha,
            "path":EXPECTED_WORKFLOW,"conclusion":"success"
        });
        validate_workflow_run(&run, sha).unwrap();
        for (field, value) in [
            ("event", json!("pull_request")),
            ("head_branch", json!("feature")),
            (
                "head_sha",
                json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ),
            ("path", json!(".github/workflows/other.yml")),
            ("conclusion", json!("failure")),
        ] {
            let mut changed = run.clone();
            changed[field] = value;
            assert!(validate_workflow_run(&changed, sha).is_err(), "{field}");
        }
    }

    #[test]
    fn failure_backoff_is_sha_scoped() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut state = json!({});
        record_failure(&mut state, sha, "boom", Recovery::Recovered);
        assert!(backoff_active(&state, sha));
        assert!(!backoff_active(
            &state,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        assert_eq!(state["failure"]["count"], 1);
        assert_eq!(state["failure"]["recovery"], "recovered");
    }

    #[test]
    fn sha_validation_accepts_only_lowercase_full_hex() {
        assert!(is_sha("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_sha("0123456789ABCDEF0123456789ABCDEF01234567"));
        assert!(!is_sha("01234567"));
        assert!(is_hex_sha256(&"a".repeat(64)));
        assert!(!is_hex_sha256(&"A".repeat(64)));
    }

    #[test]
    fn tail_truncates_on_utf8_boundaries_without_panicking() {
        let text = format!("{}한국어", "x".repeat(600));
        let shortened = tail(&text, 20);
        assert!(shortened.len() <= 20);
        assert!(shortened.chars().any(|ch| ch == '어' || ch == 'x'));
    }

    #[test]
    fn scoped_ipv6_listen_preserves_scope_id_in_probe_address() {
        let address = listen_socket_address("[fe80::1%2]:8090").unwrap();
        let SocketAddr::V6(address) = address else {
            panic!()
        };
        assert_eq!(address.scope_id(), 2);
    }

    #[test]
    fn active_generation_hashes_the_recorded_binary_and_config() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-generation-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        let binary = root.join("bin/llmux-server-a");
        let config = root.join("llmux-a.toml");
        fs::write(&binary, b"binary").unwrap();
        fs::write(&config, b"config").unwrap();
        let active = ActivePair {
            slot: "a".into(),
            listen: "127.0.0.1:8090".into(),
            config,
            binary,
        };
        let generation = active_generation(&active).unwrap();
        assert_eq!(generation.slot, "a");
        assert_eq!(generation.binary_sha256, sha256sum(&active.binary).unwrap());
        assert_eq!(generation.config_sha256, sha256sum(&active.config).unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deployment_command_carries_expected_generation_and_root() {
        let options = Options {
            root: PathBuf::from("/tmp/llmux2-test-root"),
            repo: DEFAULT_REPO.into(),
            tag: DEFAULT_TAG.into(),
            canary: 30.0,
        };
        let generation = ActiveGeneration {
            slot: "a".into(),
            binary_sha256: "b".repeat(64),
            config_sha256: "c".repeat(64),
        };
        let command = deployment_command(
            &options,
            Path::new("/tmp/deploy"),
            Path::new("/tmp/new-server"),
            Path::new("/tmp/current.toml"),
            30.0,
            &generation,
            None,
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(args.contains("--expected-active-slot a"));
        assert!(args.contains(&format!(
            "--expected-active-binary-sha256 {}",
            "b".repeat(64)
        )));
        assert!(args.contains(&format!(
            "--expected-active-config-sha256 {}",
            "c".repeat(64)
        )));
        assert!(args.contains("--binary /tmp/new-server"));
        assert!(args.contains("--config /tmp/current.toml"));
    }

    #[test]
    fn release_pruning_is_bounded_and_extract_cleanup_only_removes_sha_dirs() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-prune-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let releases = root.join("releases");
        fs::create_dir_all(&releases).unwrap();
        for sha in [
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        ] {
            fs::create_dir(releases.join(sha)).unwrap();
        }
        fs::create_dir(releases.join("keep-me")).unwrap();
        prune_release_dirs(&root, 2, None).unwrap();
        let remaining = fs::read_dir(&releases)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(remaining.iter().filter(|name| is_sha(name)).count(), 2);
        assert!(remaining.iter().any(|name| name == "keep-me"));

        let work = root.join("autodeploy-work");
        fs::create_dir_all(work.join(format!("extract-{}", "5".repeat(40)))).unwrap();
        fs::create_dir_all(work.join("extract-manual")).unwrap();
        clean_extract_dirs(&work).unwrap();
        assert!(!work.join(format!("extract-{}", "5".repeat(40))).exists());
        assert!(work.join("extract-manual").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parse_accepts_inline_and_separate_values_and_validates_each_flag() {
        assert!(matches!(parse(&["--help".to_string()]), Ok(Action::Help)));

        let action = parse(&[
            "--root".to_string(),
            "/srv/llmux2".to_string(),
            "--repo".to_string(),
            "owner/repo".to_string(),
            "--release-tag".to_string(),
            "main-autodeploy".to_string(),
            "--canary".to_string(),
            "45".to_string(),
        ])
        .unwrap();
        let Action::Run(options) = action else {
            panic!("expected run action")
        };
        assert_eq!(options.root, PathBuf::from("/srv/llmux2"));
        assert_eq!(options.repo, "owner/repo");
        assert_eq!(options.tag, "main-autodeploy");
        assert_eq!(options.canary, 45.0);

        let action = parse(&["--root=/x".to_string(), "--canary=0".to_string()]).unwrap();
        let Action::Run(options) = action else {
            panic!("expected run action")
        };
        assert_eq!(options.root, PathBuf::from("/x"));
        assert_eq!(options.canary, 0.0);
    }

    #[test]
    fn parse_fails_closed_on_bad_repo_tag_canary_and_unknown_flags() {
        assert!(parse(&["--repo".to_string(), "noslash".to_string()]).is_err());
        assert!(parse(&["--repo".to_string(), "own er/repo".to_string()]).is_err());
        assert!(parse(&["--release-tag".to_string(), String::new()]).is_err());
        assert!(parse(&["--release-tag".to_string(), "bad tag".to_string()]).is_err());
        assert!(parse(&["--canary".to_string(), "nan".to_string()]).is_err());
        assert!(parse(&["--canary".to_string(), "5000".to_string()]).is_err());
        assert!(parse(&["--canary".to_string(), "-1".to_string()]).is_err());
        assert!(parse(&["--bogus".to_string()]).is_err());
        assert!(parse(&["--root".to_string()]).is_err());
    }

    #[test]
    fn manifest_validation_rejects_schema_path_checks_and_file_gaps() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let files = RELEASE_FILES
            .iter()
            .map(|name| json!({"name":name,"sha256":"a".repeat(64),"size":1}))
            .collect::<Vec<_>>();
        let systemd_files = RELEASE_SYSTEMD_UNITS
            .iter()
            .map(|name| json!({"name":name,"sha256":"a".repeat(64),"size":1}))
            .collect::<Vec<_>>();
        let manifest = json!({
            "schema_version":1,
            "commit_sha":sha,
            "workflow_run_id":123,
            "workflow_path":EXPECTED_WORKFLOW,
            "required_checks":REQUIRED_CHECKS,
            "tarball":{"name":"x.tar.gz","sha256":"b".repeat(64),"size":1},
            "files":files,
            "systemd_files":systemd_files,
        });
        validate_manifest(&manifest, sha).unwrap();

        let mut bad = manifest.clone();
        bad["schema_version"] = json!(2);
        assert!(validate_manifest(&bad, sha).is_err());

        let mut bad = manifest.clone();
        bad["workflow_path"] = json!(".github/workflows/other.yml");
        assert!(validate_manifest(&bad, sha).is_err());

        let mut bad = manifest.clone();
        bad["required_checks"] = json!(["check"]);
        assert!(validate_manifest(&bad, sha).is_err());

        let mut bad = manifest.clone();
        bad["files"] = json!([{"name":"llmux-server","sha256":"a".repeat(64)}]);
        assert!(validate_manifest(&bad, sha).is_err());

        let mut bad = manifest.clone();
        bad["systemd_files"] = json!([{"name":"llmux2-discovery.timer","sha256":"a".repeat(64)}]);
        assert!(validate_manifest(&bad, sha).is_err());
    }

    #[test]
    fn tarball_validation_rejects_size_and_hash_mismatch() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-tarball-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("x.tar.gz");
        fs::write(&path, b"payload").unwrap();
        let size = fs::metadata(&path).unwrap().len();

        let mut tarball = serde_json::Map::new();
        tarball.insert("size".into(), json!(size));
        tarball.insert("sha256".into(), json!(sha256sum(&path).unwrap()));
        validate_tarball(&path, &tarball).unwrap();

        let mut bad = tarball.clone();
        bad.insert("size".into(), json!(size + 1));
        assert!(validate_tarball(&path, &bad).is_err());

        let mut bad = tarball.clone();
        bad.insert("sha256".into(), json!("0".repeat(64)));
        assert!(validate_tarball(&path, &bad).is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn active_pair_rejects_bad_slot_and_missing_files() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-activepair-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();

        fs::write(
            root.join("active.json"),
            serde_json::to_vec(&json!({"slot":"c","listen":"127.0.0.1:8090"})).unwrap(),
        )
        .unwrap();
        assert!(active_pair(&root).is_err());

        fs::write(
            root.join("active.json"),
            serde_json::to_vec(&json!({"slot":"a"})).unwrap(),
        )
        .unwrap();
        assert!(active_pair(&root).is_err());

        fs::write(
            root.join("active.json"),
            serde_json::to_vec(&json!({"slot":"a","listen":"127.0.0.1:8090"})).unwrap(),
        )
        .unwrap();
        assert!(active_pair(&root).is_err());

        fs::write(root.join("llmux-a.toml"), "# fixture config\n").unwrap();
        assert!(active_pair(&root).is_err());

        fs::write(root.join("bin/llmux-server-a"), "#!/bin/sh\n").unwrap();
        assert_eq!(active_pair(&root).unwrap().slot, "a");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stage_release_rejects_missing_package_files_and_required_entries() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-stage-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let release_dir = root.join("releases").join(sha);

        assert!(stage_release(&root.join("nope"), &release_dir, &json!({})).is_err());

        let package = root.join("pkg");
        fs::create_dir_all(&package).unwrap();
        assert!(stage_release(&package, &release_dir, &json!({})).is_err());

        let files = RELEASE_FILES
            .iter()
            .skip(1)
            .map(|name| json!({"name":name,"sha256":"a".repeat(64)}))
            .collect::<Vec<_>>();
        let manifest = json!({"commit_sha":sha,"files":files});
        assert!(stage_release(&package, &release_dir, &manifest).is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_uses_known_original_and_own_generations_not_a_rebaseline() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-autodeploy-rollback-generation-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let rollback = root.join("rollback");
        fs::create_dir_all(&rollback).unwrap();
        let candidate = root.join("candidate-server");
        fs::write(&candidate, b"candidate").unwrap();
        let deploy_tool = root.join("fake-deploy");
        let calls = root.join("calls");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nexit 1\n",
            calls.display()
        );
        fs::write(&deploy_tool, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&deploy_tool, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let original = ActiveGeneration {
            slot: "a".into(),
            binary_sha256: "a".repeat(64),
            config_sha256: "1".repeat(64),
        };
        let options = Options {
            root: root.clone(),
            repo: DEFAULT_REPO.into(),
            tag: DEFAULT_TAG.into(),
            canary: 30.0,
        };
        let mut state = json!({});
        let recovery = attempt_rollback(
            &options,
            &deploy_tool,
            &rollback,
            &HealthBuild {
                ok: false,
                build: None,
            },
            &mut state,
            &original,
            &candidate,
        );
        assert_eq!(recovery, Recovery::Failed);
        let args = fs::read_to_string(calls).unwrap();
        assert!(args.contains("--expected-active-slot a"));
        assert!(args.contains("--expected-active-alt-slot b"));
        assert!(args.contains(&format!(
            "--expected-active-binary-sha256 {}",
            original.binary_sha256
        )));
        assert!(args.contains(&format!(
            "--expected-active-alt-binary-sha256 {}",
            sha256sum(&candidate).unwrap()
        )));
        assert!(args.contains(&format!(
            "--expected-active-alt-config-sha256 {}",
            original.config_sha256
        )));
        assert!(
            !root.join("active.json").exists(),
            "no active re-read/rebaseline is needed"
        );
        let _ = fs::remove_dir_all(root);
    }
}
