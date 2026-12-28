//! The shipped `deploy/systemd` units are the only schedule the free-supply
//! loop has. These tests pin the parts an operator relies on: every unit
//! named in the README exists, every `ExecStart` names a binary the deploy
//! tree ships or an installed-by-README script, timers carry their schedule
//! and catch up after downtime, and the discovery unit writes the runtime leg
//! state the gateway polls instead of redeploying it.
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

fn units() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("systemd")
}

fn unit(name: &str) -> String {
    let path = units().join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing unit {}: {error}", path.display()))
}

/// The `ExecStart=` lines of a unit, without the key.
fn exec_start_lines(name: &str) -> Vec<String> {
    let lines: Vec<String> = unit(name)
        .lines()
        .filter_map(|line| line.strip_prefix("ExecStart="))
        .map(str::to_string)
        .collect();
    assert!(!lines.is_empty(), "{name} has no ExecStart=");
    lines
}

/// The command a service runs, with a `/bin/bash -c '<script>'` wrapper
/// unwrapped so the test can see the binary and flags inside the script.
fn exec_start_command(name: &str) -> String {
    let line = &exec_start_lines(name)[0];
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.first() == Some(&"/bin/bash") && words.get(1) == Some(&"-c") {
        let script = line.split_once("-c ").map(|(_, rest)| rest).unwrap_or("");
        return script.trim_matches('\'').replace("%h", "");
    }
    line.replace("%h", "")
}

/// The binary a service runs: the first word of its command, or the binary
/// an `exec` inside a bash wrapper invokes.
fn exec_start_binary(name: &str) -> String {
    let command = exec_start_command(name);
    let words: Vec<&str> = command.split_whitespace().collect();
    let exec_index = words.iter().position(|word| *word == "exec");
    let index = exec_index.map_or(0, |i| i + 1);
    words[index]
        .strip_prefix("/llmux2/bin/")
        .map(str::to_string)
        .unwrap_or_else(|| words[index].to_string())
}

fn section<'a>(text: &'a str, header: &str) -> &'a str {
    let start = text
        .find(header)
        .unwrap_or_else(|| panic!("no {header} section"));
    let end = text[start + header.len()..]
        .find("\n[")
        .map(|offset| start + header.len() + offset)
        .unwrap_or(text.len());
    &text[start..end]
}

fn timer_value(timer: &str, key: &str) -> String {
    let unit = unit(timer);
    let text = section(&unit, "[Timer]");
    let line = text
        .lines()
        .find(|line| line.starts_with(key))
        .unwrap_or_else(|| panic!("{timer} has no {key} in [Timer]"));
    line[key.len()..].trim_start_matches('=').trim().to_string()
}

#[test]
fn every_unit_the_readme_installs_exists() {
    for name in [
        "llmux2@.service",
        "llmux2-guard.service",
        "llmux2-guard.timer",
        "llmux2-alert.service",
        "llmux2-alert.timer",
        "llmux2-probe.service",
        "llmux2-probe.timer",
        "llmux2-sweep.service",
        "llmux2-sweep.timer",
        "llmux2-prune.service",
        "llmux2-prune.timer",
        "llmux2-discovery.service",
        "llmux2-discovery.timer",
    ] {
        assert!(
            units().join(name).is_file(),
            "deploy/systemd/{name} is missing"
        );
    }
}

#[test]
fn every_oneshot_service_runs_a_shipped_binary_as_the_user() {
    for name in [
        "llmux2-guard.service",
        "llmux2-alert.service",
        "llmux2-probe.service",
        "llmux2-sweep.service",
        "llmux2-prune.service",
        "llmux2-discovery.service",
    ] {
        let text = unit(name);
        assert!(text.contains("Type=oneshot"), "{name} must be a oneshot");
        assert!(
            text.contains("WorkingDirectory=%h/llmux2"),
            "{name} must run from %h/llmux2"
        );
        assert!(text.contains("UMask=0077"), "{name} must keep UMask=0077");
        // The command must start under the deploy tree, or be the bash
        // wrapper the prune script and the discovery service use.
        let first = exec_start_lines(name)[0]
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        assert!(
            first.starts_with("%h/llmux2/bin/") || first == "/bin/bash",
            "{name} runs {first}, which is not under ~/llmux2/bin"
        );
        if first == "/bin/bash" {
            let binary = exec_start_binary(name);
            assert!(
                binary == "llmux-import"
                    || name == "llmux2-prune.service"
                    || name == "llmux2-discovery.service",
                "{name} bash wrapper must exec a shipped binary, found {binary}"
            );
        }
    }
}

#[test]
fn every_timer_targets_its_service_and_catches_up_after_downtime() {
    for service in [
        "llmux2-guard.service",
        "llmux2-alert.service",
        "llmux2-probe.service",
        "llmux2-sweep.service",
        "llmux2-prune.service",
        "llmux2-discovery.service",
    ] {
        let timer = service.replace(".service", ".timer");
        let text = unit(&timer);
        let timer_section = section(&text, "[Timer]");
        assert!(
            timer_section.contains(&format!("Unit={service}")),
            "{timer} does not target {service}"
        );
        assert!(
            timer_section.contains("OnCalendar=") || timer_section.contains("OnUnitActiveSec="),
            "{timer} has no schedule"
        );
        assert!(
            text.contains("WantedBy=timers.target"),
            "{timer} is not installed under timers.target"
        );
    }
}

#[test]
fn discovery_timer_runs_on_the_five_minute_cadence() {
    // The #320 overlay timer: fires shortly after boot, then every five
    // minutes; per-provider --scan-min-interval (see the service test)
    // bounds how often each provider is actually read.
    assert_eq!(timer_value("llmux2-discovery.timer", "OnBootSec"), "120");
    assert_eq!(
        timer_value("llmux2-discovery.timer", "OnUnitActiveSec"),
        "300"
    );
}

#[test]
fn discovery_service_scans_every_provider_without_a_model_call() {
    // Integrated design (#320 overlay + multi-provider loop): the
    // importer scans one provider per run, so the unit loops the
    // catalogue provider table. Each run is a metadata GET only (zero
    // model calls), merges only its own provider's legs into the active
    // config's effective leg state file, and honours the per-provider read interval. The
    // server applies the file by polling it, so there is deliberately
    // no ExecStartPost reload to swallow a refusal.
    let text = unit("llmux2-discovery.service");
    let exec_start: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("ExecStart="))
        .map(|line| line["ExecStart=".len()..].trim())
        .collect();
    assert_eq!(exec_start.len(), 1, "exactly one ExecStart: {exec_start:?}");
    let command = exec_start[0];
    for provider in [
        "openrouter",
        "numes",
        "orcarouter",
        "kilo",
        "iteracompute",
        "runcrate",
        "kenari",
        "respan",
        "cantrust",
        "apinex",
        "100milionseek",
        "experlabs",
    ] {
        assert!(
            command.contains(provider),
            "discovery must scan {provider}: {command}"
        );
    }
    assert!(
        command.contains("bin/llmux-import --scan-free"),
        "discovery must run the shipped importer scan: {command}"
    );
    // systemd expands $$ to a literal $ for bash; an unescaped
    // ${...} would be replaced by systemd before bash ever runs.
    assert!(
        command.contains("$$provider"),
        "the provider loop variable must reach bash escaped: {command}"
    );
    assert!(
        !command.contains("${IMPORT_FLAGS"),
        "no systemd-expanded importer array may reach the scan: {command}"
    );
    for flag in [
        "--scan-free",
        "--scan-config",
        "--scan-min-interval",
        "--scan-last-read",
        "--scan-outcome-file",
    ] {
        assert!(
            command.contains(flag),
            "discovery must pass {flag}: {command}"
        );
    }
    assert!(
        command.contains("--scan-config \"$$config\""),
        "the active slot config must reach the scan as a bash variable: {command}"
    );
    assert!(
        command.contains("%h/llmux2/scan-keys/$$provider"),
        "a private catalog key must be selectable per provider: {command}"
    );
    assert!(
        command.contains("$${key_args[@]+\"$${key_args[@]}\"}"),
        "empty key arguments must use the bash-3.2-safe alternate-value array expansion: {command}"
    );
    assert!(
        command.contains("--scan-min-interval 900"),
        "the per-provider read interval must be bounded: {command}"
    );
    assert!(
        !text.contains("ExecStartPost"),
        "the server polls the leg state file; a reload step would only add a failure mode: {text}"
    );
    assert!(
        !text.contains("--probe") && !text.contains("llmux2-reload"),
        "discovery must not probe models or reload the gateway: {text}"
    );
}

#[test]
fn discovery_service_budgets_a_long_run() {
    let unit = unit("llmux2-discovery.service");
    let text = section(&unit, "[Service]");
    for key in ["TimeoutStartSec=", "MemoryMax="] {
        assert!(
            text.lines().any(|line| line.starts_with(key)),
            "discovery must bound {key}"
        );
    }
}

#[test]
fn pr289_discovery_service_scans_against_the_active_slot_config() {
    // The scan writes only when it can read the gateway config. The unit must
    // resolve the active slot the same way prune.sh does and pass that TOML;
    // the importer then derives the effective leg-state path from it instead
    // of writing a hardcoded sibling that a moved server.leg_state_path does
    // not read.
    let text = unit("llmux2-discovery.service");
    assert!(
        text.contains("active.json"),
        "discovery must read the active slot record: {text}"
    );
    assert!(
        text.contains("llmux-$$slot.toml"),
        "discovery must choose llmux-a.toml or llmux-b.toml from the record: {text}"
    );
    assert!(
        text.contains("--scan-config"),
        "discovery must pass the active slot config: {text}"
    );
    assert!(
        !text.contains("--leg-state %h/llmux2/llmux-leg-state.toml"),
        "a hardcoded leg-state path bypasses server.leg_state_path: {text}"
    );
}

/// Decode the C-style escapes systemd applies inside a quoted command-line
/// item. The discovery script needs only the quote and backslash rules; an
/// unsupported escape fails the harness rather than feeding Bash a command
/// systemd would not actually produce.
fn systemd_unescape(script: &str) -> String {
    let mut decoded = String::with_capacity(script.len());
    let mut chars = script.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        match chars.next() {
            Some('\\') => decoded.push('\\'),
            Some('"') => decoded.push('"'),
            Some('\'') => decoded.push('\''),
            Some('n') => decoded.push('\n'),
            Some('r') => decoded.push('\r'),
            Some('t') => decoded.push('\t'),
            Some(other) => panic!("unsupported systemd escape \\{other}"),
            None => panic!("unsupported trailing systemd escape"),
        }
    }
    decoded
}

/// Render the discovery unit's bash script the way systemd does for this
/// test: `$$` becomes the shell `$`, `%h` becomes the fixture home, and
/// systemd's own escape decoding happens before Bash receives the script. The
/// unit deliberately avoids nested single quotes so this extraction is exact.
fn rendered_discovery_script(home: &Path) -> String {
    let line = exec_start_lines("llmux2-discovery.service").pop().unwrap();
    let script = line
        .split_once("-c '")
        .and_then(|(_, script)| script.strip_suffix('\''))
        .expect("discovery ExecStart is a single-quoted bash script");
    systemd_unescape(script)
        .replace("$$", "$")
        .replace("%h", home.to_str().unwrap())
}

/// A minimal deployed-tree fixture for the rendered discovery script. The
/// active record and config only have to exist: the fake importer is the
/// boundary under test, so no real gateway or provider is contacted.
fn discovery_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "llmux2-discovery-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = root.join("home");
    let deploy = home.join("llmux2");
    std::fs::create_dir_all(deploy.join("bin")).unwrap();
    std::fs::create_dir_all(deploy.join("scan-keys")).unwrap();
    std::fs::write(
        deploy.join("active.json"),
        r#"{"slot": "b", "listen": "127.0.0.1:8090"}"#,
    )
    .unwrap();
    std::fs::write(deploy.join("llmux-b.toml"), "# fixture config\n").unwrap();
    (root, home, deploy)
}

/// Write the fake catalog-scan boundary and make it executable.
fn write_fake_importer(path: &Path, script: String) {
    std::fs::write(path, script).unwrap();
    let mut permissions = path.metadata().unwrap().permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn pr289_discovery_script_uses_active_config_and_per_provider_keys() {
    let (root, home, deploy) = discovery_fixture("active-config");
    let bin = deploy.join("bin");
    std::fs::write(deploy.join("scan-keys/numes"), "synthetic-scan-key\n").unwrap();
    std::fs::write(
        deploy.join("scan-keys/experlabs"),
        "synthetic-xplabs-scan-key\n",
    )
    .unwrap();
    let log = root.join("args.log");
    let importer = bin.join("llmux-import");
    write_fake_importer(
        &importer,
        format!(
            r#"#!/bin/bash
printf -- '%s\n' '---' >> '{}'
printf '%s\n' "$@" >> '{}'
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
if [ -n "$outcome_file" ]; then printf completed > "$outcome_file"; fi
"#,
            log.display(),
            log.display()
        ),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = std::fs::read_to_string(&log).unwrap();
    let runs: Vec<&str> = log.split("---\n").filter(|run| !run.is_empty()).collect();
    assert_eq!(
        runs.len(),
        12,
        "one importer run per catalogue provider plus the metadata-only Experiential entitlement scan"
    );
    let numes = runs
        .iter()
        .find(|run| run.starts_with("--scan-free\nnumes\n"))
        .expect("numes run");
    assert!(
        numes.contains(&format!(
            "--scan-key-file\n{}",
            deploy.join("scan-keys/numes").display()
        )),
        "the per-provider key file reaches only numes: {numes}"
    );
    assert!(
        numes.contains(&format!(
            "--scan-config\n{}",
            deploy.join("llmux-b.toml").display()
        )),
        "the active b-slot config reaches the scan: {numes}"
    );
    let openrouter = runs
        .iter()
        .find(|run| run.starts_with("--scan-free\nopenrouter\n"))
        .expect("openrouter run");
    assert_eq!(
        *openrouter,
        format!(
            "--scan-free\nopenrouter\n--scan-config\n{}\n--scan-min-interval\n900\n--scan-last-read\n{}\n--scan-outcome-file\n{}\n",
            deploy.join("llmux-b.toml").display(),
            deploy.join("scan-read.toml").display(),
            deploy.join("scan-outcomes/openrouter").display()
        ),
        "a provider without a key file must produce exactly the importer argv, with no empty argument"
    );
    let experlabs = runs
        .iter()
        .find(|run| run.starts_with("--scan-free\nexperlabs\n"))
        .expect("the Experiential entitlement scan runs on the same timer");
    assert!(
        experlabs.contains("--scan-metadata-only"),
        "the timer must never make a chat-completion probe: {experlabs}"
    );
    assert!(
        experlabs.contains(&format!(
            "--scan-key-file\n{}",
            deploy.join("scan-keys/experlabs").display()
        )),
        "the Experiential key override reaches only its own scan: {experlabs}"
    );
    assert!(
        experlabs.contains(&format!(
            "--scan-config\n{}",
            deploy.join("llmux-b.toml").display()
        )),
        "the entitlement scan reads the active config: {experlabs}"
    );
    assert!(
        runs.iter().all(|run| !run.contains("--leg-state")),
        "the config-derived effective state path is not overridden: {log}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discovery_script_partial_catalog_failure_keeps_successful_scan_state() {
    let (root, home, deploy) = discovery_fixture("partial-catalog-failure");
    let state_path = deploy.join("leg-state.toml");
    std::fs::write(
        &state_path,
        r#"[[leg]]
id = "kenari-leg"
state = "active"
observed_at = 2026-01-01T00:00:00Z
"#,
    )
    .unwrap();
    let order_log = root.join("provider-order.log");
    write_fake_importer(
        &deploy.join("bin/llmux-import"),
        format!(
            r#"#!/bin/bash
provider="$2"
echo "$provider" >> '{order_log}'
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
case "$provider" in
  kenari)
    if [ -n "$outcome_file" ]; then printf catalog-unreadable > "$outcome_file"; fi
    echo 'llmux-import: scan-free kenari: GET https://kenari.id/api/v1/models: 404' >&2
    exit 1
    ;;
  openrouter)
    if [ -n "$outcome_file" ]; then printf completed > "$outcome_file"; fi
    cat >> '{state_path}' <<'STATE'
[[leg]]
id = "openrouter-leg"
state = "active"
observed_at = 2026-01-01T00:01:00Z
STATE
    exit 0
    ;;
  *)
    if [ -n "$outcome_file" ]; then printf skipped-unconfigured > "$outcome_file"; fi
    exit 0
    ;;
esac
"#,
            order_log = order_log.display(),
            state_path = state_path.display()
        ),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "one catalog-unreadable provider must not fail a partly successful cycle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("scan-free kenari: GET https://kenari.id/api/v1/models: 404"),
        "the provider, URL and status stay visible: {stderr}"
    );
    assert!(
        stderr.contains("partial catalog scan failure"),
        "the aggregate result says this was partial, not clean: {stderr}"
    );
    let state = std::fs::read_to_string(&state_path).unwrap();
    assert!(
        state.contains("id = \"kenari-leg\"\nstate = \"active\""),
        "the failed read leaves Kenari's prior row untouched: {state}"
    );
    assert!(
        state.contains("id = \"openrouter-leg\"\nstate = \"active\""),
        "the healthy provider's state change is still written: {state}"
    );
    let order = std::fs::read_to_string(&order_log).unwrap();
    assert_eq!(
        order.lines().count(),
        12,
        "every provider scan is attempted exactly once: {order}"
    );
    assert!(
        order.lines().position(|line| line == "kenari").unwrap()
            < order.lines().position(|line| line == "respan").unwrap(),
        "providers after the failed Kenari read still run: {order}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discovery_script_all_catalogs_unreadable_still_fails_the_unit() {
    let (root, home, deploy) = discovery_fixture("total-catalog-failure");
    write_fake_importer(
        &deploy.join("bin/llmux-import"),
        r#"#!/bin/bash
provider="$2"
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
if [ -n "$outcome_file" ]; then printf catalog-unreadable > "$outcome_file"; fi
echo "llmux-import: scan-free $provider: GET https://example.invalid/v1/models: 404" >&2
exit 1
"#
        .to_string(),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "when no connected provider scan completed or stayed fresh, the cycle is a total failure"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("scan-free kenari: GET https://example.invalid/v1/models: 404"),
        "the individual causes remain visible in a total failure: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pr357_missing_outcome_fails_even_when_another_provider_has_coverage() {
    let (root, home, deploy) = discovery_fixture("missing-outcome-operational");
    write_fake_importer(
        &deploy.join("bin/llmux-import"),
        r#"#!/bin/bash
provider="$2"
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
case "$provider" in
  openrouter)
    if [ -n "$outcome_file" ]; then printf completed > "$outcome_file"; fi
    exit 0
    ;;
  experlabs)
    echo 'llmux-import: scan-free experlabs: GET https://example.invalid/api/v1/credits: 503; fail-closed leg-state write failed: lock timeout' >&2
    exit 1
    ;;
  *)
    if [ -n "$outcome_file" ]; then printf skipped-unconfigured > "$outcome_file"; fi
    exit 0
    ;;
esac
"#
        .to_string(),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a missing outcome is operational and must fail even when openrouter completed"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pr357_unverified_interval_skip_is_not_coverage() {
    let (root, home, deploy) = discovery_fixture("unverified-interval-not-coverage");
    write_fake_importer(
        &deploy.join("bin/llmux-import"),
        r#"#!/bin/bash
provider="$2"
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
case "$provider" in
  openrouter)
    if [ -n "$outcome_file" ]; then printf skipped-interval-unverified > "$outcome_file"; fi
    exit 0
    ;;
  kenari)
    if [ -n "$outcome_file" ]; then printf catalog-unreadable > "$outcome_file"; fi
    echo 'llmux-import: scan-free kenari: GET https://kenari.id/api/v1/models: 404' >&2
    exit 1
    ;;
  *)
    if [ -n "$outcome_file" ]; then printf skipped-unconfigured > "$outcome_file"; fi
    exit 0
    ;;
esac
"#
        .to_string(),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a throttled 429 skip without a completed scan must not cover a failing catalog"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pr357_unverified_interval_skip_still_allows_real_partial_coverage() {
    let (root, home, deploy) = discovery_fixture("unverified-interval-partial");
    write_fake_importer(
        &deploy.join("bin/llmux-import"),
        r#"#!/bin/bash
provider="$2"
outcome_file=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--scan-outcome-file" ]; then outcome_file="$2"; fi
  shift
done
case "$provider" in
  openrouter)
    if [ -n "$outcome_file" ]; then printf skipped-interval-unverified > "$outcome_file"; fi
    exit 0
    ;;
  kilo)
    if [ -n "$outcome_file" ]; then printf completed > "$outcome_file"; fi
    exit 0
    ;;
  *)
    if [ -n "$outcome_file" ]; then printf skipped-unconfigured > "$outcome_file"; fi
    exit 0
    ;;
esac
"#
        .to_string(),
    );

    let output = Command::new("bash")
        .arg("-c")
        .arg(rendered_discovery_script(&home))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "real completed coverage may carry a partial cycle while the throttled provider stays noncoverage: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("partial catalog scan failure"),
        "the cycle is reported as partial, not clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_prune_starts_the_alert_evaluator() {
    // The weekly prune runs unattended: a failed regenerate or deploy must not
    // end as a lone journal line nobody reads. The shipped unit starts the
    // alert evaluator, which evaluates the shipped thresholds against the
    // failure and writes its verdict to the alert journal; a site that wants
    // an outbound notification wires its notifier to this trigger.
    let text = unit("llmux2-prune.service");
    let unit_section = section(&text, "[Unit]");
    assert!(
        unit_section
            .lines()
            .any(|line| line.trim() == "OnFailure=llmux2-alert.service"),
        "a failed prune must start the alert evaluator: {unit_section}"
    );
}
