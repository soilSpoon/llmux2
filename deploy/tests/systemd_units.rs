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

/// `ExecStart=`'s first word: the binary systemd will run.
fn exec_start_binary(name: &str) -> String {
    let text = unit(name);
    let line = text
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .unwrap_or_else(|| panic!("{name} has no ExecStart="));
    let words: Vec<&str> = line["ExecStart=".len()..].split_whitespace().collect();
    assert!(words.len() >= 2, "{name} ExecStart passes no arguments: {line}");
    words[0].to_string()
}

/// Every `ExecStart` flag of the form `--flag` that the binary must accept.
fn exec_start_flags(name: &str) -> Vec<String> {
    unit(name)
        .lines()
        .filter(|line| line.starts_with("ExecStart="))
        .flat_map(|line| line["ExecStart=".len()..].split_whitespace())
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
    line[key.len()..]
        .trim_start_matches('=')
        .trim()
        .to_string()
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
        let binary = exec_start_binary(name);
        assert!(
            binary.starts_with("%h/llmux2/bin/") || binary == "/bin/bash",
            "{name} runs {binary}, which is not under %h/llmux2/bin"
        );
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
    // Calendar timers fire at wall-clock times, so a machine that was off
    // at the scheduled moment must run the missed job at boot.
    for timer in [
        "llmux2-sweep.timer",
        "llmux2-prune.timer",
        "llmux2-discovery.timer",
    ] {
        let unit = unit(timer);
        let text = section(&unit, "[Timer]");
        assert!(
            text.contains("OnCalendar="),
            "{timer} must use a wall-clock schedule"
        );
        assert!(
            text.lines().any(|line| line.trim() == "Persistent=true"),
            "{timer} must carry Persistent=true so a missed run catches up"
        );
    }
}

#[test]
fn discovery_timer_runs_every_six_hours_with_jitter() {
    assert_eq!(
        timer_value("llmux2-discovery.timer", "OnCalendar"),
        "*-*-* 00/6:00"
    );
    assert_eq!(
        timer_value("llmux2-discovery.timer", "RandomizedDelaySec"),
        "15min"
    );
}

#[test]
fn discovery_service_scans_every_provider_without_a_model_call_and_reloads() {
    let text = unit("llmux2-discovery.service");
    let flags = exec_start_flags("llmux2-discovery.service");
    assert_eq!(
        exec_start_binary("llmux2-discovery.service"),
        "%h/llmux2/bin/llmux-import"
    );
    assert!(
        flags.iter().any(|flag| flag == "--scan-free"),
        "discovery must run the free scan: {flags:?}"
    );
    assert!(
        flags.iter().any(|flag| flag == "--all"),
        "discovery must scan every connected provider: {flags:?}"
    );
    assert!(
        flags.iter().any(|flag| flag == "--no-probe"),
        "discovery must make zero model calls: {flags:?}"
    );
    assert!(
        flags.iter().any(|flag| flag == "--leg-state"),
        "discovery must write the runtime leg state file: {flags:?}"
    );
    let exec_start: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("ExecStart="))
        .map(|line| line["ExecStart=".len()..].trim())
        .collect();
    assert_eq!(exec_start.len(), 1, "exactly one ExecStart: {exec_start:?}");
    assert!(
        exec_start[0].contains("--leg-state %h/llmux2/llmux-leg-state.toml"),
        "leg state path must be ~/llmux2/llmux-leg-state.toml: {exec_start:?}"
    );
    assert!(
        text.contains("%h/llmux2/import.env"),
        "discovery must source the site's importer flags from import.env"
    );
    assert!(
        !text.contains("--scan-key-file"),
        "discovery reads keys only through the importer's file: references"
    );
    let service = section(&text, "[Service]");
    let reload = service
        .lines()
        .find(|line| line.trim_start().starts_with("ExecStartPost="))
        .unwrap_or_else(|| panic!("discovery has no ExecStartPost reload"));
    assert!(
        reload.contains("/admin/reload"),
        "the reload step must call /admin/reload: {reload}"
    );
    // The leg state file is applied by the running server, so a state
    // written while the gateway is down must not be lost: write first,
    // reload after, and fail the unit when the reload is refused.
    let exec_start_index = text
        .lines()
        .position(|line| line.starts_with("ExecStart="))
        .unwrap();
    let reload_index = text
        .lines()
        .position(|line| line.trim_start().starts_with("ExecStartPost="))
        .unwrap();
    assert!(
        exec_start_index < reload_index,
        "ExecStartPost must follow ExecStart"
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
