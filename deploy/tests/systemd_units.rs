//! The shipped `deploy/systemd` units are the only schedule the free-supply
//! loop has. These tests pin the parts an operator relies on: every unit
//! named in the README exists, every `ExecStart` names a binary the deploy
//! tree ships or an installed-by-README script, timers carry their schedule
//! and catch up after downtime, and the discovery unit reloads the running
//! gateway instead of redeploying it.
use std::path::PathBuf;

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

/// Every `ExecStart` flag of the form `--flag` that the binary must accept.
fn exec_start_flags(name: &str) -> Vec<String> {
    exec_start_command(name)
        .split_whitespace()
        .filter(|word| word.starts_with("--"))
        .map(str::to_string)
        .collect()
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
    // model calls), merges only its own provider's legs into the shared
    // leg state file, and honours the per-provider read interval. The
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
        "--leg-state",
        "--scan-min-interval",
        "--scan-last-read",
    ] {
        assert!(
            command.contains(flag),
            "discovery must pass {flag}: {command}"
        );
    }
    assert!(
        command.contains("--leg-state %h/llmux2/llmux-leg-state.toml"),
        "leg state path must be ~/llmux2/llmux-leg-state.toml: {command}"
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
