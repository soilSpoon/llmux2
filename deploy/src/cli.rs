use crate::{
    alert::{self, Thresholds},
    drift, export_filter, file_sha256, reload, site_patch, snapshot, snapshot_record, Deployment,
    Host, ProbeModels, Result,
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
/// Which ops binary invoked main_entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tool {
    Deploy,
    Guard,
    Alert,
    Reload,
}
#[derive(Debug, PartialEq)]
enum Action {
    Guard,
    Alert {
        config: Option<PathBuf>,
    },
    Reload {
        listen: String,
        key_file: PathBuf,
    },
    Status,
    HoldDrift(drift::Inputs),
    Freshness {
        snapshot: PathBuf,
        active: PathBuf,
        now: u64,
        max_age: u64,
    },
    SitePatch {
        config: PathBuf,
        patch: PathBuf,
        now: Option<u64>,
    },
    ExportFilter {
        input: PathBuf,
        output: PathBuf,
        rules: Option<PathBuf>,
    },
    SnapshotRecord {
        export: PathBuf,
        active: PathBuf,
        source: String,
        observed_at: Option<u64>,
    },
    Deploy {
        binary: Option<PathBuf>,
        config: Option<PathBuf>,
        canary: f64,
        billing_acks: Vec<String>,
        probe_free_models: Vec<String>,
        probe_billed_model: Option<String>,
        allow_free_model_drop: bool,
        expected_active: Option<ExpectedActive>,
    },
    Help(String),
}
const HOLD_DRIFT_OPTIONS: &str = "[-h] --config CONFIG --observed-at SECONDS [--import-env PATH] --snapshot PATH --site PATH --dead-models PATH --importer PATH";
const FRESHNESS_OPTIONS: &str = "[-h] --snapshot PATH --config PATH --now UNIX --max-age SECONDS";
const SITE_PATCH_OPTIONS: &str = "[-h] --config PATH --patch PATH [--now UNIX]";
const EXPORT_FILTER_OPTIONS: &str = "[-h] --input PATH --output PATH [--rules PATH]";
const SNAPSHOT_RECORD_OPTIONS: &str =
    "[-h] --export PATH --active PATH --source NAME [--observed-at UNIX]";
const DEPLOY_OPTIONS: &str = "[-h] [--binary BINARY] [--config CONFIG] [--canary SECONDS] [--ack-billing-change LEG:FROM:TO]... [--probe-free-model MODEL ... | --probe-billed-model MODEL] [--expected-active-slot SLOT --expected-active-binary-sha256 HEX --expected-active-config-sha256 HEX [--expected-active-alt-slot SLOT --expected-active-alt-binary-sha256 HEX --expected-active-alt-config-sha256 HEX]] [--allow-free-model-drop]";

#[derive(Debug, Clone, PartialEq)]
struct ExpectedActive {
    slot: String,
    binary_sha256: String,
    config_sha256: String,
    alternate: Option<Box<ExpectedActive>>,
}

fn usage(tool: Tool) -> &'static str {
    match tool {
        Tool::Guard => "usage: llmux2-guard [-h]",
        Tool::Deploy => {
            "usage: llmux2-deploy [-h] {deploy,status,hold-drift,freshness,site-patch,export-filter,snapshot-record} ..."
        }
        Tool::Alert => "usage: llmux2-alert [-h] [--config CONFIG]",
        Tool::Reload => "usage: llmux2-reload [-h] --listen HOST:PORT --key-file PATH",
    }
}
fn tool_name(tool: Tool) -> &'static str {
    match tool {
        Tool::Guard => "llmux2-guard",
        Tool::Deploy => "llmux2-deploy",
        Tool::Alert => "llmux2-alert",
        Tool::Reload => "llmux2-reload",
    }
}
fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}
fn parse(args: &[OsString], tool: Tool) -> std::result::Result<Action, String> {
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        let about = match tool {
            Tool::Alert => "Threshold alerting for the running llmux2 gateway.\n",
            Tool::Reload => "Reload the running llmux2 gateway config and leg state.\n",
            _ => "Slot deployment and recovery for llmux2.\n",
        };
        return Ok(Action::Help(format!("{}\n\n{about}", usage(tool))));
    }
    if tool == Tool::Guard {
        return if args.is_empty() {
            Ok(Action::Guard)
        } else {
            Err(format!("unrecognized arguments: {}", display_args(args)))
        };
    }
    if tool == Tool::Alert {
        let mut config = None;
        let mut index = 0;
        while index < args.len() {
            if args[index] == "-h" || args[index] == "--help" {
                return Ok(Action::Help(
                    "usage: llmux2-alert [-h] [--config CONFIG]\n".into(),
                ));
            }
            let bytes = args[index].as_bytes();
            let (flag, inline) = flag_value(bytes, &args[index]);
            if flag != OsStr::new("--config") {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ));
            }
            let value = if let Some(value) = inline {
                value
            } else {
                index += 1;
                args.get(index)
                    .filter(|s| !s.as_bytes().starts_with(b"-"))
                    .map(OsString::as_os_str)
                    .ok_or_else(|| "argument --config: expected one argument".to_string())?
            };
            config = Some(PathBuf::from(value));
            index += 1;
        }
        return Ok(Action::Alert { config });
    }
    if tool == Tool::Reload {
        let mut listen = None;
        let mut key_file = None;
        let mut index = 0;
        while index < args.len() {
            if args[index] == "-h" || args[index] == "--help" {
                return Ok(Action::Help(usage(tool).to_string() + "\n"));
            }
            let bytes = args[index].as_bytes();
            let (flag, inline) = flag_value(bytes, &args[index]);
            let target = match flag.to_str() {
                Some("--listen") => &mut listen,
                Some("--key-file") => &mut key_file,
                _ => {
                    return Err(format!(
                        "unrecognized arguments: {}",
                        display_args(&args[index..])
                    ))
                }
            };
            if target.is_some() {
                return Err("duplicate argument".into());
            }
            let value = if let Some(value) = inline {
                value
            } else {
                index += 1;
                args.get(index)
                    .filter(|s| !s.as_bytes().starts_with(b"-"))
                    .map(OsString::as_os_str)
                    .ok_or_else(|| {
                        format!("argument {}: expected one argument", flag.to_string_lossy())
                    })?
            };
            *target = Some(PathBuf::from(value));
            index += 1;
        }
        return Ok(Action::Reload {
            listen: listen
                .and_then(|v| v.into_os_string().into_string().ok())
                .ok_or("required: --listen and --key-file")?,
            key_file: key_file.ok_or("required: --listen and --key-file")?,
        });
    }
    let Some(command) = args.first() else {
        return Err("the following arguments are required: command".into());
    };
    if command != "deploy"
        && command != "status"
        && command != "hold-drift"
        && command != "freshness"
        && command != "site-patch"
        && command != "export-filter"
        && command != "snapshot-record"
    {
        return Err(format!(
            "argument command: invalid choice: '{}' (choose from 'deploy', 'status', 'hold-drift', 'freshness', 'site-patch', 'export-filter', 'snapshot-record')",
            command.to_string_lossy()
        ));
    }
    if args.get(1).is_some_and(|a| a == "-h" || a == "--help") {
        return Ok(Action::Help(format!(
            "usage: llmux2-deploy {} {}\n",
            command.to_string_lossy(),
            match command.to_string_lossy().as_ref() {
                "deploy" => DEPLOY_OPTIONS,
                "hold-drift" => HOLD_DRIFT_OPTIONS,
                "freshness" => FRESHNESS_OPTIONS,
                "site-patch" => SITE_PATCH_OPTIONS,
                "export-filter" => EXPORT_FILTER_OPTIONS,
                "snapshot-record" => SNAPSHOT_RECORD_OPTIONS,
                _ => "[-h]",
            }
        )));
    }
    if command == "status" {
        return if args.len() == 1 {
            Ok(Action::Status)
        } else {
            Err(format!(
                "unrecognized arguments: {}",
                display_args(&args[1..])
            ))
        };
    }
    if command == "hold-drift" {
        return parse_hold_drift(&args[1..]);
    }
    if command == "freshness" {
        return parse_freshness(&args[1..]);
    }
    if command == "site-patch" {
        return parse_site_patch(&args[1..]);
    }
    if command == "export-filter" {
        return parse_export_filter(&args[1..]);
    }
    if command == "snapshot-record" {
        return parse_snapshot_record(&args[1..]);
    }
    let mut binary = None;
    let mut config = None;
    let mut canary = 0.0;
    let mut billing_acks = Vec::new();
    let mut probe_free_models = Vec::new();
    let mut probe_billed_model = None;
    let mut allow_free_model_drop = false;
    let mut expected_slot = None;
    let mut expected_binary_sha256 = None;
    let mut expected_config_sha256 = None;
    let mut expected_alt_slot = None;
    let mut expected_alt_binary_sha256 = None;
    let mut expected_alt_config_sha256 = None;
    let mut index = 1;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy deploy {DEPLOY_OPTIONS}\n"
            )));
        }
        let bytes = args[index].as_bytes();
        if bytes == b"--allow-free-model-drop" {
            allow_free_model_drop = true;
            index += 1;
            continue;
        }
        let (flag, inline) = flag_value(bytes, &args[index]);
        let target = match flag.to_str() {
            Some("--binary") => Some(&mut binary),
            Some("--config") => Some(&mut config),
            Some(
                "--canary"
                | "--ack-billing-change"
                | "--probe-free-model"
                | "--probe-billed-model"
                | "--expected-active-slot"
                | "--expected-active-binary-sha256"
                | "--expected-active-config-sha256"
                | "--expected-active-alt-slot"
                | "--expected-active-alt-binary-sha256"
                | "--expected-active-alt-config-sha256",
            ) => None,
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        let value = if let Some(value) = inline {
            value
        } else {
            index += 1;
            args.get(index)
                .filter(|s| {
                    let value = s.as_bytes();
                    !value.starts_with(b"-")
                        || flag == "--canary"
                        || (flag == "--ack-billing-change"
                            && value.contains(&b':')
                            && !value.contains(&b'='))
                })
                .map(OsString::as_os_str)
                .ok_or_else(|| {
                    format!("argument {}: expected one argument", flag.to_string_lossy())
                })?
        };
        match target {
            Some(target) => *target = Some(PathBuf::from(value)),
            None if flag == "--ack-billing-change" => billing_acks.push(
                value
                    .to_str()
                    .ok_or("argument --ack-billing-change: expected LEG:FROM:TO")?
                    .to_owned(),
            ),
            None if flag == "--probe-billed-model" => {
                probe_billed_model = Some(
                    value
                        .to_str()
                        .filter(|value| !value.trim().is_empty())
                        .ok_or("argument --probe-billed-model: expected a model name")?
                        .to_owned(),
                );
            }
            None if flag == "--expected-active-alt-slot" => {
                let slot = value
                    .to_str()
                    .filter(|value| matches!(*value, "a" | "b"))
                    .ok_or("argument --expected-active-alt-slot: expected a or b")?;
                expected_alt_slot = Some(slot.to_owned());
            }
            None if flag == "--expected-active-alt-binary-sha256" => {
                let sha = value
                    .to_str()
                    .filter(|value| is_lower_sha256(value))
                    .ok_or(
                        "argument --expected-active-alt-binary-sha256: expected lowercase sha256",
                    )?;
                expected_alt_binary_sha256 = Some(sha.to_owned());
            }
            None if flag == "--expected-active-alt-config-sha256" => {
                let sha = value
                    .to_str()
                    .filter(|value| is_lower_sha256(value))
                    .ok_or(
                        "argument --expected-active-alt-config-sha256: expected lowercase sha256",
                    )?;
                expected_alt_config_sha256 = Some(sha.to_owned());
            }
            None if flag == "--probe-free-model" => {
                let model = value
                    .to_str()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or("argument --probe-free-model: expected a model name")?;
                if probe_free_models.len() == crate::handoff::MAX_FREE_PROBES
                    || probe_free_models.iter().any(|existing| existing == model)
                {
                    return Err(
                        "argument --probe-free-model: expected up to three distinct model names"
                            .into(),
                    );
                }
                probe_free_models.push(model.to_owned());
            }
            None if flag == "--expected-active-slot" => {
                let slot = value
                    .to_str()
                    .filter(|value| matches!(*value, "a" | "b"))
                    .ok_or("argument --expected-active-slot: expected a or b")?;
                expected_slot = Some(slot.to_owned());
            }
            None if flag == "--expected-active-binary-sha256" => {
                let sha = value
                    .to_str()
                    .filter(|value| is_lower_sha256(value))
                    .ok_or("argument --expected-active-binary-sha256: expected lowercase sha256")?;
                expected_binary_sha256 = Some(sha.to_owned());
            }
            None if flag == "--expected-active-config-sha256" => {
                let sha = value
                    .to_str()
                    .filter(|value| is_lower_sha256(value))
                    .ok_or("argument --expected-active-config-sha256: expected lowercase sha256")?;
                expected_config_sha256 = Some(sha.to_owned());
            }
            None => {
                canary = value
                    .to_str()
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| {
                        format!(
                            "argument --canary: invalid value: '{}'",
                            value.to_string_lossy()
                        )
                    })?;
            }
        }
        index += 1;
    }
    if probe_billed_model.is_some() && !probe_free_models.is_empty() {
        return Err("--probe-free-model and --probe-billed-model cannot be combined".into());
    }
    let expected_count = expected_slot.is_some() as usize
        + expected_binary_sha256.is_some() as usize
        + expected_config_sha256.is_some() as usize;
    let expected_alt_count = expected_alt_slot.is_some() as usize
        + expected_alt_binary_sha256.is_some() as usize
        + expected_alt_config_sha256.is_some() as usize;
    let expected_alternate = match expected_alt_count {
        0 => None,
        3 => Some(Box::new(ExpectedActive {
            slot: expected_alt_slot.unwrap(),
            binary_sha256: expected_alt_binary_sha256.unwrap(),
            config_sha256: expected_alt_config_sha256.unwrap(),
            alternate: None,
        })),
        _ => {
            return Err(
                "--expected-active-alt-slot, --expected-active-alt-binary-sha256 and --expected-active-alt-config-sha256 must be used together"
                    .into(),
            );
        }
    };
    let expected_active = match expected_count {
        0 => {
            if expected_alternate.is_some() {
                return Err(
                    "expected-active alt values require the complete base generation".into(),
                );
            }
            None
        }
        3 => Some(ExpectedActive {
            slot: expected_slot.unwrap(),
            binary_sha256: expected_binary_sha256.unwrap(),
            config_sha256: expected_config_sha256.unwrap(),
            alternate: expected_alternate,
        }),
        _ => {
            return Err(
                "--expected-active-slot, --expected-active-binary-sha256 and --expected-active-config-sha256 must be used together"
                    .into(),
            );
        }
    };
    Ok(Action::Deploy {
        binary,
        config,
        canary,
        billing_acks,
        probe_free_models,
        probe_billed_model,
        allow_free_model_drop,
        expected_active,
    })
}
fn parse_hold_drift(args: &[OsString]) -> std::result::Result<Action, String> {
    let mut config = None;
    let mut observed_at = None;
    let mut import_env = None;
    let mut snapshot = None;
    let mut site = None;
    let mut dead_models = None;
    let mut importer = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy hold-drift {HOLD_DRIFT_OPTIONS}\n"
            )));
        }
        let (flag, inline) = flag_value(args[index].as_bytes(), &args[index]);
        let path = match flag.to_str() {
            Some("--config") => &mut config,
            Some("--import-env") => &mut import_env,
            Some("--snapshot") => &mut snapshot,
            Some("--site") => &mut site,
            Some("--dead-models") => &mut dead_models,
            Some("--importer") => &mut importer,
            Some("--observed-at") => {
                let value = flag_value_only(args, &mut index, flag, inline)?;
                if observed_at.is_some() {
                    return Err("duplicate argument".into());
                }
                observed_at = Some(
                    value
                        .to_str()
                        .and_then(|text| text.parse::<u64>().ok())
                        .ok_or_else(|| {
                            format!(
                                "argument --observed-at: invalid value: '{}'",
                                value.to_string_lossy()
                            )
                        })?,
                );
                index += 1;
                continue;
            }
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        if path.is_some() {
            return Err("duplicate argument".into());
        }
        let value = flag_value_only(args, &mut index, flag, inline)?;
        *path = Some(PathBuf::from(value));
        index += 1;
    }
    Ok(Action::HoldDrift(drift::Inputs {
        config: config
            .ok_or("required: --config, --snapshot, --site, --dead-models, --importer")?,
        observed_at: observed_at.ok_or("required: --observed-at")?,
        import_env,
        snapshot: snapshot
            .ok_or("required: --config, --snapshot, --site, --dead-models, --importer")?,
        site: site.ok_or("required: --config, --snapshot, --site, --dead-models, --importer")?,
        dead_models: dead_models
            .ok_or("required: --config, --snapshot, --site, --dead-models, --importer")?,
        importer: importer
            .ok_or("required: --config, --snapshot, --site, --dead-models, --importer")?,
    }))
}

fn parse_freshness(args: &[OsString]) -> std::result::Result<Action, String> {
    let mut snapshot = None;
    let mut active = None;
    let mut now = None;
    let mut max_age = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy freshness {FRESHNESS_OPTIONS}\n"
            )));
        }
        let (flag, inline) = flag_value(args[index].as_bytes(), &args[index]);
        let path = match flag.to_str() {
            Some("--snapshot") => &mut snapshot,
            Some("--config") => &mut active,
            Some("--now" | "--max-age") => {
                let value = flag_value_only(args, &mut index, flag, inline)?;
                let number = value
                    .to_str()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or_else(|| {
                        format!(
                            "argument {}: invalid value: '{}'",
                            flag.to_string_lossy(),
                            value.to_string_lossy()
                        )
                    })?;
                if flag == OsStr::new("--now") {
                    if now.is_some() {
                        return Err("duplicate argument".into());
                    }
                    now = Some(number);
                } else {
                    if max_age.is_some() {
                        return Err("duplicate argument".into());
                    }
                    max_age = Some(number);
                }
                index += 1;
                continue;
            }
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        if path.is_some() {
            return Err("duplicate argument".into());
        }
        let value = flag_value_only(args, &mut index, flag, inline)?;
        *path = Some(PathBuf::from(value));
        index += 1;
    }
    Ok(Action::Freshness {
        snapshot: snapshot.ok_or("required: --snapshot, --config, --now, --max-age")?,
        active: active.ok_or("required: --snapshot, --config, --now, --max-age")?,
        now: now.ok_or("required: --snapshot, --config, --now, --max-age")?,
        max_age: max_age.ok_or("required: --snapshot, --config, --now, --max-age")?,
    })
}

fn parse_site_patch(args: &[OsString]) -> std::result::Result<Action, String> {
    let mut config = None;
    let mut patch = None;
    let mut now = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy site-patch {SITE_PATCH_OPTIONS}\n"
            )));
        }
        let (flag, inline) = flag_value(args[index].as_bytes(), &args[index]);
        if flag == OsStr::new("--now") {
            let value = flag_value_only(args, &mut index, flag, inline)?;
            if now.is_some() {
                return Err("duplicate argument".into());
            }
            now = Some(
                value
                    .to_str()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or_else(|| {
                        format!(
                            "argument --now: invalid value: '{}'",
                            value.to_string_lossy()
                        )
                    })?,
            );
            index += 1;
            continue;
        }
        let path = match flag.to_str() {
            Some("--config") => &mut config,
            Some("--patch") => &mut patch,
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        if path.is_some() {
            return Err("duplicate argument".into());
        }
        let value = flag_value_only(args, &mut index, flag, inline)?;
        *path = Some(PathBuf::from(value));
        index += 1;
    }
    Ok(Action::SitePatch {
        config: config.ok_or("required: --config, --patch")?,
        patch: patch.ok_or("required: --config, --patch")?,
        now,
    })
}

fn parse_export_filter(args: &[OsString]) -> std::result::Result<Action, String> {
    let mut input = None;
    let mut output = None;
    let mut rules = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy export-filter {EXPORT_FILTER_OPTIONS}\n"
            )));
        }
        let (flag, inline) = flag_value(args[index].as_bytes(), &args[index]);
        let slot = match flag.to_str() {
            Some("--input") => &mut input,
            Some("--output") => &mut output,
            Some("--rules") => &mut rules,
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        if slot.is_some() {
            return Err("duplicate argument".into());
        }
        let value = flag_value_only(args, &mut index, flag, inline)?;
        *slot = Some(PathBuf::from(value));
        index += 1;
    }
    Ok(Action::ExportFilter {
        input: input.ok_or("required: --input, --output")?,
        output: output.ok_or("required: --input, --output")?,
        rules,
    })
}

fn parse_snapshot_record(args: &[OsString]) -> std::result::Result<Action, String> {
    let mut export = None;
    let mut active = None;
    let mut source = None;
    let mut observed_at = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "-h" || args[index] == "--help" {
            return Ok(Action::Help(format!(
                "usage: llmux2-deploy snapshot-record {SNAPSHOT_RECORD_OPTIONS}\n"
            )));
        }
        let (flag, inline) = flag_value(args[index].as_bytes(), &args[index]);
        if flag == OsStr::new("--observed-at") {
            let value = flag_value_only(args, &mut index, flag, inline)?;
            if observed_at.is_some() {
                return Err("duplicate argument".into());
            }
            observed_at = Some(
                value
                    .to_str()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or_else(|| {
                        format!(
                            "argument --observed-at: invalid value: '{}'",
                            value.to_string_lossy()
                        )
                    })?,
            );
            index += 1;
            continue;
        }
        let slot = match flag.to_str() {
            Some("--export") => &mut export,
            Some("--active") => &mut active,
            Some("--source") => &mut source,
            _ => {
                return Err(format!(
                    "unrecognized arguments: {}",
                    display_args(&args[index..])
                ))
            }
        };
        if slot.is_some() {
            return Err("duplicate argument".into());
        }
        let value = flag_value_only(args, &mut index, flag, inline)?;
        *slot = Some(PathBuf::from(value));
        index += 1;
    }
    Ok(Action::SnapshotRecord {
        export: export.ok_or("required: --export, --active, --source")?,
        active: active.ok_or("required: --export, --active, --source")?,
        source: source
            .and_then(|value| value.into_os_string().into_string().ok())
            .ok_or("required: --export, --active, --source")?,
        observed_at,
    })
}

/// The value of one flag, advancing past it when it was given separately.
fn flag_value_only<'a>(
    args: &'a [OsString],
    index: &mut usize,
    flag: &OsStr,
    inline: Option<&'a OsStr>,
) -> std::result::Result<&'a OsStr, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    *index += 1;
    args.get(*index)
        .filter(|s| !s.as_bytes().starts_with(b"-"))
        .map(OsString::as_os_str)
        .ok_or_else(|| format!("argument {}: expected one argument", flag.to_string_lossy()))
}

fn flag_value<'a>(bytes: &'a [u8], arg: &'a OsString) -> (&'a OsStr, Option<&'a OsStr>) {
    bytes
        .iter()
        .position(|b| *b == b'=')
        .map_or((arg.as_os_str(), None), |index| {
            (
                OsStr::from_bytes(&bytes[..index]),
                Some(OsStr::from_bytes(&bytes[index + 1..])),
            )
        })
}
#[allow(deprecated)]
fn home() -> Result<PathBuf> {
    env::home_dir().ok_or_else(|| "Could not determine home directory".into())
}
fn root() -> Result<PathBuf> {
    if let Some(root) = env::var_os("LLMUX2_OPS_ROOT") {
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err("LLMUX2_OPS_ROOT must be an absolute path".into());
        }
        return Ok(root);
    }
    Ok(home()?.join("llmux2"))
}

/// Regeneration compares a declared lane expiry against the wall clock, so the
/// site patch takes "now" from here rather than from a fixed constant.
fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
fn execute(action: Action) -> Result<()> {
    let root = root()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    // A reload touches no deploy state, so it must not wait on a deploy lock.
    if let Action::Reload { listen, key_file } = action {
        return reload::run(&listen, &key_file);
    }
    // Alerting is read-only stats work and must not wait on a deploy lock.
    if let Action::Alert { config } = action {
        return alert(&root, config);
    }
    // Freshness and the site patch only touch the files they are given, not
    // the deploy state, so they need no deploy lock.
    if let Action::Freshness {
        snapshot,
        active,
        now,
        max_age,
    } = action
    {
        println!("{}", snapshot::check(&snapshot, &active, now, max_age)?);
        return Ok(());
    }
    if let Action::SitePatch { config, patch, now } = action {
        println!(
            "{}",
            site_patch::apply(&config, &patch, now.unwrap_or_else(now_epoch))?
        );
        return Ok(());
    }
    // The filter and the manifest writer touch only the files they are given
    // and never the deploy state, so they need no deploy lock either.
    if let Action::ExportFilter {
        input,
        output,
        rules,
    } = action
    {
        let rules = rules.unwrap_or_else(|| root.join("bin/export-filter.toml"));
        println!("{}", export_filter::apply(&input, &output, &rules)?);
        return Ok(());
    }
    if let Action::SnapshotRecord {
        export,
        active,
        source,
        observed_at,
    } = action
    {
        println!(
            "{}",
            snapshot_record::record(&export, &active, &source, observed_at)?
        );
        return Ok(());
    }
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("deploy.lock"))?;
    lock.lock()?;
    let mut deployment = Deployment::new(root.clone(), Host::new(root.clone()));
    match action {
        Action::HoldDrift(inputs) => {
            println!("{}", serde_json::to_string(&drift::run(&root, &inputs)?)?);
        }
        Action::Guard => deployment.guard()?,
        Action::Status => println!("{}", serde_json::to_string_pretty(&deployment.status()?)?),
        Action::Deploy {
            binary,
            config,
            canary,
            billing_acks,
            probe_free_models,
            probe_billed_model,
            allow_free_model_drop,
            expected_active,
        } => {
            if let Some(expected) = &expected_active {
                verify_expected_active(&root, expected)?;
            }
            let slot = deployment.deploy(
                &binary.unwrap_or_else(|| root.join("bin/llmux-server")),
                &config.unwrap_or_else(|| root.join("llmux.toml")),
                canary,
                &billing_acks,
                probe_billed_model
                    .as_deref()
                    .map_or(ProbeModels::Free(&probe_free_models), ProbeModels::Billed),
                allow_free_model_drop,
            )?;
            println!("active slot: {slot}");
        }
        Action::Alert { .. }
        | Action::Reload { .. }
        | Action::Freshness { .. }
        | Action::SitePatch { .. }
        | Action::ExportFilter { .. }
        | Action::SnapshotRecord { .. }
        | Action::Help(_) => unreachable!(),
    }
    drop(lock);
    Ok(())
}

fn is_lower_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn verify_expected_active(root: &Path, expected: &ExpectedActive) -> Result<()> {
    match verify_expected_generation(root, expected) {
        Ok(()) => Ok(()),
        Err(base_error) => {
            if let Some(alternate) = &expected.alternate {
                verify_expected_generation(root, alternate)
            } else {
                Err(base_error)
            }
        }
    }
}

fn verify_expected_generation(root: &Path, expected: &ExpectedActive) -> Result<()> {
    let record: serde_json::Value = serde_json::from_slice(&fs::read(root.join("active.json"))?)?;
    let slot = record["slot"]
        .as_str()
        .filter(|slot| matches!(*slot, "a" | "b"))
        .ok_or("active.json does not record slot a or b")?;
    if slot != expected.slot {
        return Err(format!(
            "active slot changed before deployment: expected {}, found {slot}",
            expected.slot
        )
        .into());
    }
    for (path, actual_name, expected_sha) in [
        (
            root.join(format!("bin/llmux-server-{slot}")),
            "binary",
            &expected.binary_sha256,
        ),
        (
            root.join(format!("llmux-{slot}.toml")),
            "config",
            &expected.config_sha256,
        ),
    ] {
        let actual = file_sha256(&path)?;
        if &actual != expected_sha {
            return Err(format!(
                "active {actual_name} changed before deployment: expected sha256 {expected_sha}, found {actual}"
            )
            .into());
        }
    }
    Ok(())
}

/// One alert pass; exits 2 on a bad config file, 1 on any breach.
fn alert(root: &std::path::Path, config: Option<PathBuf>) -> Result<()> {
    let path = config.unwrap_or_else(|| root.join("alerts.toml"));
    let thresholds = match Thresholds::load(&path) {
        Ok(thresholds) => thresholds,
        Err(error) => {
            eprintln!("llmux2-alert: invalid config {}: {error}", path.display());
            std::process::exit(2);
        }
    };
    let record = Deployment::new(root.to_owned(), Host::new(root.to_owned())).record()?;
    let mut monitor = Host::new(root.to_owned());
    let alerts = alert::check(root, &thresholds, record.as_ref(), &mut monitor)?;
    if alerts.is_empty() {
        println!("ok");
    } else {
        for line in alerts {
            eprintln!("ALERT {line}");
        }
        std::process::exit(1);
    }
    Ok(())
}
pub fn main_entry(tool: Tool) -> i32 {
    unsafe {
        libc::umask(0o077);
    }
    let args: Vec<_> = env::args_os().skip(1).collect();
    let action = match parse(&args, tool) {
        Ok(Action::Help(text)) => {
            print!("{text}");
            return 0;
        }
        Ok(action) => action,
        Err(error) => {
            eprintln!("{}\n{}: error: {error}", usage(tool), tool_name(tool));
            return 2;
        }
    };
    match execute(action) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("llmux2: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_complete_expected_active_generation() {
        let args = os_args(&[
            "deploy",
            "--binary",
            "server",
            "--config",
            "llmux.toml",
            "--expected-active-slot",
            "a",
            "--expected-active-binary-sha256",
            &"1".repeat(64),
            "--expected-active-config-sha256",
            &"2".repeat(64),
        ]);
        let Action::Deploy {
            expected_active, ..
        } = parse(&args, Tool::Deploy).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            expected_active,
            Some(ExpectedActive {
                slot: "a".into(),
                binary_sha256: "1".repeat(64),
                config_sha256: "2".repeat(64),
                alternate: None,
            })
        );
    }

    #[test]
    fn rejects_partial_expected_active_generation() {
        let args = os_args(&["deploy", "--expected-active-slot", "a"]);
        let error = parse(&args, Tool::Deploy).unwrap_err();
        assert!(error.contains("must be used together"));
    }

    #[test]
    fn serial_deploy_rejects_intervening_transition_before_rollback() {
        let root = std::env::temp_dir().join(format!(
            "llmux2-cli-rollback-race-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("rollback")).unwrap();
        fs::write(root.join("rollback/llmux-server"), b"known-good").unwrap();
        fs::write(root.join("rollback/llmux.toml"), b"known-good-config").unwrap();
        // An intervening manual/prune transition owns this generation now.
        let active = br#"{"slot":"b","listen":"127.0.0.1:8090"}"#;
        fs::write(root.join("active.json"), active).unwrap();
        fs::write(root.join("bin/llmux-server-b"), b"intervening").unwrap();
        fs::write(root.join("llmux-b.toml"), b"intervening-config").unwrap();
        let action = Action::Deploy {
            binary: Some(root.join("rollback/llmux-server")),
            config: Some(root.join("rollback/llmux.toml")),
            canary: 0.0,
            billing_acks: Vec::new(),
            probe_free_models: Vec::new(),
            probe_billed_model: None,
            allow_free_model_drop: false,
            expected_active: Some(ExpectedActive {
                slot: "a".into(),
                binary_sha256: "a".repeat(64),
                config_sha256: "1".repeat(64),
                alternate: Some(Box::new(ExpectedActive {
                    slot: "b".into(),
                    binary_sha256: "b".repeat(64),
                    config_sha256: "2".repeat(64),
                    alternate: None,
                })),
            }),
        };
        let previous_root = env::var_os("LLMUX2_OPS_ROOT");
        env::set_var("LLMUX2_OPS_ROOT", &root);
        let result = execute(action);
        match previous_root {
            Some(value) => env::set_var("LLMUX2_OPS_ROOT", value),
            None => env::remove_var("LLMUX2_OPS_ROOT"),
        }
        assert!(
            result.is_err(),
            "intervening generation must block rollback"
        );
        assert_eq!(fs::read(root.join("active.json")).unwrap(), active);
        assert_eq!(
            fs::read(root.join("bin/llmux-server-b")).unwrap(),
            b"intervening"
        );
        assert_eq!(
            fs::read(root.join("llmux-b.toml")).unwrap(),
            b"intervening-config"
        );
        assert_eq!(
            fs::read(root.join("rollback/llmux-server")).unwrap(),
            b"known-good"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn expected_active_verification_detects_config_or_binary_mismatch() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-cli-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(
            root.join("active.json"),
            r#"{"slot":"a","listen":"127.0.0.1:8090"}"#,
        )
        .unwrap();
        fs::write(root.join("bin/llmux-server-a"), b"binary").unwrap();
        fs::write(root.join("llmux-a.toml"), b"config").unwrap();
        let expected = ExpectedActive {
            slot: "a".into(),
            binary_sha256: file_sha256(&root.join("bin/llmux-server-a")).unwrap(),
            config_sha256: file_sha256(&root.join("llmux-a.toml")).unwrap(),
            alternate: None,
        };
        verify_expected_active(&root, &expected).unwrap();
        fs::write(root.join("llmux-a.toml"), b"changed").unwrap();
        let error = verify_expected_active(&root, &expected).unwrap_err();
        assert!(error.to_string().contains("active config changed"));
        fs::write(root.join("llmux-a.toml"), b"config").unwrap();
        fs::write(root.join("bin/llmux-server-a"), b"changed").unwrap();
        let error = verify_expected_active(&root, &expected).unwrap_err();
        assert!(error.to_string().contains("active binary changed"));
        let _ = fs::remove_dir_all(root);
    }
}
