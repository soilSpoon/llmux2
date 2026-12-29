use llmux_config::ConfigInventory;
use llmux_types::Billing;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const DB_FIXTURE: &str = include_str!("fixtures/db-dump.json");

fn trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[credentials]]
id = "cantrust-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CANTRUST_KEY"

[[credentials]]
id = "freemodel-zero"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_FREEMODEL_KEY"

[[shared_quotas]]
name = "cantrust-free"
rpm = 15

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5", "anthropic/claude-haiku-5-5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0

[[models]]
name = "claude-haiku-4.5"
aliases = ["haiku-4.5"]

[[models.deployments]]
id = "cantrust-claude-haiku-4-5"
credential = "cantrust-free"
shared_quota = "cantrust-free"
upstream_model = "anthropic/claude-haiku-4.5"
base_url = "https://cantrust.example/v1"
billing = "free"
priority = 0

[[models]]
name = "claude-fable-5.1"
aliases = ["fable-5.1", "anthropic/claude-fable-5.1"]

[[models.deployments]]
id = "cantrust-claude-fable-5-1"
credential = "cantrust-free"
shared_quota = "cantrust-free"
upstream_model = "anthropic/claude-fable-5.1"
base_url = "https://cantrust.example/v1"
billing = "free"
priority = 0

[[models.deployments]]
id = "freemodel-claude-fable-5-1"
credential = "freemodel-zero"
upstream_model = "claude-fable-5-1"
base_url = "https://freemodel.example/v1"
billing = "free"
priority = 1
"#
}

fn trusted_single(credential_disabled: bool, expires_at: Option<&str>) -> String {
    let disabled = if credential_disabled {
        "disabled = true\n"
    } else {
        ""
    };
    let expires = expires_at
        .map(|stamp| format!("expires_at = {stamp}\n"))
        .unwrap_or_default();
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"
{disabled}
[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0
{expires}"#
    )
}

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path
}

fn run_import(dir: &Path, trusted: &Path, output: &Path, extra: &[PathBuf]) -> Output {
    run_import_input(dir, DB_FIXTURE, trusted, output, extra)
}

fn run_import_input(
    dir: &Path,
    input_text: &str,
    trusted: &Path,
    output: &Path,
    extra: &[PathBuf],
) -> Output {
    run_import_input_with_env(dir, input_text, trusted, output, extra, &[])
}

fn run_import_acp(dir: &Path, trusted: &Path, output: &Path, extra: &[PathBuf]) -> Output {
    run_import_input_with_env(
        dir,
        DB_FIXTURE,
        trusted,
        output,
        extra,
        &[
            ("TRUSTED_AGENT_KEY", "synthetic-trusted-agent-key"),
            ("CHANGED_AGENT_KEY", "synthetic-changed-agent-key"),
        ],
    )
}

fn run_import_input_with_env(
    dir: &Path,
    input_text: &str,
    trusted: &Path,
    output: &Path,
    extra: &[PathBuf],
    env: &[(&str, &str)],
) -> Output {
    let input = write(dir, "export.json", input_text);
    let mut command = Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .arg("--input")
        .arg(input)
        .arg("--output")
        .arg(output)
        .arg("--secrets-dir")
        .arg(dir.join("secrets"))
        .arg("--trusted-config")
        .arg(trusted);
    for arg in extra {
        command.arg(arg);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn run_verify(dir: &Path, trusted: &Path, config: &Path, extra: &[PathBuf]) -> Output {
    run_verify_with_env(dir, trusted, config, extra, &[])
}

fn run_verify_acp(dir: &Path, trusted: &Path, config: &Path, extra: &[PathBuf]) -> Output {
    run_verify_with_env(
        dir,
        trusted,
        config,
        extra,
        &[
            ("TRUSTED_AGENT_KEY", "synthetic-trusted-agent-key"),
            ("CHANGED_AGENT_KEY", "synthetic-changed-agent-key"),
        ],
    )
}

/// The guard as the wrapper runs it: the released binary over the config the
/// patch stage wrote.
fn run_verify_with_env(
    dir: &Path,
    trusted: &Path,
    config: &Path,
    extra: &[PathBuf],
    env: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .arg("--verify-trusted")
        .arg(config)
        .arg("--trusted-config")
        .arg(trusted)
        .arg("--secrets-dir")
        .arg(dir.join("secrets"));
    for arg in extra {
        command.arg(arg);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn model<'a>(
    inventory: &'a ConfigInventory,
    name: &str,
) -> Option<&'a llmux_config::ModelInventory> {
    inventory
        .models
        .iter()
        .find(|model| model.name.as_ref() == name)
}

#[test]
fn anonymous_auth_none_trusted_config_without_credentials_is_restored() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models]]
name = "claude-haiku-5.5"
aliases = ["haiku-5.5"]

[[models.deployments]]
id = "anonymous-claude-haiku-5-5"
auth = "none"
provider = "openai_compat"
base_url = "https://anon-free.example/v1"
upstream_model = "claude-haiku-5-5"
billing = "free"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("anonymous-claude-haiku-5-5"));
    assert!(text.contains("auth = \"none\""));
    assert!(!text.contains("credentials = null"));
}

#[test]
fn credentialed_trusted_config_still_restores_as_control() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let haiku = model(&inventory, "claude-haiku-5.5").unwrap();
    assert!(haiku
        .deployments
        .iter()
        .any(|deployment| deployment.id.as_ref() == "deepai-claude-haiku-5-5"));
}

/// A route the parked list names is absent on purpose. The trusted-config
/// guard must not put it back, and must not read its absence as a regression.
/// This export carries no leg for that model, so the import also reports the
/// entry as not served: the guard still leaves the model out, because the
/// parked route is the only one it would have restored.
#[test]
fn a_parked_leg_is_not_restored_and_its_absence_is_not_a_regression() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let parked = write(
        dir.path(),
        "parked-legs.toml",
        r#"schema_version = 1

[[parked]]
deployment = "deepai-claude-haiku-5-5"
model = "claude-haiku-5.5"
credential = "deepai-free"
reason = "regeneration_flips_billing_free_to_billed"
evidence_date = "2026-12-28"
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--parked-legs"), parked],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(
        inventory
            .models
            .iter()
            .flat_map(|entry| entry.deployments.iter())
            .all(|deployment| deployment.id.as_ref() != "deepai-claude-haiku-5-5"),
        "the parked route was restored from the trusted config"
    );
    assert!(
        model(&inventory, "claude-haiku-5.5").is_none(),
        "the model left with its only leg"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("they stay parked"),
        "the parked entry must be read and reported: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A restored free route may bind a credit pool instead of a request-limit
/// quota. Its pool definition must travel with the route, or regeneration
/// rejects a config the runtime loader and the inventory both accept.
#[test]
fn trusted_free_route_on_a_credit_pool_is_restored_with_its_pool() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replacen(
        "upstream_model = \"claude-haiku-5-5\"\n",
        "upstream_model = \"claude-haiku-5-5\"\nshared_quota = \"deepai-credit\"\n",
        1,
    );
    let trusted_text = format!(
        "{trusted_text}\n[[credit_pools]]\nname = \"deepai-credit\"\nreserve_micros_per_request = 1000\nbudget_micros = 1000000\nreset_at = 2099-01-01T00:00:00Z\nvalid_until = 2099-01-01T00:00:00Z\n"
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let restored: toml::Value = toml::from_str(&std::fs::read_to_string(&output_path).unwrap())
        .expect("the restored config must parse as TOML");
    let pools = restored["credit_pools"]
        .as_array()
        .expect("credit_pools preserved");
    assert!(pools
        .iter()
        .any(|pool| pool["name"].as_str() == Some("deepai-credit")));
    let bound = restored["models"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|model| model["deployments"].as_array().into_iter().flatten())
        .any(|route| {
            route["id"].as_str() == Some("deepai-claude-haiku-5-5")
                && route["shared_quota"].as_str() == Some("deepai-credit")
        });
    assert!(bound, "the restored route keeps its credit pool binding");
    ConfigInventory::load(&output_path).expect("the restored inventory keeps its pool");
}

#[test]
fn trusted_same_version_free_models_aliases_and_additional_paths_survive_regen() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(inventory
        .shared_quotas
        .keys()
        .any(|name| name.as_ref() == "cantrust-free"));

    let haiku55 = model(&inventory, "claude-haiku-5.5").unwrap();
    assert!(haiku55
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == "haiku-5.5"));
    assert!(haiku55
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == "anthropic/claude-haiku-5-5"));
    assert!(haiku55.deployments.iter().any(|deployment| {
        deployment.upstream_model.as_ref() == "claude-haiku-5-5"
            && deployment.billing == Billing::Free
    }));

    let haiku45 = model(&inventory, "claude-haiku-4.5").unwrap();
    assert!(haiku45
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == "haiku-4.5"));
    assert!(haiku45.deployments.iter().any(|deployment| {
        deployment.upstream_model.as_ref() == "anthropic/claude-haiku-4.5"
            && deployment.billing == Billing::Free
    }));

    let fable = model(&inventory, "claude-fable-5.1").unwrap();
    assert!(fable
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == "fable-5.1"));
    assert!(fable
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == "anthropic/claude-fable-5.1"));
    let free_upstreams: Vec<_> = fable
        .deployments
        .iter()
        .filter(|deployment| deployment.billing == Billing::Free)
        .map(|deployment| deployment.upstream_model.as_ref())
        .collect();
    assert_eq!(
        free_upstreams,
        ["anthropic/claude-fable-5.1", "claude-fable-5-1"]
    );
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(!text.contains("TRUSTED_DEEPAI_KEY-value"));
}

/// The served slot answered to `cfp/zai-org/glm-4.7-flash` as an alias of
/// `glm-4.7-flash`. The export promoted that spelling to a model name of its
/// own with a direct free leg, the crossing that stopped the 2026-12-29 prune.
fn alias_taken_by_candidate_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"cfp-id","name":"cfp/zai-org/glm-4.7-flash","data":{"name":"cfp/zai-org/glm-4.7-flash","strategy":"priority","models":["openai/flash"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[]
    }"#
    .to_owned()
}

fn alias_taken_trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"
aliases = ["cfp/zai-org/glm-4.7-flash", "cfpd/zai-org/glm-4.7-flash"]

[[models.deployments]]
id = "cfp-glm-4-7-flash"
credential = "cfp-free"
upstream_model = "glm-4.7-flash"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#
}

/// llmux keeps model names and aliases in one global table. The export owns the
/// spelling, so the served alias that now names another model is left out with
/// a warning instead of restored into a config that cannot load. The other
/// served alias still comes back.
const COLLIDING_MODEL: &str = "cfp/zai-org/glm-4.7-flash";
const COLLIDED_MODEL: &str = "glm-4.7-flash";
const SERVED_ALIAS_KEPT: &str = "cfpd/zai-org/glm-4.7-flash";

#[test]
fn a_trusted_alias_that_already_names_a_candidate_model_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", alias_taken_trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &alias_taken_by_candidate_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();

    let candidate = model(&inventory, COLLIDING_MODEL).unwrap();
    assert!(!candidate.deployments.is_empty());

    let served = model(&inventory, COLLIDED_MODEL).unwrap();
    let aliases: Vec<String> = served
        .aliases
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    assert!(!aliases
        .iter()
        .any(|alias| alias.as_str() == COLLIDING_MODEL));
    assert!(aliases
        .iter()
        .any(|alias| alias.as_str() == SERVED_ALIAS_KEPT));
    assert!(served.deployments.iter().any(|deployment| {
        deployment.upstream_model.as_ref() == COLLIDED_MODEL && deployment.billing == Billing::Free
    }));

    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = "model glm-4.7-flash: trusted alias cfp/zai-org/glm-4.7-flash already names model cfp/zai-org/glm-4.7-flash; not restored";
    assert!(
        stderr.contains(expected),
        "the warning must name the spelling left out: {stderr}"
    );
}

/// The rule reads names and aliases, never legs. The same crossing is
/// reproduced and settled whether the candidate carries the OmniRoute fallback
/// the serving slot used to hold or none of it: no leg id, credential, provider
/// or fallback flag is special-cased.
#[test]
fn a_collision_is_skipped_the_same_way_with_or_without_an_omniroute_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", alias_taken_trusted_config());
    let key = write(dir.path(), "omni-key", "synthetic-omniroute");
    let runs: [(&str, Vec<PathBuf>); 2] = [
        ("without-omniroute", Vec::new()),
        (
            "with-omniroute",
            vec![
                PathBuf::from("--omniroute-fallback"),
                PathBuf::from("http://127.0.0.1:20128/v1"),
                PathBuf::from("--omniroute-key"),
                PathBuf::from(format!("file:{}", key.display())),
            ],
        ),
    ];
    for (label, extra) in runs {
        let output_path = dir.path().join(format!("out-{label}.toml"));
        let output = run_import_input(
            dir.path(),
            &alias_taken_by_candidate_export(),
            &trusted,
            &output_path,
            &extra,
        );
        assert_success(&output);
        let inventory = ConfigInventory::load(&output_path).unwrap();
        let served = model(&inventory, COLLIDED_MODEL).unwrap();
        let aliases: Vec<String> = served
            .aliases
            .iter()
            .map(|alias| alias.to_string())
            .collect();
        assert!(
            !aliases
                .iter()
                .any(|alias| alias.as_str() == COLLIDING_MODEL),
            "{label}: the spelled alias must stay out"
        );
        assert!(
            served.deployments.iter().any(|deployment| {
                deployment.billing == Billing::Free
                    && deployment.upstream_model.as_ref() == COLLIDED_MODEL
            }),
            "{label}: the free served leg must survive either shape"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = "model glm-4.7-flash: trusted alias cfp/zai-org/glm-4.7-flash already names model cfp/zai-org/glm-4.7-flash; not restored";
        assert!(
            stderr.contains(expected),
            "{label}: the warning must be the same: {stderr}"
        );
        let text = fs::read_to_string(&output_path).unwrap();
        assert_eq!(
            text.to_ascii_lowercase().contains("omniroute"),
            label == "with-omniroute",
            "{label}: only the requested shape may carry the fallback"
        );
    }
}

/// The reverse crossing: the export answers to the served model's name as an
/// alias of another model. Dropping one alias cannot settle a model-name clash,
/// so the whole model stays out with a warning, and the post-patch guard reads
/// its absence as a warning rather than a regression.
fn name_taken_by_candidate_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"other-id","name":"other","data":{"name":"other","strategy":"priority","models":["openai/other"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"glm-4.7-flash","combo_id":"other-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

#[test]
fn a_trusted_model_name_already_answered_by_a_candidate_alias_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", alias_taken_trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &name_taken_by_candidate_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();

    assert!(model(&inventory, COLLIDED_MODEL).is_none());
    let other = model(&inventory, "other").unwrap();
    assert!(other
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == COLLIDED_MODEL));

    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = "model glm-4.7-flash: trusted model name glm-4.7-flash already names model other; not restored";
    assert!(
        stderr.contains(expected),
        "the warning must name the spelling left out: {stderr}"
    );
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    let verify_stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        verify_stderr.contains("not in the patched config"),
        "an absent collided model must stay a warning, not a refusal: {verify_stderr}"
    );
    assert!(verify.status.success(), "{verify_stderr}");
}

/// The served slot holds `openai-pin-0` as a free route. Regeneration writes the
/// same id from the export as a billed leg, and no declared site rule owns that
/// change: the class was lost in the candidate itself. The import repairs and
/// records the deferred judgment; `--verify-trusted` is the stage that refuses
/// it on the config that would ship.
fn lost_free_class_trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "upstream-fast"
kind = "api_key"
provider = "openai"
key = "env:TRUSTED_UPSTREAM_FAST"

[[models]]
name = "openai/pin"

[[models.deployments]]
id = "openai-pin-0"
credential = "upstream-fast"
upstream_model = "pin"
base_url = "https://api.openai.com/v1"
billing = "free"
priority = 0
"#
}

#[test]
fn a_route_that_lost_its_free_class_is_refused_after_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", lost_free_class_trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("judged after the site patch"),
        "the import must record the deferred judgment: {stderr}"
    );
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "the post-patch guard accepted a served free route that lost its class: {}",
        fs::read_to_string(&output_path).unwrap()
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        stderr.contains("trusted free route") && stderr.contains("conflict"),
        "unexpected failure: {stderr}"
    );
}

/// The site overlay writes the same leg the served slot holds, with the class
/// regeneration produces before any declared rule runs: a class rule turns
/// this leg free afterwards.
const SITE_CLASS_OVERLAY: &str = r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "billed"
priority = 0
"#;

fn leg_billing(document: &toml::Value, model: &str, id: &str) -> Option<String> {
    document["models"]
        .as_array()?
        .iter()
        .find(|entry| entry["name"].as_str() == Some(model))?
        .get("deployments")?
        .as_array()?
        .iter()
        .find(|deployment| deployment["id"].as_str() == Some(id))
        .and_then(|deployment| deployment["billing"].as_str())
        .map(str::to_owned)
}

/// A declared site rule owns the class of a leg it names, and that rule runs
/// on the candidate after regeneration. A guard that compares the pre-patch
/// candidate with the served slot therefore reports every leg a rule
/// classifies as a regression. The restore stage must leave the regenerated
/// class alone and the post-patch guard must decide it.
#[test]
fn a_site_class_difference_is_deferred_until_the_patch_runs() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(dir.path(), "site.toml", SITE_CLASS_OVERLAY);
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let candidate: toml::Value =
        toml::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
    assert_eq!(
        leg_billing(&candidate, "claude-haiku-5.5", "deepai-claude-haiku-5-5"),
        Some("billed".to_owned()),
        "the restore stage overwrote the regenerated class with the served one"
    );
}

#[test]
fn intentional_disable_expiry_and_exclusion_do_not_reactivate_free_models() {
    for (name, trusted, exclude) in [
        ("disabled", trusted_single(true, None), None),
        (
            "expired",
            trusted_single(false, Some("2020-01-01T00:00:00Z")),
            None,
        ),
        (
            "excluded",
            trusted_single(false, None),
            Some("[\"claude-haiku-5.5\"]"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let trusted = write(dir.path(), "trusted.toml", &trusted);
        let output_path = dir.path().join("out.toml");
        let mut extra = Vec::new();
        if let Some(list) = exclude {
            let dead = write(dir.path(), "dead.json", list);
            extra.push(PathBuf::from("--exclude-models"));
            extra.push(dead);
        }
        let output = run_import(dir.path(), &trusted, &output_path, &extra);
        assert_success(&output);
        let inventory = ConfigInventory::load(&output_path).unwrap();
        assert!(
            model(&inventory, "claude-haiku-5.5").is_none(),
            "{name}: stopped or excluded model reactivated"
        );
    }
}

#[test]
fn regenerated_disabled_credential_is_respected_without_reactivation() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"
disabled = true
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(inventory.credentials["deepai-free"].disabled);
    assert!(
        model(&inventory, "claude-haiku-5.5").is_none(),
        "an explicitly stopped trusted route must not be reinserted as inert state"
    );
}

#[test]
fn regenerated_deployment_expiry_is_an_intentional_stop() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("expires_at = 2020-01-01T00:00:00Z"),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let haiku = model(&inventory, "claude-haiku-5.5").unwrap();
    assert!(haiku.deployments.iter().all(|deployment| {
        deployment
            .expires_at
            .is_some_and(|expires| expires <= std::time::SystemTime::now())
    }));
}

fn trusted_with_base_url(base_url: &str) -> String {
    trusted_single(false, None).replace("https://deepai.example/v1", base_url)
}

#[test]
fn forbidden_host_case_spellings_are_not_resurrected() {
    for (name, base_url) in [
        ("lowercase", "https://api.anthropic.com/v1"),
        ("uppercase", "https://API.ANTHROPIC.COM/v1"),
        ("mixed-case", "https://Api.Anthropic.Com/v1"),
        ("trailing-dot", "https://api.anthropic.com./v1"),
        ("uppercase-trailing-dot", "https://API.ANTHROPIC.COM./v1"),
        ("openrouter", "https://openrouter.ai/api/v1"),
        (
            "openrouter-uppercased-trailing-dot",
            "https://OPENROUTER.AI./api/v1",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let trusted = write(dir.path(), "trusted.toml", &trusted_with_base_url(base_url));
        let output_path = dir.path().join("out.toml");
        let output = run_import(dir.path(), &trusted, &output_path, &[]);
        assert_success(&output);
        let inventory = ConfigInventory::load(&output_path).unwrap();
        assert!(
            model(&inventory, "claude-haiku-5.5").is_none(),
            "{name}: forbidden host spelling reactivated"
        );
    }
}

#[test]
fn anthropic_host_lookalike_is_not_overblocked() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        &trusted_with_base_url("https://api.anthropic.com.evil.example/v1"),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(
        model(&inventory, "claude-haiku-5.5").is_some(),
        "unrelated lookalike host was blocked"
    );
}

#[test]
fn cross_version_antigravity_and_direct_anthropic_routes_are_not_resurrected() {
    let cross_version = trusted_single(false, None).replace(
        "upstream_model = \"claude-haiku-5-5\"",
        "upstream_model = \"claude-haiku-4-5\"",
    );
    let direct_anthropic = trusted_single(false, None)
        .replace("provider = \"openai_compat\"", "provider = \"anthropic\"");
    let antigravity = trusted_single(false, None)
        .replace("provider = \"openai_compat\"", "provider = \"antigravity\"")
        // A native antigravity route is only valid on the official Cloud Code
        // host, so the parked route is expressed on that host. The assertion
        // below is unchanged: the parked route must still not be resurrected.
        .replace(
            "https://deepai.example/v1",
            "https://daily-cloudcode-pa.googleapis.com",
        );
    for (name, trusted) in [
        ("cross-version", cross_version),
        ("direct-anthropic", direct_anthropic),
        ("antigravity", antigravity),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let trusted = write(dir.path(), "trusted.toml", &trusted);
        let output_path = dir.path().join("out.toml");
        let output = run_import(dir.path(), &trusted, &output_path, &[]);
        assert_success(&output);
        let inventory = ConfigInventory::load(&output_path).unwrap();
        assert!(
            model(&inventory, "claude-haiku-5.5").is_none(),
            "{name}: forbidden or cross-version route reactivated"
        );
    }
}

#[test]
fn repeated_regeneration_with_the_previous_output_is_byte_for_byte_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_config());
    let first_path = dir.path().join("first.toml");
    let first = run_import(dir.path(), &trusted, &first_path, &[]);
    assert_success(&first);

    let second_path = dir.path().join("second.toml");
    let second = run_import(dir.path(), &first_path, &second_path, &[]);
    assert_success(&second);
    assert_eq!(
        fs::read(&first_path).unwrap(),
        fs::read(&second_path).unwrap(),
        "regeneration changed bytes when the previous output became trusted input"
    );
}

#[test]
fn empty_export_can_be_recovered_from_trusted_free_routes() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_config());
    let output_path = dir.path().join("out.toml");
    let empty_export = r#"{"api_keys":[{"id":"client","key":"test-db-client-secret","is_active":1,"allowed_models":[]}]}"#;
    let output = run_import_input(dir.path(), empty_export, &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(model(&inventory, "claude-haiku-5.5").is_some());
    assert!(model(&inventory, "claude-haiku-4.5").is_some());
    assert!(model(&inventory, "claude-fable-5.1").is_some());
}

#[test]
fn a_replaced_credential_identity_is_refused_after_the_patch_and_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:REPLACEMENT_PAID_KEY"
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    // The site's row is the input to a declared rule, not a regression to stop
    // the import: it survives untouched for the post-patch guard to judge.
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("env:REPLACEMENT_PAID_KEY"), "{text}");
    assert!(!text.contains("env:TRUSTED_DEEPAI_KEY"), "{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("judged after the site patch"),
        "the import must record the deferred judgment: {stderr}"
    );
    assert!(!stderr.contains("REPLACEMENT_PAID_KEY-value"));
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "the post-patch guard accepted a replaced authentication identity"
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        stderr.contains("authentication identity changed"),
        "{stderr}"
    );
    assert!(!stderr.contains("REPLACEMENT_PAID_KEY-value"));
}

#[test]
fn disable_only_overlay_is_completed_but_not_reactivated() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
disabled = true
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(inventory.credentials["deepai-free"].disabled);
}

#[test]
fn persistent_disable_only_overlay_remains_valid_on_repeated_regeneration() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
disabled = true
"#,
    );
    let first_path = dir.path().join("first.toml");
    let first = run_import(
        dir.path(),
        &trusted,
        &first_path,
        &[PathBuf::from("--overlay"), overlay.clone()],
    );
    assert_success(&first);

    let second_path = dir.path().join("second.toml");
    let second = run_import(
        dir.path(),
        &first_path,
        &second_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&second);
    let inventory = ConfigInventory::load(&second_path).unwrap();
    let credential = &inventory.credentials["deepai-free"];
    assert!(credential.disabled);
}

#[test]
fn restored_free_routes_are_prioritized_before_billed_routes() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let haiku = model(&inventory, "claude-haiku-5.5").unwrap();
    let free = haiku
        .deployments
        .iter()
        .find(|deployment| deployment.billing == Billing::Free)
        .unwrap();
    let billed = haiku
        .deployments
        .iter()
        .find(|deployment| deployment.billing != Billing::Free)
        .unwrap();
    assert!(free.priority < billed.priority);
}

#[test]
fn trusted_model_key_restrictions_are_preserved_on_existing_models() {
    let dir = tempfile::tempdir().unwrap();
    let restricted = trusted_single(false, None).replace(
        "name = \"claude-haiku-5.5\"\n",
        "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &restricted);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("allowed_keys"));
    assert!(text.contains("env:TRUSTED_CLIENT_KEY"));
}

#[test]
fn literal_deployment_headers_fail_closed_instead_of_copying_possible_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let with_literal_header = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-api-key = \"Bearer literal-test-token\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &with_literal_header);
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("literal deployment header"), "{stderr}");
    assert!(!stderr.contains("literal-test-token"));
    assert!(!output_path.exists());
}

#[test]
fn restored_free_priority_groups_stay_tied_when_already_ahead_of_billed() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = format!(
        "{}\n[[models.deployments]]\nid = \"deepai-claude-haiku-5-5-second\"\ncredential = \"deepai-free\"\nupstream_model = \"anthropic/claude-haiku-5.5\"\nbase_url = \"https://deepai2.example/v1\"\nbilling = \"free\"\npriority = 0\n",
        trusted_single(false, None)
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 10
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let haiku = model(&inventory, "claude-haiku-5.5").unwrap();
    let free_priorities: Vec<_> = haiku
        .deployments
        .iter()
        .filter(|deployment| deployment.billing == Billing::Free)
        .map(|deployment| deployment.priority)
        .collect();
    assert_eq!(free_priorities, [0, 0]);
}

#[test]
fn literal_headers_on_already_retained_routes_do_not_block_regeneration() {
    let dir = tempfile::tempdir().unwrap();
    let with_literal_header = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-client = \"gateway\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &with_literal_header);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0
headers = { x-client = "gateway" }
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
}

#[test]
fn explicit_credential_stop_skips_missing_literal_header_restoration() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-api-key = \"literal-test-token\", x-tenant = \"env:TRUSTED_TENANT_HEADER\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("").replace(
            "key = \"env:TRUSTED_DEEPAI_KEY\"",
            "key = \"env:TRUSTED_DEEPAI_KEY\"\ndisabled = true",
        ),
    );
    let first_path = dir.path().join("first.toml");
    let first = run_import(
        dir.path(),
        &trusted,
        &first_path,
        &[PathBuf::from("--overlay"), overlay.clone()],
    );
    assert_success(&first);
    let inventory = ConfigInventory::load(&first_path).unwrap();
    assert!(inventory.credentials["deepai-free"].disabled);
    let text = fs::read_to_string(&first_path).unwrap();
    assert!(
        !text.contains("env:TRUSTED_TENANT_HEADER"),
        "a stopped route must not gain a retired header dependency"
    );
    assert!(!text.contains("literal-test-token"));

    let second_path = dir.path().join("second.toml");
    let second = run_import(
        dir.path(),
        &first_path,
        &second_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&second);
    assert_eq!(
        fs::read(&first_path).unwrap(),
        fs::read(&second_path).unwrap(),
        "explicit-stop regeneration must be byte-for-byte idempotent"
    );
}

#[test]
fn reference_header_names_match_case_insensitively_on_retained_routes() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-tenant = \"env:TRUSTED_TENANT_HEADER\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("headers = { X-Tenant = \"env:TRUSTED_TENANT_HEADER\" }"),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
}

#[test]
fn malformed_overlay_headers_fail_instead_of_being_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-tenant = \"env:TRUSTED_TENANT_HEADER\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("headers = \"env:TRUSTED_TENANT_HEADER\""),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert!(!output.status.success());
    assert!(!output_path.exists());
}

#[test]
fn catalog_combos_that_collapse_to_no_deployments_still_restore_trusted_shells() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_config());
    let output_path = dir.path().join("out.toml");
    let collapsed_export = r#"{
      "provider_nodes": [],
      "provider_connections": [],
      "combos": [
        {"id":"combo-haiku55","name":"claude-haiku-5.5","data":{"name":"claude-haiku-5.5","strategy":"priority","models":[{"kind":"model","providerId":"antigravity","model":"claude-haiku-5-5","connectionId":"parked-antigravity"}]}},
        {"id":"combo-haiku45","name":"claude-haiku-4.5","data":{"name":"claude-haiku-4.5","strategy":"priority","models":[{"kind":"model","providerId":"antigravity","model":"claude-haiku-4-5","connectionId":"parked-antigravity"}]}},
        {"id":"combo-fable51","name":"claude-fable-5.1","data":{"name":"claude-fable-5.1","strategy":"priority","models":[{"kind":"model","providerId":"antigravity","model":"claude-fable-5-1","connectionId":"parked-antigravity"}]}}
      ],
      "api_keys": [{"id":"client","key":"test-db-client-secret","is_active":1,"allowed_models":[]}],
      "model_combo_mappings": [],
      "key_value": {}
    }"#;
    let output = run_import_input(dir.path(), collapsed_export, &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    for name in ["claude-haiku-5.5", "claude-haiku-4.5", "claude-fable-5.1"] {
        assert!(
            model(&inventory, name).is_some(),
            "{name} shell was not restored"
        );
    }
}

#[test]
fn disabled_credential_patch_with_quota_is_completed_without_reactivation() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "deepai-free"
disabled = true
quota = { rpm = 10 }
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(inventory.credentials["deepai-free"].disabled);
}

fn retained_route_overlay(extra_deployment_lines: &str) -> String {
    format!(
        r#"[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "deepai-claude-haiku-5-5"
credential = "deepai-free"
upstream_model = "claude-haiku-5-5"
base_url = "https://deepai.example/v1"
billing = "free"
priority = 0
{extra_deployment_lines}
"#
    )
}

#[test]
fn missing_reference_headers_are_restored_on_retained_routes() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-tenant = \"env:TRUSTED_TENANT_HEADER\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(dir.path(), "site.toml", &retained_route_overlay(""));
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("x-tenant"));
    assert!(text.contains("env:TRUSTED_TENANT_HEADER"));
}

#[test]
fn missing_literal_headers_on_retained_routes_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-api-key = \"literal-test-token\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(dir.path(), "site.toml", &retained_route_overlay(""));
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires literal deployment header"),
        "{stderr}"
    );
    assert!(!stderr.contains("literal-test-token"));
    assert!(!output_path.exists());
}

#[test]
fn stopped_route_changed_header_wins_without_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-tenant = \"env:OLD_TENANT\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("headers = { x-tenant = \"env:NEW_TENANT\" }").replace(
            "key = \"env:TRUSTED_DEEPAI_KEY\"",
            "key = \"env:TRUSTED_DEEPAI_KEY\"\ndisabled = true",
        ),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("env:NEW_TENANT"));
    assert!(!text.contains("env:OLD_TENANT"));
}

/// The import keeps what regeneration wrote and the post-patch guard judges it,
/// so the "nothing was declared to change this" case must still pass.
#[test]
fn an_unchanged_served_route_passes_the_post_patch_guard() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_single(false, None));
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert_success(&verify);
}

#[test]
fn a_retained_route_with_another_header_is_refused_after_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "priority = 0\n",
        "priority = 0\nheaders = { x-tenant = \"env:OLD_TENANT\" }\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &retained_route_overlay("headers = { x-tenant = \"env:NEW_TENANT\" }"),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    assert!(fs::read_to_string(&output_path)
        .unwrap()
        .contains("env:NEW_TENANT"));
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "the post-patch guard accepted a served header carrying another value"
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(stderr.contains("header x-tenant conflicts"), "{stderr}");
}

#[test]
fn a_retained_model_with_another_key_restriction_is_refused_after_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "name = \"claude-haiku-5.5\"\n",
        "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay = write(
        dir.path(),
        "site.toml",
        &format!(
            "[server]\nclient_keys = [\"env:TRUSTED_CLIENT_KEY\", \"env:OTHER_CLIENT_KEY\"]\n\n{}",
            retained_route_overlay("").replace(
                "name = \"claude-haiku-5.5\"\n",
                "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:OTHER_CLIENT_KEY\"]\n",
            )
        ),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "the post-patch guard accepted a served client key the served model does not allow"
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(stderr.contains("key restrictions differ"), "{stderr}");
}

#[test]
fn dead_aliases_do_not_match_same_version_routes() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None)
        .replace(
            "aliases = [\"haiku-5.5\"]",
            "aliases = [\"haiku-5.5\", \"retired-alias\"]",
        )
        .replace(
            "upstream_model = \"claude-haiku-5-5\"",
            "upstream_model = \"retired-alias\"",
        );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let dead = write(dir.path(), "dead.json", "[\"retired-alias\"]");
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--exclude-models"), dead],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(
        model(&inventory, "claude-haiku-5.5").is_none(),
        "a dead alias must not make an unrelated upstream spelling eligible"
    );
}

#[test]
fn complete_disabled_credential_does_not_restore_stale_optional_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let trusted_text = trusted_single(false, None).replace(
        "key = \"env:TRUSTED_DEEPAI_KEY\"\n",
        "key = \"env:TRUSTED_DEEPAI_KEY\"\nallowed_upstream_models = [\"claude-haiku-5-5\"]\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let overlay_text = retained_route_overlay("")
        .replace(
            "id = \"deepai-claude-haiku-5-5\"",
            "id = \"overlay-new-model\"",
        )
        .replace(
            "upstream_model = \"claude-haiku-5-5\"",
            "upstream_model = \"new-model\"",
        )
        .replace(
            "key = \"env:TRUSTED_DEEPAI_KEY\"",
            "key = \"env:TRUSTED_DEEPAI_KEY\"\ndisabled = true",
        );
    let overlay = write(dir.path(), "site.toml", &overlay_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(!text.contains("allowed_upstream_models"));
}

fn trusted_acp_identity_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "agent-free"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
args = ["--trusted-mode"]
env = { AGENT_KEY = "env:TRUSTED_AGENT_KEY", AGENT_REGION = "test-region" }
cwd = "/tmp/trusted-agent-cwd"
home = "/tmp/trusted-agent-home"
auth_method = "oauth-personal"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "agent-claude-haiku-5-5"
credential = "agent-free"
upstream_model = "claude-haiku-5-5"
billing = "free"
priority = 0
"#
}

fn acp_identity_overlay() -> &'static str {
    r#"[[credentials]]
id = "agent-free"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
args = ["--trusted-mode"]
env = { AGENT_KEY = "env:TRUSTED_AGENT_KEY", AGENT_REGION = "test-region" }
cwd = "/tmp/trusted-agent-cwd"
home = "/tmp/trusted-agent-home"
auth_method = "oauth-personal"
"#
}

fn assert_acp_identity_mutation_fails_closed(overlay_text: String) {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_acp_identity_config());
    let overlay = write(dir.path(), "site.toml", &overlay_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import_acp(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let verify = run_verify_acp(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "changed ACP authentication identity was accepted"
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        stderr.contains("authentication identity changed"),
        "{stderr}"
    );
}

fn acp_defaults_credential(explicit_defaults: bool) -> String {
    let defaults = if explicit_defaults {
        "args = []\nenv = {}\ncwd = \"/tmp/default-agent-home\"\n"
    } else {
        ""
    };
    format!(
        r#"id = "agent-free"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
{defaults}home = "/tmp/default-agent-home"
"#
    )
}

fn trusted_acp_defaults_config(explicit_defaults: bool) -> String {
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
{}

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "agent-claude-haiku-5-5"
credential = "agent-free"
upstream_model = "claude-haiku-5-5"
billing = "free"
priority = 0
"#,
        acp_defaults_credential(explicit_defaults)
    )
}

fn assert_equivalent_acp_defaults_are_reused(trusted_explicit: bool, overlay_explicit: bool) {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        &trusted_acp_defaults_config(trusted_explicit),
    );
    let overlay = write(
        dir.path(),
        "site.toml",
        &format!(
            "[[credentials]]\n{}",
            acp_defaults_credential(overlay_explicit)
        ),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_acp(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("agent-claude-haiku-5-5"));
}

#[test]
fn explicit_empty_acp_defaults_match_omitted_overlay_defaults() {
    assert_equivalent_acp_defaults_are_reused(true, false);
}

#[test]
fn omitted_acp_defaults_match_explicit_empty_overlay_defaults() {
    assert_equivalent_acp_defaults_are_reused(false, true);
}

#[test]
fn unchanged_acp_authentication_identity_is_reused() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_acp_identity_config());
    let overlay = write(dir.path(), "site.toml", acp_identity_overlay());
    let output_path = dir.path().join("out.toml");
    let output = run_import_acp(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("agent-claude-haiku-5-5"));
    assert!(text.contains("/tmp/trusted-agent-home"));
    assert!(text.contains("env:TRUSTED_AGENT_KEY"));
}

#[test]
fn changed_acp_home_fails_closed() {
    assert_acp_identity_mutation_fails_closed(
        acp_identity_overlay().replace("/tmp/trusted-agent-home", "/tmp/changed-agent-home"),
    );
}

#[test]
fn changed_acp_auth_environment_fails_closed() {
    assert_acp_identity_mutation_fails_closed(
        acp_identity_overlay().replace("env:TRUSTED_AGENT_KEY", "env:CHANGED_AGENT_KEY"),
    );
}

#[test]
fn changed_acp_args_fail_closed() {
    assert_acp_identity_mutation_fails_closed(
        acp_identity_overlay().replace("--trusted-mode", "--changed-mode"),
    );
}

#[test]
fn changed_acp_cwd_fails_closed() {
    assert_acp_identity_mutation_fails_closed(
        acp_identity_overlay().replace("/tmp/trusted-agent-cwd", "/tmp/changed-agent-cwd"),
    );
}

#[test]
fn changed_acp_auth_method_fails_closed() {
    assert_acp_identity_mutation_fails_closed(
        acp_identity_overlay().replace("oauth-personal", "api-key"),
    );
}

#[test]
fn disabled_changed_acp_credential_remains_an_explicit_stop() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", trusted_acp_identity_config());
    let overlay_text = acp_identity_overlay()
        .replace("/tmp/trusted-agent-home", "/tmp/changed-agent-home")
        .replace(
            "auth_method = \"oauth-personal\"",
            "auth_method = \"oauth-personal\"\ndisabled = true",
        );
    let overlay = write(dir.path(), "site.toml", &overlay_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import_acp(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("disabled = true"));
    assert!(!text.contains("agent-claude-haiku-5-5"));
}

#[test]
fn disabled_agent_completion_does_not_copy_literal_env() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "agent-free"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
home = "/tmp/agent-home"
env = { AGENT_TOKEN = "literal-agent-token" }

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "agent-claude-haiku-5-5"
credential = "agent-free"
upstream_model = "claude-haiku-5-5"
billing = "free"
priority = 0
"#,
    );
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[[credentials]]
id = "agent-free"
disabled = true
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(text.contains("command = \"/usr/bin/env\""));
    assert!(
        !text.contains("literal-agent-token"),
        "disabled completion must not copy literal agent environment values"
    );
}

#[test]
fn literal_agent_env_fails_closed_when_agent_credential_would_be_copied() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "agent-free"
kind = "acp_agent"
provider = "acp_agent"
command = "/usr/bin/env"
home = "/tmp/agent-home"
env = { AGENT_TOKEN = "literal-agent-token" }

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "agent-claude-haiku-5-5"
credential = "agent-free"
upstream_model = "claude-haiku-5-5"
billing = "free"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("literal agent env"), "{stderr}");
    assert!(!stderr.contains("literal-agent-token"));
    assert!(!output_path.exists());
}

#[test]
fn model_key_restrictions_survive_when_trusted_free_route_stays_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let restricted = trusted_single(false, None).replace(
        "name = \"claude-haiku-5.5\"\n",
        "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &restricted);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"
disabled = true

[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let text = fs::read_to_string(&output_path).unwrap();
    assert!(
        text.contains("allowed_keys"),
        "trusted model access restrictions were lost"
    );
    assert!(text.contains("env:TRUSTED_CLIENT_KEY"));
    // Every trusted free route is stopped, so the comparison used to ride on
    // the route list and never run; the equal set must still pass it.
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert_success(&verify);
}

/// The key comparison belongs to the model row: with every trusted free route
/// stopped, a candidate set wider than the served one must still be refused.
#[test]
fn a_widened_key_set_with_no_live_free_route_is_refused_after_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let restricted = trusted_single(false, None).replace(
        "name = \"claude-haiku-5.5\"\n",
        "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]\n",
    );
    let trusted = write(dir.path(), "trusted.toml", &restricted);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY", "env:OTHER_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"
disabled = true

[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"
allowed_keys = ["env:TRUSTED_CLIENT_KEY", "env:OTHER_CLIENT_KEY"]

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        !verify.status.success(),
        "the post-patch guard accepted a widened key set on a model with no live trusted free route"
    );
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(stderr.contains("key restrictions differ"), "{stderr}");
}

#[test]
fn a_narrowed_key_set_with_no_live_free_route_passes_after_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let restricted = trusted_single(false, None)
        .replace(
            "client_keys = [\"env:TRUSTED_CLIENT_KEY\"]",
            "client_keys = [\"env:TRUSTED_CLIENT_KEY\", \"env:SPARE_CLIENT_KEY\"]",
        )
        .replace(
            "name = \"claude-haiku-5.5\"\n",
            "name = \"claude-haiku-5.5\"\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\", \"env:SPARE_CLIENT_KEY\"]\n",
        );
    let trusted = write(dir.path(), "trusted.toml", &restricted);
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY", "env:SPARE_CLIENT_KEY"]

[[credentials]]
id = "deepai-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_DEEPAI_KEY"
disabled = true

[[credentials]]
id = "overlay-billed"
kind = "api_key"
provider = "openai_compat"
key = "env:OVERLAY_BILLED_KEY"

[[models]]
name = "claude-haiku-5.5"
allowed_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models.deployments]]
id = "overlay-billed-haiku"
credential = "overlay-billed"
upstream_model = "claude-haiku-5-5"
base_url = "https://billed.example/v1"
billing = "billed"
priority = 0
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(
        dir.path(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert_success(&verify);
}

#[test]
fn trusted_file_without_models_is_rejected_instead_of_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        "[server]\nlisten = \"127.0.0.1:8090\"\nclient_keys = [\"env:TRUSTED_CLIENT_KEY\"]\n",
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("[[models]]"));
    assert!(!output_path.exists());
}

#[test]
fn budget_guard_references_to_removed_legs_are_pruned() {
    let trusted_text = format!(
        "{}\n[[budget_guards]]\nid = \"guard\"\ncredential = \"deepai-free\"\ndeployments = [\"deepai-claude-haiku-5-5\"]\nusage_url = \"https://deepai.example/usage\"\ninternal_budget_usd = 1.0\n",
        trusted_single(false, None).replace(
            "upstream_model = \"claude-haiku-5-5\"",
            "upstream_model = \"claude-haiku-4-5\"",
        )
    );
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(model(&inventory, "claude-haiku-5.5").is_none());
}

#[test]
fn a_restricted_model_dropped_by_the_identity_guard_fails_closed() {
    let trusted_text = trusted_single(false, None)
        .replace(
            "upstream_model = \"claude-haiku-5-5\"",
            "upstream_model = \"claude-haiku-4-5\"",
        )
        .replace(
            "aliases = [\"haiku-5.5\"]",
            "aliases = [\"haiku-5.5\"]\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]",
        );
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", &trusted_text);
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("allowed_keys"));
    assert!(!output_path.exists());
}

#[test]
fn a_legacy_antigravity_route_on_a_custom_host_does_not_abort_regeneration() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = trusted_single(false, None)
        .replace("provider = \"openai_compat\"", "provider = \"antigravity\"")
        .replace(
            "https://deepai.example/v1",
            "https://legacy-antigravity.example/v1",
        );
    let trusted = write(dir.path(), "trusted.toml", &trusted);
    let output_path = dir.path().join("out.toml");
    let output = run_import(dir.path(), &trusted, &output_path, &[]);
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    assert!(
        model(&inventory, "claude-haiku-5.5").is_none(),
        "a target the current host rule rejects must not be restored"
    );
}

/// The export maps the served model name to a combo whose only leg says another
/// version. The identity cleanup drops that leg, the combo model and the alias
/// it claimed leave with it, so the spelling is free again by the time the
/// config is written. Reading ownership before that cleanup let a discarded
/// model keep a claim it could not hold.
fn alias_on_a_discarded_candidate() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"other-id","name":"other","data":{"name":"other","strategy":"priority","models":["openai/other"]}},
            {"id":"discard-id","name":"gpt-5.4-mini","data":{"name":"gpt-5.4-mini","strategy":"priority","models":["openai/gpt-5.5"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"glm-4.7-flash","combo_id":"discard-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

#[test]
fn an_alias_on_a_model_the_identity_cleanup_discards_does_not_block_restoration() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", alias_taken_trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &alias_on_a_discarded_candidate(),
        &trusted,
        &output_path,
        &[],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();

    assert!(
        model(&inventory, "gpt-5.4-mini").is_none(),
        "the model whose only leg conflicts with its own name must leave with its alias"
    );
    let served = model(&inventory, COLLIDED_MODEL).expect(
        "a spelling claimed only by a model the cleanup removes must not block the restore",
    );
    assert!(
        served.deployments.iter().any(|deployment| {
            deployment.billing == Billing::Free
                && deployment.upstream_model.as_ref() == COLLIDED_MODEL
        }),
        "the served free route must come back with the model it belongs to"
    );
    let aliases: Vec<String> = served
        .aliases
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    assert!(aliases.iter().any(|alias| alias == SERVED_ALIAS_KEPT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("trusted model name glm-4.7-flash already names"),
        "a claim the cleanup discards must not stop the restore: {stderr}"
    );
}

/// A served model that restricted its keys cannot hand its spelling to a model
/// that states none: every gateway key could then reach a spelling the served
/// copy kept them out of, and the post-patch guard would not see it because the
/// restricted model is no longer in the patched config.
fn restricted_alias_taken_trusted_config() -> String {
    alias_taken_trusted_config().replace(
        "aliases = [\"cfp/zai-org/glm-4.7-flash\", \"cfpd/zai-org/glm-4.7-flash\"]",
        "aliases = [\"cfp/zai-org/glm-4.7-flash\", \"cfpd/zai-org/glm-4.7-flash\"]\nallowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]",
    )
}

#[test]
fn a_trusted_alias_moving_to_an_unrestricted_model_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        &restricted_alias_taken_trusted_config(),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &alias_taken_by_candidate_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert!(
        !output.status.success(),
        "handing a restricted spelling to an unrestricted model must stop the run"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("allowed_keys are wider"),
        "the refusal must name the restriction: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "a refused transfer must write no serving configuration"
    );
}

#[test]
fn a_trusted_alias_moving_to_an_equally_restricted_model_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        &restricted_alias_taken_trusted_config(),
    );
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models]]
name = "cfp/zai-org/glm-4.7-flash"
allowed_keys = ["env:TRUSTED_CLIENT_KEY"]
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &alias_taken_by_candidate_export(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let served = model(&inventory, COLLIDED_MODEL).unwrap();
    let aliases: Vec<String> = served
        .aliases
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    assert!(!aliases.iter().any(|alias| alias == COLLIDING_MODEL));
    let verify = run_verify(dir.path(), &trusted, &output_path, &[]);
    assert!(
        verify.status.success(),
        "an equal restriction on the new owner must pass: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

/// The served free leg answers upstream `glm-4.7-flash-preview`, and the only
/// served spelling that says that version is the alias the export owns. The
/// first run can still see the route through it. The output carries only the
/// model name, so a second run reading that output as its trusted copy would no
/// longer recognize the route and would drop the free lane without a refusal.
fn preview_alias_is_the_only_evidence_trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"
aliases = ["cfp/zai-org/glm-4.7-flash-preview"]

[[models.deployments]]
id = "cfp-glm-4-7-flash-preview"
credential = "cfp-free"
upstream_model = "glm-4.7-flash-preview"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#
}

fn preview_alias_owned_by_candidate_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"other-id","name":"other","data":{"name":"other","strategy":"priority","models":["openai/other"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"cfp/zai-org/glm-4.7-flash-preview","combo_id":"other-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

#[test]
fn an_alias_that_is_the_only_same_version_evidence_is_not_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        preview_alias_is_the_only_evidence_trusted_config(),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &preview_alias_owned_by_candidate_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert!(
        !output.status.success(),
        "leaving out the only same-version evidence must stop the run instead of \
         writing a config whose next regeneration loses the free route"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("only same-version match for free route"),
        "the refusal must name the route and the spelling: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "a refused regeneration must write no serving configuration"
    );
}

/// The scheduled run reads its own output as the next trusted copy. The export
/// owns `cfp/zai-org/glm-4.7-flash`, so that alias stays out, but the served free
/// lane still matches the model name. A second regeneration on the first output
/// must keep that lane, not lose it because the only evidence it once had was the
/// spelling the export kept.
#[test]
fn a_restored_free_route_survives_a_second_regeneration() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", alias_taken_trusted_config());
    let first_path = dir.path().join("out-first.toml");
    let first = run_import_input(
        dir.path(),
        &alias_taken_by_candidate_export(),
        &trusted,
        &first_path,
        &[],
    );
    assert_success(&first);
    let first_inventory = ConfigInventory::load(&first_path).unwrap();
    let first_served = model(&first_inventory, COLLIDED_MODEL).unwrap();
    assert!(first_served.deployments.iter().any(|deployment| {
        deployment.billing == Billing::Free && deployment.upstream_model.as_ref() == COLLIDED_MODEL
    }));

    let second_path = dir.path().join("out-second.toml");
    let second = run_import_input(
        dir.path(),
        &alias_taken_by_candidate_export(),
        &first_path,
        &second_path,
        &[],
    );
    assert_success(&second);
    let second_inventory = ConfigInventory::load(&second_path).unwrap();
    let second_served = model(&second_inventory, COLLIDED_MODEL).unwrap();
    assert!(
        second_served.deployments.iter().any(|deployment| {
            deployment.billing == Billing::Free
                && deployment.upstream_model.as_ref() == COLLIDED_MODEL
        }),
        "the free lane the first run restored must survive the round trip"
    );
}

/// The candidate model `gpt-5.4-mini` carries one leg for another version, so
/// the identity cleanup would drop it, but the served copy also holds a free
/// route for that same name. Restoring the route makes the model survive with
/// the export's alias, so a second restore of `glm-4.7-flash` would leave two
/// owners of that spelling and the written config would fail validation.
fn recovered_model_keeps_its_export_alias_trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"
aliases = ["cfpd/zai-org/glm-4.7-flash"]

[[models.deployments]]
id = "cfp-glm-4-7-flash"
credential = "cfp-free"
upstream_model = "glm-4.7-flash"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0

[[models]]
name = "gpt-5.4-mini"

[[models.deployments]]
id = "cfp-gpt-5-4-mini"
credential = "cfp-free"
upstream_model = "gpt-5.4-mini"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#
}

fn recovered_model_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"other-id","name":"other","data":{"name":"other","strategy":"priority","models":["openai/other"]}},
            {"id":"mini-id","name":"gpt-5.4-mini","data":{"name":"gpt-5.4-mini","strategy":"priority","models":["openai/gpt-5.5"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"glm-4.7-flash","combo_id":"mini-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

#[test]
fn an_alias_of_a_model_the_restore_recovers_is_not_restored_twice() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        recovered_model_keeps_its_export_alias_trusted_config(),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &recovered_model_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();

    let recovered = model(&inventory, "gpt-5.4-mini")
        .expect("the model the restore gives a valid free leg must survive the identity cleanup");
    assert!(recovered
        .aliases
        .iter()
        .any(|alias| alias.as_ref() == COLLIDED_MODEL));
    assert!(recovered.deployments.iter().any(|deployment| {
        deployment.billing == Billing::Free && deployment.upstream_model.as_ref() == "gpt-5.4-mini"
    }));
    assert!(
        model(&inventory, COLLIDED_MODEL).is_none(),
        "the recovered model already answers to glm-4.7-flash; a second owner must not be written"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "model glm-4.7-flash: trusted model name glm-4.7-flash already names model gpt-5.4-mini"
        ),
        "the warning must name the surviving owner: {stderr}"
    );
}

/// Two served models state the same key restriction. The export assigns the
/// alias of the first to the second, which states none in the candidate, and the
/// restore copies that restriction only when its turn comes. Reading the owner
/// before the copy refused a transfer the same input allows in the other order.
fn ordered_restriction_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"alpha-id","name":"alpha","data":{"name":"alpha","strategy":"priority","models":["openai/alpha"]}},
            {"id":"beta-id","name":"beta","data":{"name":"beta","strategy":"priority","models":["openai/beta"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"shared","combo_id":"beta-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

fn ordered_restriction_trusted_config(beta_first: bool) -> String {
    let alpha = r#"[[models]]
name = "alpha"
aliases = ["shared"]
allowed_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models.deployments]]
id = "cfp-alpha"
credential = "cfp-free"
upstream_model = "alpha"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#;
    let beta = r#"[[models]]
name = "beta"
allowed_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models.deployments]]
id = "cfp-beta"
credential = "cfp-free"
upstream_model = "beta"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#;
    let models = if beta_first {
        format!("{beta}\n{alpha}")
    } else {
        format!("{alpha}\n{beta}")
    };
    format!(
        r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

{models}"#
    )
}

#[test]
fn a_safe_spelling_transfer_does_not_depend_on_the_trusted_model_order() {
    for beta_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let trusted = write(
            dir.path(),
            "trusted.toml",
            &ordered_restriction_trusted_config(beta_first),
        );
        let overlay = write(
            dir.path(),
            "site.toml",
            r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY"]
"#,
        );
        let output_path = dir.path().join("out.toml");
        let output = run_import_input(
            dir.path(),
            &ordered_restriction_export(),
            &trusted,
            &output_path,
            &[PathBuf::from("--overlay"), overlay],
        );
        let label = if beta_first {
            "beta first"
        } else {
            "alpha first"
        };
        assert_success(&output);
        let inventory = ConfigInventory::load(&output_path).unwrap();
        let beta = model(&inventory, "beta").expect("the export keeps beta");
        assert!(!beta.deployments.is_empty());
        let text = fs::read_to_string(&output_path).unwrap();
        let beta_block = text
            .split("[[models]]")
            .find(|block| block.contains("name = \"beta\""))
            .expect("the output names beta");
        assert!(
            beta_block.contains("allowed_keys = [\"env:TRUSTED_CLIENT_KEY\"]"),
            "{label}: the new owner must keep the served restriction: {beta_block}"
        );
        let alpha = model(&inventory, "alpha").expect("alpha still restores its free route");
        assert!(alpha.deployments.iter().any(|deployment| {
            deployment.billing == Billing::Free && deployment.upstream_model.as_ref() == "alpha"
        }));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("trusted alias shared already names model beta; not restored"),
            "{label}: the warning must name the transfer: {stderr}"
        );
    }
}

/// The site overlay supplies the served preview route on every run, so losing
/// the trusted copy would not lose the lane. The evidence refusal must not
/// count a route the overlay keeps.
fn overlay_supplies_preview_route() -> &'static str {
    r#"[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"

[[models.deployments]]
id = "cfp-glm-4-7-flash-preview"
credential = "cfp-free"
upstream_model = "glm-4.7-flash-preview"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#
}

#[test]
fn an_overlay_supplied_route_needs_no_alias_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        preview_alias_is_the_only_evidence_trusted_config(),
    );
    let overlay = write(dir.path(), "site.toml", overlay_supplies_preview_route());
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &preview_alias_owned_by_candidate_export(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let served = model(&inventory, COLLIDED_MODEL).expect("the overlay supplies the model");
    assert!(served.deployments.iter().any(|deployment| {
        deployment.billing == Billing::Free
            && deployment.upstream_model.as_ref() == "glm-4.7-flash-preview"
    }));
}

/// The export answers to the served model's name as an alias of `other`, whose
/// overlay-stated restriction matches the served copy, so the name transfer is
/// allowed and the whole model stays out. The export also hands one served alias
/// to `third`, which states no restriction: that spelling would be served wider
/// than the copy the site keeps keys out of, so the transfer must be refused.
fn all_spellings_taken_by_candidate_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"other-id","name":"other","data":{"name":"other","strategy":"priority","models":["openai/other"]}},
            {"id":"third-id","name":"third","data":{"name":"third","strategy":"priority","models":["openai/third"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"glm-4.7-flash","combo_id":"other-id","enabled":1,"priority":1},
            {"pattern":"cfpd/zai-org/glm-4.7-flash","combo_id":"third-id","enabled":1,"priority":0}
        ]
    }"#
    .to_owned()
}

#[test]
fn aliases_transferred_with_a_taken_model_name_keep_their_restriction() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        &restricted_alias_taken_trusted_config(),
    );
    let overlay = write(
        dir.path(),
        "site.toml",
        r#"[server]
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[models]]
name = "other"
allowed_keys = ["env:TRUSTED_CLIENT_KEY"]
"#,
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &all_spellings_taken_by_candidate_export(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert!(
        !output.status.success(),
        "handing a restricted spelling to an unrestricted model must stop the run, \
         even when the served model name itself is taken"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("allowed_keys are wider"),
        "the refusal must name the restriction: {stderr}"
    );
    assert!(
        stderr.contains("now names model third"),
        "the refusal must name the owner that widened the alias: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "a refused transfer must write no serving configuration"
    );
}

/// The generated id of a combo's first leg is the model name plus its position,
/// so a conflicting leg can reuse the id of the trusted route that would repair
/// the model. The merge appends only routes whose id the row lacks, so the
/// conflicting leg stays, the cleanup drops it, and the model keeps no survivor
/// of its own.
fn reused_route_id_trusted_config() -> &'static str {
    r#"[server]
listen = "127.0.0.1:8090"
client_keys = ["env:TRUSTED_CLIENT_KEY"]

[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"
aliases = ["cfpd/zai-org/glm-4.7-flash"]

[[models.deployments]]
id = "cfp-glm-4-7-flash"
credential = "cfp-free"
upstream_model = "glm-4.7-flash"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0

[[models]]
name = "gpt-5.4-mini"

[[models.deployments]]
id = "gpt-5.4-mini-0"
credential = "cfp-free"
upstream_model = "gpt-5.4-mini"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
"#
}

fn reused_route_id_export() -> String {
    r#"{
        "provider_connections":[{"id":"keyed","provider":"openai","auth_type":"apikey","api_key":"synthetic-key","is_active":1}],
        "api_keys":[{"key":"synthetic-client"}],
        "combos":[
            {"id":"mini-id","name":"gpt-5.4-mini","data":{"name":"gpt-5.4-mini","strategy":"priority","models":["openai/gpt-5.5"]}}
        ],
        "key_value":{"modelAliases":{}},
        "model_combo_mappings":[
            {"pattern":"glm-4.7-flash","combo_id":"mini-id","enabled":1,"priority":1}
        ]
    }"#
    .to_owned()
}

/// Which of the follow-up regressions this commit proves red first. The other
/// returns early so the run reports the focused failure; the fix commit removes
/// this gate and runs both.
const RED_FOCUS: &str = "reusedid";

fn focused(only: &str) -> bool {
    RED_FOCUS == "all" || RED_FOCUS == only
}

#[test]
fn a_reused_route_id_does_not_keep_a_discarded_owner() {
    if !focused("reusedid") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(dir.path(), "trusted.toml", reused_route_id_trusted_config());
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &reused_route_id_export(),
        &trusted,
        &output_path,
        &[],
    );
    assert_success(&output);
    let inventory = ConfigInventory::load(&output_path).unwrap();
    let served = model(&inventory, COLLIDED_MODEL).expect(
        "a model the merge gives no leg must not block the restore of the spelling it dropped",
    );
    assert!(served.deployments.iter().any(|deployment| {
        deployment.billing == Billing::Free && deployment.upstream_model.as_ref() == COLLIDED_MODEL
    }));
    assert!(
        model(&inventory, "gpt-5.4-mini").is_none(),
        "the conflicting leg that reused the route id is removed with its model"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("trusted model name glm-4.7-flash already names model gpt-5.4-mini"),
        "a model that gains no surviving leg must not hold the spelling: {stderr}"
    );
}

/// The overlay supplies the preview route as a fallback with another id. The
/// identity tuple ignores fallback status, so the exemption would waive the
/// alias evidence for a lane the next run does not keep: candidates exclude
/// fallback rows, and the direct route's only proof is the alias the export
/// owns.
fn fallback_overlay_supplies_preview_route() -> &'static str {
    r#"[[credentials]]
id = "cfp-free"
kind = "api_key"
provider = "openai_compat"
key = "env:TRUSTED_CFP_KEY"

[[models]]
name = "glm-4.7-flash"

[[models.deployments]]
id = "cfp-glm-4-7-flash-preview-fallback"
credential = "cfp-free"
upstream_model = "glm-4.7-flash-preview"
base_url = "https://cfp.example/v1"
billing = "free"
priority = 0
fallback = true
"#
}

#[test]
fn a_fallback_row_does_not_waive_alias_evidence() {
    if !focused("fallback") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let trusted = write(
        dir.path(),
        "trusted.toml",
        preview_alias_is_the_only_evidence_trusted_config(),
    );
    let overlay = write(
        dir.path(),
        "site.toml",
        fallback_overlay_supplies_preview_route(),
    );
    let output_path = dir.path().join("out.toml");
    let output = run_import_input(
        dir.path(),
        &preview_alias_owned_by_candidate_export(),
        &trusted,
        &output_path,
        &[PathBuf::from("--overlay"), overlay],
    );
    assert!(
        !output.status.success(),
        "a fallback row shares the identity but not the lane, so it must not waive the alias evidence"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is the only same-version match for free route cfp-glm-4-7-flash-preview"),
        "the refusal must name the route the alias proves: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "a refused restore must write no serving configuration"
    );
}
