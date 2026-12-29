use llmux_import::verify_free::{rfc3339, FreeStatus};
use std::{env, fs, path::PathBuf, time::SystemTime};

fn run() -> Result<(), String> {
    let mut input = None;
    let mut output = None;
    let mut secrets = None;
    let mut account = None;
    let mut token = None;
    let mut workers_models = None;
    let mut kilo_free = None;
    let mut kilo_key = None;
    let mut devin_models = None;
    let mut nous_state = None;
    let mut nous_models = None;
    let mut replacements = false;
    let mut morph_ultra = false;
    let mut fallback = None;
    let mut key = None;
    let mut retire_omniroute_fallback = false;
    let mut excluded = None;
    let mut parked_legs = None;
    let mut retire_credentials = None;
    let mut listen = None;
    let mut overlay = None;
    let mut trusted_config = None;
    let mut verify_trusted = None;
    let mut free_providers = None;
    let mut deepai_code_state = None;
    let mut google_tier_state = None;
    let mut deepai_code_token = None;
    let mut canonical_map = None;
    let mut workers_rpm: Option<u32> = None;
    let mut scan_free = None;
    let mut scan_page_url = None;
    let mut scan_probe_base = None;
    let mut scan_key_file = None;
    let mut scan_credential = None;
    let mut scan_configured = None;
    let mut scan_leg_state = None;
    let mut scan_config = None;
    let mut scan_metadata_only = false;
    let mut scan_min_interval: Option<u64> = None;
    let mut scan_last_read: Option<PathBuf> = None;
    let mut scan_outcome_file = None;
    let mut scan_evidence_file = None;
    let mut verify_free = None;
    let mut verify_free_request_log = None;
    let mut verify_free_probe_budget: Option<u32> = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--openrouter-replacements" {
            if replacements {
                return Err("duplicate argument".into());
            }
            replacements = true;
            continue;
        }
        if arg == "--morph-ultra" {
            if morph_ultra {
                return Err("duplicate argument".into());
            }
            morph_ultra = true;
            continue;
        }
        if arg == "--retire-omniroute-fallback" {
            if retire_omniroute_fallback {
                return Err("duplicate argument".into());
            }
            retire_omniroute_fallback = true;
            continue;
        }
        if arg == "--scan-metadata-only" {
            if scan_metadata_only {
                return Err("duplicate argument".into());
            }
            scan_metadata_only = true;
            continue;
        }
        if arg == "--verify-free-probe-budget" {
            if verify_free_probe_budget.is_some() {
                return Err("duplicate argument".into());
            }
            let value = args.next().ok_or("missing argument value")?;
            verify_free_probe_budget = Some(
                value
                    .to_str()
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or("--verify-free-probe-budget must be a non-negative integer")?,
            );
            continue;
        }
        if arg == "--scan-min-interval" {
            if scan_min_interval.is_some() {
                return Err("duplicate argument".into());
            }
            let value = args.next().ok_or("missing argument value")?;
            scan_min_interval = Some(
                value
                    .to_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|secs| *secs > 0)
                    .ok_or("--scan-min-interval must be a positive integer")?,
            );
            continue;
        }
        if arg == "--workers-ai-rpm" {
            if workers_rpm.is_some() {
                return Err("duplicate argument".into());
            }
            let value = args.next().ok_or("missing argument value")?;
            workers_rpm = Some(
                value
                    .to_str()
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|n| *n > 0)
                    .ok_or("--workers-ai-rpm must be a positive integer")?,
            );
            continue;
        }
        let target = match arg.to_str() {
            Some("--input") => &mut input,
            Some("--output") => &mut output,
            Some("--secrets-dir") => &mut secrets,
            Some("--cloudflare-account-id-file") => &mut account,
            Some("--cloudflare-token-file") => &mut token,
            Some("--workers-ai-models") => &mut workers_models,
            Some("--kilo-free-models") => &mut kilo_free,
            Some("--kilo-key-file") => &mut kilo_key,
            Some("--devin-models") => &mut devin_models,
            Some("--nous-state") => &mut nous_state,
            Some("--nous-models") => &mut nous_models,
            Some("--omniroute-fallback") => &mut fallback,
            Some("--omniroute-key") => &mut key,
            Some("--exclude-models") => &mut excluded,
            Some("--parked-legs") => &mut parked_legs,
            Some("--retire-credentials") => &mut retire_credentials,
            Some("--listen") => &mut listen,
            Some("--overlay") => &mut overlay,
            Some("--trusted-config") => &mut trusted_config,
            Some("--verify-trusted") => &mut verify_trusted,
            Some("--free-providers") => &mut free_providers,
            Some("--deepai-code-state") => &mut deepai_code_state,
            Some("--google-tier-state") => &mut google_tier_state,
            Some("--deepai-code-token-file") => &mut deepai_code_token,
            Some("--canonical-map") => &mut canonical_map,
            Some("--scan-free") => &mut scan_free,
            Some("--scan-page-url") => &mut scan_page_url,
            Some("--scan-probe-base") => &mut scan_probe_base,
            Some("--scan-key-file") => &mut scan_key_file,
            Some("--scan-credential") => &mut scan_credential,
            Some("--scan-configured") => &mut scan_configured,
            Some("--leg-state") => &mut scan_leg_state,
            Some("--scan-config") => &mut scan_config,
            Some("--scan-last-read") => &mut scan_last_read,
            Some("--scan-outcome-file") => &mut scan_outcome_file,
            Some("--scan-evidence-file") => &mut scan_evidence_file,
            Some("--verify-free") => &mut verify_free,
            Some("--verify-free-request-log") => &mut verify_free_request_log,
            _ => return Err(
                "usage: llmux-import [--input export.json (otherwise set LLMUX_IMPORT_SNAPSHOT)] --output llmux.toml [--secrets-dir DIR] [--cloudflare-account-id-file PATH --cloudflare-token-file PATH] [--workers-ai-models PATH] [--kilo-free-models PATH] [--kilo-key-file PATH] [--devin-models PATH] [--nous-state PATH --nous-models PATH] [--openrouter-replacements] [--morph-ultra] [--workers-ai-rpm RPM] [--omniroute-fallback BASE_URL --omniroute-key SECRET_REF] [--retire-omniroute-fallback] [--exclude-models PATH] [--parked-legs PATH] [--retire-credentials PATH] [--listen HOST:PORT] [--overlay PATH] [--trusted-config PATH] [--free-providers PATH] [--deepai-code-state PATH --deepai-code-token-file PATH] [--canonical-map PATH] | llmux-import --scan-free PROVIDER [--scan-page-url URL] [--scan-probe-base URL] [--scan-key-file PATH] [--scan-credential ID] [--scan-metadata-only] [--scan-configured PATH] [--leg-state PATH] [--scan-config CONFIG] [--scan-min-interval SECS --scan-last-read PATH] [--scan-outcome-file PATH] [--scan-evidence-file PATH] | llmux-import --verify-free CONFIG [--verify-free-request-log PATH] [--verify-free-probe-budget N] | llmux-import --verify-trusted CONFIG --trusted-config PATH --secrets-dir DIR [--parked-legs PATH] [--retire-credentials PATH] [--exclude-models PATH]"
                    .into(),
            ),
        };
        if target.is_some() {
            return Err("duplicate argument".into());
        }
        *target = Some(PathBuf::from(args.next().ok_or("missing argument value")?));
    }
    if let Some(provider) = scan_free {
        return scan_free_candidates(
            &provider,
            ScanFreeOptions {
                page_url: scan_page_url,
                probe_base: scan_probe_base,
                key_file: scan_key_file,
                credential: scan_credential,
                configured_file: scan_configured,
                leg_state_file: scan_leg_state,
                config_file: scan_config,
                metadata_only: scan_metadata_only,
                interval: scan_min_interval
                    .zip(scan_last_read)
                    .map(|(secs, path)| ScanInterval {
                        min_interval: secs,
                        last_read: path,
                    }),
                outcome_file: scan_outcome_file,
                evidence_file: scan_evidence_file,
            },
        );
    }
    if let Some(config) = verify_trusted {
        let trusted = trusted_config
            .clone()
            .ok_or("--verify-trusted requires --trusted-config")?;
        let secrets = secrets
            .clone()
            .ok_or("--verify-trusted requires --secrets-dir")?;
        let warnings = llmux_import::verify_trusted_config(
            &config,
            &trusted,
            &secrets,
            parked_legs.as_deref(),
            excluded.as_deref(),
            retire_credentials.as_deref(),
        )?;
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        return Ok(());
    }
    if let Some(config) = verify_free {
        return verify_free_legs(
            &config,
            verify_free_request_log.as_deref(),
            verify_free_probe_budget.unwrap_or(0),
        );
    }
    let (input, read_error) = match input {
        Some(path) => (path, "could not read input JSON"),
        None => (
            env::var_os("LLMUX_IMPORT_SNAPSHOT")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .ok_or("--input is required unless LLMUX_IMPORT_SNAPSHOT is set")?,
            "could not read input JSON from LLMUX_IMPORT_SNAPSHOT",
        ),
    };
    let output = output.ok_or("--output is required")?;
    let fallback = match (
        retire_omniroute_fallback,
        fallback.as_deref(),
        key.as_deref(),
    ) {
        (true, _, _) | (false, None, None) => None,
        (false, Some(url), Some(key)) => Some(llmux_import::OmniRouteFallback {
            base_url: url.to_str().ok_or("--omniroute-fallback must be UTF-8")?,
            key: key.to_str().ok_or("--omniroute-key must be UTF-8")?,
        }),
        _ => {
            return Err("--omniroute-fallback and --omniroute-key must be provided together".into())
        }
    };
    let content = fs::read_to_string(input).map_err(|_| read_error)?;
    let options = llmux_import::ImportOptions {
        cloudflare_account_id_file: account.as_deref(),
        cloudflare_token_file: token.as_deref(),
        workers_ai_models: workers_models.as_deref(),
        kilo_free_models: kilo_free.as_deref(),
        kilo_key_file: kilo_key.as_deref(),
        devin_models: devin_models.as_deref(),
        nous_state: nous_state.as_deref(),
        nous_models: nous_models.as_deref(),
        openrouter_replacements: replacements,
        morph_ultra,
        workers_ai_rpm: workers_rpm,
        omniroute_fallback: fallback,
        listen: listen.as_deref().and_then(|p| p.to_str()),
        exclude_models: excluded.as_deref(),
        parked_legs: parked_legs.as_deref(),
        retire_credentials: retire_credentials.as_deref(),
        overlay: overlay.as_deref(),
        trusted_config: trusted_config.as_deref(),
        free_providers: free_providers.as_deref(),
        deepai_code_state: deepai_code_state.as_deref(),
        google_tier_state: google_tier_state.as_deref(),
        deepai_code_token_file: deepai_code_token.as_deref(),
        canonical_map: canonical_map.as_deref(),
    };
    let report =
        llmux_import::import_with_options(&content, &output, secrets.as_deref(), &options)?;
    for warning in report.warnings {
        eprintln!("warning: {warning}");
    }
    eprintln!(
        "imported {} models, {} deployments, {} credentials, {} client keys",
        report.models, report.deployments, report.credentials, report.client_keys
    );
    Ok(())
}

/// `--scan-min-interval SECS` with `--scan-last-read PATH`: the timer may
/// fire more often than the provider should be read.
struct ScanInterval {
    min_interval: u64,
    last_read: PathBuf,
}

/// The file and interval inputs of one `--scan-free` run.
struct ScanFreeOptions {
    page_url: Option<PathBuf>,
    probe_base: Option<PathBuf>,
    key_file: Option<PathBuf>,
    /// The configured credential the one scan key belongs to. Probe
    /// verdicts are about that account only; catalog metadata is shared.
    credential: Option<PathBuf>,
    configured_file: Option<PathBuf>,
    leg_state_file: Option<PathBuf>,
    config_file: Option<PathBuf>,
    metadata_only: bool,
    interval: Option<ScanInterval>,
    outcome_file: Option<PathBuf>,
    /// Where a probing Experlabs scan records the zero-cost evidence it
    /// measured, so a newly published `:free` variant needs no hand-written
    /// sidecar.
    evidence_file: Option<PathBuf>,
}

/// The one machine-readable result a scheduled scan leaves for its caller.
/// A write failure is reported but does not rewrite the scan result: the
/// caller treats the missing outcome as an operational failure.
fn write_scan_outcome(path: Option<&std::path::Path>, outcome: &str) {
    let Some(path) = path else {
        return;
    };
    if let Err(error) = fs::write(path, outcome) {
        eprintln!(
            "llmux-import: --scan-outcome-file {}: {error}",
            path.display()
        );
    }
}

fn scan_free_candidates(
    provider: &std::path::Path,
    options: ScanFreeOptions,
) -> Result<(), String> {
    use llmux_import::discovery;
    if options.metadata_only && provider != std::path::Path::new("experlabs") {
        return Err(format!(
            "--scan-metadata-only is only valid with --scan-free experlabs, not {}",
            provider.display()
        ));
    }
    // Only the probing Experlabs scan measures `usage.cost`: a metadata
    // read measures nothing, and no other provider's catalog is XPLabs.
    if options.evidence_file.is_some() {
        if provider != std::path::Path::new("experlabs") {
            return Err(format!(
                "--scan-evidence-file is only valid with --scan-free experlabs, not {}",
                provider.display()
            ));
        }
        if options.metadata_only {
            return Err(
                "--scan-evidence-file needs the probing scan, not --scan-metadata-only".into(),
            );
        }
    }
    let ScanFreeOptions {
        page_url,
        probe_base,
        key_file,
        credential,
        configured_file,
        leg_state_file,
        config_file,
        metadata_only,
        interval,
        outcome_file,
        evidence_file,
    } = options;
    let credential = credential
        .as_deref()
        .map(|path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| "--scan-credential must be UTF-8".to_string())
        })
        .transpose()?;
    let provider = provider
        .to_str()
        .ok_or("--scan-free provider must be UTF-8")?;
    let url_of = |value: Option<PathBuf>, default: &str| -> Result<String, String> {
        match value {
            Some(path) => path
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| "scan urls must be UTF-8".to_string()),
            None => Ok(default.to_string()),
        }
    };
    let (mut scan, known) = match provider {
        "experlabs" | "xplabs" => {
            let page = url_of(page_url, discovery::EXPERLABS_PAGE)?;
            let base = url_of(probe_base, discovery::EXPERLABS_API)?;
            let known: Vec<String> = llmux_import::xplabs_free_ids()
                .map(|id| id.to_string())
                .collect();
            (
                discovery::ScanPlan::Experlabs {
                    page,
                    base,
                    metadata_only,
                },
                known,
            )
        }
        // Every other provider is read from its model catalog by the
        // provider's own free signal; `--scan-page-url` overrides the
        // catalog URL for tests and for a moved endpoint.
        other => {
            let (name, adapter) = discovery::provider_table()
                .into_iter()
                .find(|(name, _)| *name == other)
                .ok_or_else(|| discovery::unsupported_provider_error(other))?;
            let url = url_of(page_url, adapter.url)?;
            (
                llmux_import::discovery::ScanPlan::Catalog {
                    provider: name,
                    adapter,
                    url,
                    leg_state: None,
                },
                configured_ids(configured_file.as_deref())?,
            )
        }
    };
    // The active gateway config is the operator's connection inventory: a
    // scheduled scan touches only services present there, so an unconnected
    // key-only catalog is a successful no-op rather than a standing failure.
    let scan_config = config_file
        .as_deref()
        .map(|path| {
            llmux_config::RuntimeConfig::load(path)
                .map_err(|e| format!("could not load --scan-config {}: {e}", path.display()))
        })
        .transpose()?;
    let scan_hosts = scan_service_hosts(&scan)?;
    let service_deployments: Vec<_> = scan_config
        .as_ref()
        .map(|config| {
            config
                .deployments
                .iter()
                .filter(|dep| deployment_on_service_hosts(dep, &scan_hosts))
                .collect()
        })
        .unwrap_or_default();
    if scan_config.is_some() && service_deployments.is_empty() {
        let config_path = config_file.as_deref().expect("scan config was loaded");
        println!(
            "scan-free {provider}: no configured deployments in {}; catalog not read",
            config_path.display()
        );
        write_scan_outcome(outcome_file.as_deref(), "skipped-unconfigured");
        return Ok(());
    }
    // `--leg-state` remains an explicit override. With the gateway config,
    // the scan otherwise uses the same effective path the server reads:
    // server.leg_state_path when set, or the config's sibling default.
    let scan_state_file = leg_state_file.clone().or_else(|| {
        config_file.as_deref().and_then(|config_path| {
            scan_config
                .as_ref()
                .map(|config| config.leg_state_path(Some(config_path)))
        })
    });
    let explicit_key = match key_file
        .map(|path| {
            fs::read_to_string(&path)
                .map_err(|_| "could not read --scan-key-file".to_string())
                .map(|key| key.trim().to_string())
        })
        .transpose()
    {
        Ok(key) => key,
        Err(err) => {
            if let Err(close_err) = maybe_experlabs_bare_flash_fail_closed(
                scan.is_experlabs_metadata_only(),
                scan_config.as_ref(),
                scan_state_file.as_deref(),
                &scan_hosts,
                credential.as_deref(),
                &err,
            ) {
                return Err(format!(
                    "{err}; fail-closed leg-state write failed: {close_err}"
                ));
            }
            return Err(err);
        }
    };
    // Catalog metadata is shared within a service, so any configured api_key
    // credential for that service can read a key-only catalog. Experlabs
    // entitlement metadata is account-specific: a configured target
    // credential may supply its key, but one account's verdict must not cross
    // a credential boundary.
    let experlabs_targets = if scan.is_experlabs_metadata_only() {
        scan_config
            .as_ref()
            .map(|config| experlabs_bare_flash_target_ids(config, &scan_hosts))
    } else {
        None
    };
    if scan.is_experlabs_metadata_only()
        && experlabs_targets
            .as_ref()
            .is_some_and(|targets| targets.is_empty())
    {
        println!("scan experlabs: no bare-flash target deployment; nothing to reconcile");
        // Every provider in the timer loop gets an outcome file, so a
        // targetless entitlement scan must say "no coverage" rather than
        // leave a missing file that the unit reads as an operational failure.
        write_scan_outcome(outcome_file.as_deref(), "skipped-unconfigured");
        return Ok(());
    }
    // The interval file is evidence only for a provider still connected in
    // the active config and still in scope for this scan. Check that
    // inventory first; otherwise a provider removed from the slot could make
    // the timer look covered from a stale timestamp.
    if let Some(ScanInterval {
        min_interval,
        last_read: path,
    }) = interval.as_ref()
    {
        match discovery::scan_interval_decision(path, provider, *min_interval, SystemTime::now())? {
            discovery::ScanIntervalDecision::Skip { fresh_coverage } => {
                if fresh_coverage {
                    println!(
                        "scan-free {provider}: last completed scan under {min_interval}s ago; not read"
                    );
                    write_scan_outcome(outcome_file.as_deref(), "skipped-interval");
                } else {
                    println!(
                        "scan-free {provider}: last attempt under {min_interval}s ago has no fresh completed scan; not read"
                    );
                    write_scan_outcome(outcome_file.as_deref(), "skipped-interval-unverified");
                }
                return Ok(());
            }
            discovery::ScanIntervalDecision::ReadNow => {}
        }
    }
    if scan.is_experlabs_metadata_only() && credential.is_none() {
        if let Some(targets) = experlabs_targets.as_ref() {
            let credentials: std::collections::BTreeSet<&str> = service_deployments
                .iter()
                .filter(|dep| targets.iter().any(|id| id.as_str() == dep.id.as_ref()))
                .map(|dep| dep.credential.as_ref())
                .collect();
            if credentials.len() > 1 {
                let err = "--scan-free experlabs --scan-metadata-only needs --scan-credential when its bare-flash target legs use more than one credential"
                    .to_string();
                if let Err(close_err) = maybe_experlabs_bare_flash_fail_closed(
                    true,
                    scan_config.as_ref(),
                    scan_state_file.as_deref(),
                    &scan_hosts,
                    credential.as_deref(),
                    &err,
                ) {
                    return Err(format!(
                        "{err}; fail-closed leg-state write failed: {close_err}"
                    ));
                }
                return Err(err);
            }
        }
    }
    let key = explicit_key.or_else(|| {
        if scan.is_experlabs_metadata_only() {
            let config = scan_config.as_ref()?;
            let targets = experlabs_targets.as_ref()?;
            return service_deployments
                .iter()
                .filter(|dep| targets.iter().any(|id| id.as_str() == dep.id.as_ref()))
                .filter(|dep| {
                    credential
                        .as_deref()
                        .is_none_or(|credential| dep.credential.as_ref() == credential)
                })
                .find_map(|dep| {
                    config
                        .api_keys
                        .get(dep.credential.as_ref())
                        .map(|key| key.key.to_string())
                });
        }
        if !matches!(scan, discovery::ScanPlan::Catalog { .. }) {
            return None;
        }
        let config = scan_config.as_ref()?;
        service_deployments
            .iter()
            .filter(|dep| {
                credential
                    .as_deref()
                    .is_none_or(|credential| dep.credential.as_ref() == credential)
            })
            .find_map(|dep| {
                config
                    .api_keys
                    .get(dep.credential.as_ref())
                    .map(|key| key.key.to_string())
            })
    });
    let private_catalog_without_key = match &scan {
        discovery::ScanPlan::Catalog {
            provider, adapter, ..
        } if key.is_none() && scan_config.is_some() && !adapter.public => Some(provider),
        _ => None,
    };
    if let Some(provider) = private_catalog_without_key {
        return Err(format!(
            "--scan-free {provider} needs --scan-key-file or a configured api_key credential: its catalog is not public"
        ));
    }
    // Without a key no candidate is probed, and an empty evidence file would
    // quietly withdraw the free set: fail instead of writing unproven rows.
    if evidence_file.is_some() && key.is_none() {
        return Err(
            "--scan-evidence-file needs --scan-key-file: no probe, no zero-cost evidence".into(),
        );
    }
    // The leg state file when it was read and parsed; kept so the unmatched
    // park rows can be named after the scan.
    let mut leg_state: Option<llmux_types::LegStateFile> = None;
    let scan = match (&mut scan, scan_state_file.as_deref()) {
        (plan @ discovery::ScanPlan::Catalog { .. }, Some(path)) => {
            // A missing, unreadable or unparseable file is one warning line,
            // not a failed scan: the operator asked for the scan, and the
            // catalog alone still answers it.
            match fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|text| {
                    llmux_types::LegStateFile::parse(&text)
                        .map(|(_, warnings)| (text, warnings))
                        .map_err(|e| e.to_string())
                }) {
                Ok((text, warnings)) => {
                    // An unknown key is ignored and named, the way the server
                    // names it, so a file another version wrote still scans.
                    for warning in &warnings {
                        eprintln!("llmux-import: --leg-state {}: {warning}", path.display());
                    }
                    leg_state = llmux_types::LegStateFile::parse(&text)
                        .ok()
                        .map(|(file, _)| file);
                    plan.with_leg_state(&text)
                }
                Err(err) => {
                    eprintln!(
                        "llmux-import: --leg-state {}: {err}; scanning without 402 evidence",
                        path.display()
                    );
                    plan
                }
            }
        }
        (_, _) => &mut scan,
    };
    let client = discovery::client()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // A catalog the scan could not read comes back as no rows and a note
    // of it. That is a failed read, not evidence that the provider lists
    // nothing: a run that only lists candidates says so and ends, and a
    // run that would write the leg state file fails instead of parking
    // every leg of the provider as gone.
    let (rows, unreadable) =
        match runtime.block_on(scan.run_reported(&client, key.as_deref(), &known)) {
            Ok(reported) => reported,
            Err(err) => {
                // A provider-scoped catalog outcome is true only after the
                // operational cleanup that must accompany the failure has
                // finished. If read-time bookkeeping or the Experiential
                // fail-closed write fails, leave the outcome absent so the
                // timer classifies an operational failure even when another
                // provider has coverage.
                let mut operational_failures = Vec::new();
                // A 429 is a read the provider refused, not a read that never
                // happened: record the attempt, so the five-minute timer
                // keeps to the fifteen-minute minimum instead of retrying
                // every tick. It is not successful coverage.
                if let Some(ScanInterval {
                    last_read: path, ..
                }) = interval.as_ref()
                {
                    if discovery::is_rate_limited(err.message()) {
                        if let Err(record_err) =
                            discovery::record_scan_attempt(path, provider, SystemTime::now())
                        {
                            operational_failures
                                .push(format!("scan read-time write failed: {record_err}"));
                        }
                    }
                }
                if let Err(close_err) = maybe_experlabs_bare_flash_fail_closed(
                    scan.is_experlabs_metadata_only(),
                    scan_config.as_ref(),
                    scan_state_file.as_deref(),
                    &scan_hosts,
                    credential.as_deref(),
                    err.message(),
                ) {
                    operational_failures
                        .push(format!("fail-closed leg-state write failed: {close_err}"));
                }
                if operational_failures.is_empty() {
                    if err.is_provider_read() {
                        write_scan_outcome(outcome_file.as_deref(), "catalog-unreadable");
                    }
                    return Err(err.to_string());
                }
                return Err(format!("{err}; {}", operational_failures.join("; ")));
            }
        };
    // The catalog read completed when `run_reported` did, whether its rows
    // were usable or the overlay below later fails. Start the interval now;
    // otherwise a maintenance-shaped catalog or a failed state write makes
    // the timer retry the provider on every tick.
    if let Some(ScanInterval {
        last_read: path, ..
    }) = interval.as_ref()
    {
        discovery::record_scan_attempt(path, provider, SystemTime::now())?;
    }
    if let Some(note) = unreadable {
        write_scan_outcome(outcome_file.as_deref(), "catalog-unreadable");
        if scan_state_file.is_some() && scan_config.is_some() {
            return Err(note);
        }
        eprintln!("llmux-import: {note}");
        return Ok(());
    }
    // A park row keyed by a deployment id changes no verdict; say so, once
    // per row, so the operator can map it to the model id.
    if let Some(file) = &leg_state {
        for id in discovery::unmatched_balance_402_ids(file, &rows, std::time::SystemTime::now()) {
            eprintln!(
                "leg state: balance_402 row {id} matches no catalog model id; park rows are keyed by deployment id, pass the model id"
            );
        }
    }
    for row in &rows {
        let verdict = row
            .verdict
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unverified".to_string());
        // A 402 parks the leg; name which kind so the operator can tell a
        // subscription-only model from an empty balance.
        let park = row
            .park_reason
            .map(|reason| format!("\tpark={}", reason.code()))
            .unwrap_or_default();
        // FREE_UNTIL is the offer's end from provider metadata, or
        // `unknown` when the provider gave none.
        let free_until = row
            .free_until
            .map(|until| {
                format!(
                    "{} ({})",
                    rfc3339(until),
                    row.free_until_source.unwrap_or("?")
                )
            })
            .unwrap_or_else(|| "unknown".to_string());
        // An account daily quota row also names its deduction rate, so the
        // operator can order candidates by how fast they spend the quota.
        let rate = row
            .quota_multiplier_milli
            .map(|milli| format!("\tquota_multiplier={}", milli as f64 / 1_000.0))
            .unwrap_or_default();
        println!(
            "candidate {}\tlisted={}\tverdict={}{park}\tfree_until={}{rate}\tevidence={}",
            row.id, row.listed, verdict, free_until, row.evidence
        );
    }
    // A probing scan writes its own admission evidence here: only a
    // `usage.cost == 0` answer becomes a sidecar entry, so a newly published
    // `:free` variant is adopted without a hand-written file. The write
    // happens before the completion outcome: a failure fails this run.
    if let Some(path) = evidence_file.as_deref() {
        let written =
            llmux_import::write_xplabs_free_variant_evidence(path, &rows, SystemTime::now())
                .map_err(|e| format!("--scan-evidence-file: {e}"))?;
        eprintln!(
            "scan evidence: wrote {written} measured-zero XPLabs free variant(s) to {}",
            path.display()
        );
    }
    // Close the loop: with the gateway's config and the effective leg state
    // path, this scan becomes the state the server re-reads on its own timer.
    if let (Some(state_path), Some(config)) = (scan_state_file.as_deref(), scan_config.as_ref()) {
        // Only the scanned provider's legs: the scan says nothing about
        // any other provider, so their rows stay as they are. A reviewed
        // service can serve deployments on a host other than its catalog
        // URL (Kenari, 100milionseek): match those too.
        let shared_verdicts = matches!(scan, llmux_import::discovery::ScanPlan::Catalog { .. });
        let mut configured =
            configured_legs(config, &scan_hosts, credential.as_deref(), shared_verdicts)?;
        if scan.is_experlabs_metadata_only() {
            let targets = experlabs_bare_flash_target_ids(config, &scan_hosts);
            configured.retain(|leg| targets.iter().any(|id| id == &leg.id) && leg.probe_scope);
        }
        let partial_catalog = scan.is_partial_catalog();
        let diff = llmux_types::LegStateFile::replace_locked(state_path, |previous| {
            let now = std::time::SystemTime::now();
            if partial_catalog {
                discovery::overlay::reconcile_partial_with_diff(&configured, &rows, &previous, now)
            } else {
                discovery::overlay::reconcile_with_diff(&configured, &rows, &previous, now)
            }
        })
        .map_err(|e| format!("could not update leg state {}: {e}", state_path.display()))?;
        for change in &diff {
            eprintln!("leg state: {change:?}");
        }
    }
    // Coverage is separate from the attempt timestamp and is true only
    // after every requested state update succeeded. If this bookkeeping
    // write fails, no completion outcome is published either: that is an
    // operational failure, not a partially usable scan.
    if let Some(ScanInterval {
        last_read: path, ..
    }) = interval.as_ref()
    {
        discovery::record_scan_coverage(path, provider, SystemTime::now())?;
    }
    write_scan_outcome(outcome_file.as_deref(), "completed");
    Ok(())
}

/// The canonical service host a scan reads. `provider` in a runtime config
/// is the wire protocol (`openai_compatible` for several free services), not
/// the service; the base URL host is the only service identity the config
/// carries.
fn scan_service_host(scan: &llmux_import::discovery::ScanPlan) -> Result<&'static str, String> {
    let url = match scan {
        llmux_import::discovery::ScanPlan::Experlabs { .. } => {
            llmux_import::discovery::EXPERLABS_API
        }
        llmux_import::discovery::ScanPlan::Catalog { adapter, .. } => adapter.url,
    };
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| "scan provider url must be absolute".to_string())?;
    rest.split('/')
        .next()
        .and_then(|authority| authority.split(':').next())
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "scan provider url must have a host".to_string())
}

/// Every host whose deployments this scan speaks for: the catalog host and
/// the reviewed serving hosts the config validator already treats as the
/// same service.
fn scan_service_hosts(
    scan: &llmux_import::discovery::ScanPlan,
) -> Result<Vec<&'static str>, String> {
    let mut hosts = vec![scan_service_host(scan)?];
    if let llmux_import::discovery::ScanPlan::Catalog { provider, .. } = scan {
        hosts.extend_from_slice(reviewed_serving_hosts(provider));
    }
    Ok(hosts)
}

/// A provider's deployments can serve from a host that differs from the
/// catalog URL. `FREE_MARKED_HOSTS` in `llmux-config` pins both pairs; the
/// scan must match them or an empty catalog can never park the deployment.
fn reviewed_serving_hosts(provider: &str) -> &'static [&'static str] {
    match provider {
        "kenari" => &["api.kenari.dev"],
        "100milionseek" => &["100milionseek.com"],
        _ => &[],
    }
}

fn deployment_on_service_hosts(dep: &llmux_types::Deployment, service_hosts: &[&str]) -> bool {
    dep.base_url
        .host()
        .is_some_and(|host| service_hosts.contains(&host))
}

/// The deployment ids the bare-flash entitlement verdict may touch. The
/// shape is structural, not a list of customer-facing names: any deployment
/// on the scanned Experiential service that still sends the exact bare
/// upstream slug is the same paid capacity, whether its model is canonical,
/// fast, an alias, or a name added after this guard. Exact
/// `deepseek-v4.1-flash-1017`, other upstream ids, and other services stay
/// outside because they are not that capacity.
fn experlabs_bare_flash_target_ids(
    config: &llmux_config::RuntimeConfig,
    service_hosts: &[&str],
) -> Vec<String> {
    let mut ids: Vec<String> = config
        .deployments
        .iter()
        .filter(|dep| {
            dep.upstream_model.as_ref() == llmux_import::discovery::EXPERLABS_BARE_FLASH
                && deployment_on_service_hosts(dep, service_hosts)
        })
        .map(|dep| dep.id.to_string())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The configured legs of the gateway's config that belong to the scanned
/// service, as the overlay sees them.
fn configured_legs(
    config: &llmux_config::RuntimeConfig,
    service_hosts: &[&str],
    scan_credential: Option<&str>,
    shared_verdicts: bool,
) -> Result<Vec<llmux_import::discovery::overlay::ConfiguredLeg>, String> {
    Ok(config
        .deployments
        .iter()
        .filter(|dep| deployment_on_service_hosts(dep, service_hosts))
        .map(|dep| llmux_import::discovery::overlay::ConfiguredLeg {
            id: dep.id.to_string(),
            upstream_model: dep.upstream_model.to_string(),
            billing: dep.billing,
            free_until: dep.free_until,
            probe_scope: scan_credential
                .is_none_or(|credential| dep.credential.as_ref() == credential),
            shared_verdicts,
        })
        .collect())
}

/// Run the fail-closed write when this scan has enough operator context to
/// know which legs it owns. Missing config or state-path context keeps the
/// original scan error unchanged; there is nowhere trustworthy to write.
fn maybe_experlabs_bare_flash_fail_closed(
    metadata_only: bool,
    config: Option<&llmux_config::RuntimeConfig>,
    state_path: Option<&std::path::Path>,
    service_hosts: &[&str],
    scan_credential: Option<&str>,
    cause: &str,
) -> Result<bool, String> {
    if !metadata_only {
        return Ok(false);
    }
    let (Some(config), Some(state_path)) = (config, state_path) else {
        return Ok(false);
    };
    experlabs_bare_flash_fail_closed(config, service_hosts, scan_credential, state_path, cause)
}

/// Fail closed when the metadata-only Experiential scan cannot establish
/// whether exact bare flash is free. The scan still fails afterward so the
/// journal shows the outage; these rows only stop unpaid dispatches while
/// the account verdict is unknown. The row is scoped to the credential whose
/// account the scan selected (`probe_scope`); when no credential was needed
/// because the target set has one credential, that is every target. When the
/// account is ambiguous, no positive evidence exists for any target, so all
/// structural targets close rather than borrowing one account's verdict.
fn experlabs_bare_flash_fail_closed(
    config: &llmux_config::RuntimeConfig,
    service_hosts: &[&str],
    scan_credential: Option<&str>,
    state_path: &std::path::Path,
    cause: &str,
) -> Result<bool, String> {
    let targets = experlabs_bare_flash_target_ids(config, service_hosts);
    if targets.is_empty() {
        return Ok(false);
    }
    let mut configured = configured_legs(config, service_hosts, scan_credential, false)?;
    configured.retain(|leg| targets.iter().any(|id| id == &leg.id) && leg.probe_scope);
    if configured.is_empty() {
        return Ok(false);
    }
    let rows = vec![llmux_import::discovery::ScanRow {
        id: llmux_import::discovery::EXPERLABS_BARE_FLASH.to_string(),
        evidence: format!("free entitlement not established: {cause}"),
        listed: false,
        verdict: Some(llmux_import::discovery::ProbeVerdict::Billed),
        park_reason: None,
        free_until: None,
        free_until_source: None,
        quota_multiplier_milli: None,
    }];
    let count = configured.len();
    let diff = llmux_types::LegStateFile::replace_locked(state_path, |previous| {
        llmux_import::discovery::overlay::reconcile_partial_with_diff(
            &configured,
            &rows,
            &previous,
            SystemTime::now(),
        )
    })
    .map_err(|e| {
        format!(
            "could not fail closed in leg state {}: {e}",
            state_path.display()
        )
    })?;
    for change in &diff {
        eprintln!("leg state: {change:?}");
    }
    eprintln!(
        "scan experlabs: free entitlement not established; parked {count} bare-flash target deployment(s) fail-closed"
    );
    Ok(true)
}

/// One upstream model id per line; blank lines and `#` comments are
/// ignored. These are the ids the operator's config already routes, so a
/// free id missing from the file is an adoption candidate, not an adoption.
fn configured_ids(path: Option<&std::path::Path>) -> Result<Vec<String>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text =
        fs::read_to_string(path).map_err(|_| "could not read --scan-configured".to_string())?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect())
}

fn verify_free_legs(
    config: &std::path::Path,
    request_log: Option<&std::path::Path>,
    probe_budget: u32,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let report = runtime.block_on(llmux_import::verify_free::verify_config(
        config,
        request_log,
        llmux_import::verify_free::VerifyOptions { probe_budget },
    ))?;
    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    println!("{json}");
    // The free-limit ledger table is part of the check: a ledger past 90%
    // of its cap with a leg still active would send traffic into a spent
    // free quota, so that is a failure even when every free leg verifies.
    if let Some(error) = &report.ledger_error {
        eprintln!("llmux-import: --verify-free: leg state file: {error}");
        return Err("the free-limit ledger table could not be read".into());
    }
    if report.ledger_overrun {
        let scopes: Vec<&str> = report
            .ledgers
            .iter()
            .filter(|view| !view.active_past_threshold.is_empty())
            .map(|view| view.scope.as_str())
            .collect();
        return Err(format!(
            "free-limit ledger past 90% with an active leg: {}",
            scopes.join(", ")
        ));
    }
    // A free leg still enabled after the free offer's announced end is a
    // contradiction the operator must resolve: the table is still printed,
    // but the run fails so a timer or CI check notices.
    let lapsed = report
        .legs
        .iter()
        .filter(|row| row.free_status == FreeStatus::FreeExpiredStillActive)
        .count();
    if lapsed > 0 {
        // `main` exits with `process::exit`, which does not flush a piped
        // stdout; the table is the evidence, so flush it before the error.
        use std::io::Write as _;
        std::io::stdout().flush().ok();
        return Err(format!(
            "FREE_EXPIRED_STILL_ACTIVE: {lapsed} free leg(s) are enabled after their free end"
        ));
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("llmux-import: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    /// A refused read (429) counts as a read; any other failure does not.
    #[test]
    fn only_a_429_counts_as_a_read() {
        assert!(llmux_import::discovery::is_rate_limited(
            "GET https://catalog.example/v1/models: 429"
        ));
        assert!(!llmux_import::discovery::is_rate_limited(
            "GET https://catalog.example/v1/models: 500"
        ));
        assert!(!llmux_import::discovery::is_rate_limited(
            "GET https://catalog.example/v1/models: timed out after 20s"
        ));
    }
}
