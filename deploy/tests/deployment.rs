use llmux2_ops::{Deployment, ProbeModels, Result, Runtime};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Write},
    net::{IpAddr, TcpListener},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "llmux2-ops-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Fake {
    active: BTreeSet<String>,
    calls: Vec<Vec<String>>,
    healthy: bool,
    healthy_pid: u32,
    health_pids: VecDeque<u32>,
    inference_pids: Vec<String>,
    inference_errors: VecDeque<Option<&'static str>>,
    fail_start: bool,
    fail_check: bool,
    states: VecDeque<Value>,
    waits: Vec<f64>,
    failures: BTreeMap<(String, String), String>,
    block_restore_on_stop: Option<PathBuf>,
    listens: VecDeque<String>,
    health_calls: usize,
    /// Canonical free models the active slot lists, one entry per deploy.
    /// `None` (and an empty queue) skips the free-model comparison.
    active_free: VecDeque<Option<usize>>,
    /// Canonical free models the candidate lists, one entry per deploy.
    candidate_free: VecDeque<usize>,
}
impl Default for Fake {
    fn default() -> Self {
        Self {
            active: BTreeSet::from(["a".into()]),
            calls: vec![],
            healthy: true,
            healthy_pid: 1234,
            health_pids: VecDeque::new(),
            inference_pids: vec![],
            inference_errors: VecDeque::new(),
            fail_start: false,
            fail_check: false,
            states: VecDeque::new(),
            waits: vec![],
            failures: BTreeMap::new(),
            block_restore_on_stop: None,
            listens: VecDeque::new(),
            health_calls: 0,
            active_free: VecDeque::new(),
            candidate_free: VecDeque::new(),
        }
    }
}
fn stable() -> Value {
    json!({"ActiveState":"active","NRestarts":"0","MainPID":"1234"})
}
impl Runtime for Fake {
    fn systemctl(&mut self, action: &str, slot: &str) -> Result<Value> {
        self.calls.push(vec![action.into(), slot.into()]);
        if let Some(error) = self.failures.get(&(action.into(), slot.into())) {
            return Err(error.clone().into());
        }
        match action {
            "is-active" => return Ok(json!(self.active.contains(slot))),
            "show" => return Ok(self.states.pop_front().unwrap_or_else(stable)),
            "start" => {
                if self.fail_start {
                    return Err("start failed".into());
                }
                self.active.insert(slot.into());
            }
            "stop" => {
                self.active.remove(slot);
                if let Some(path) = self.block_restore_on_stop.take() {
                    fs::remove_file(&path)?;
                    fs::create_dir(path)?;
                }
            }
            _ => {}
        }
        Ok(json!(true))
    }
    fn check(&mut self, binary: &Path, config: &Path) -> Result<String> {
        self.calls.push(vec![
            "check".into(),
            binary.display().to_string(),
            config.display().to_string(),
        ]);
        if self.fail_check {
            Err("invalid config".into())
        } else {
            Ok(self.listens.pop_front().unwrap_or("127.0.0.1:8080".into()))
        }
    }
    fn health(&mut self, _: &str) -> Result<bool> {
        self.health_calls += 1;
        Ok(self.healthy)
    }
    fn slot_health(&mut self, _: &str, pid: &str) -> Result<bool> {
        self.health_calls += 1;
        let responding_pid = self.health_pids.pop_front().unwrap_or(self.healthy_pid);
        Ok(self.healthy && pid.parse::<u32>().ok() == Some(responding_pid))
    }
    fn slot_inference(
        &mut self,
        _: &str,
        pid: &str,
        _: &[u8],
        _: &[u8],
        _: ProbeModels<'_>,
    ) -> Result<()> {
        self.inference_pids.push(pid.to_owned());
        match self.inference_errors.pop_front().flatten() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
    fn active_free_models(&mut self, _: &str, _: &[u8]) -> Result<Option<usize>> {
        Ok(self.active_free.pop_front().flatten())
    }
    fn candidate_free_models(&mut self, _: &str, _: &str, _: &[u8]) -> Result<usize> {
        match self.candidate_free.pop_front() {
            Some(count) => Ok(count),
            None => Err("candidate model discovery is not scripted".into()),
        }
    }
    fn sleep(&mut self, seconds: f64) {
        self.waits.push(seconds);
    }
}
struct Fixture {
    temp: Temp,
    ops: Deployment<Fake>,
    binary: PathBuf,
    config: PathBuf,
}
const FREE_CONFIG: &str = r#"
[server]
listen = "127.0.0.1:8090"

[[models]]
name = "test-model"
[[models.deployments]]
id = "test-leg"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

/// One deployment under the model it follows, complete enough for the
/// gateway's own inventory loader: the guard compares configurations the
/// runtime would accept, not ad-hoc fragments.
fn leg(id: &str, billing: &str) -> String {
    format!(
        "[[models.deployments]]\nid = \"{id}\"\nprovider = \"openai_responses\"\nupstream_model = \"gpt-5-mini\"\nbilling = \"{billing}\"\n"
    )
}

fn model(name: &str, legs: &[String]) -> String {
    let mut text = format!("[[models]]\nname = \"{name}\"\n");
    for leg in legs {
        text.push_str(leg);
    }
    text
}

impl Fixture {
    fn new() -> Self {
        let temp = Temp::new();
        let binary = temp.0.join("source-bin");
        let config = temp.0.join("source.toml");
        fs::write(&binary, b"binary").unwrap();
        fs::write(&config, FREE_CONFIG).unwrap();
        fs::write(temp.0.join("llmux-a.toml"), FREE_CONFIG).unwrap();
        let ops = Deployment::new(temp.0.clone(), Fake::default());
        Self {
            temp,
            ops,
            binary,
            config,
        }
    }
    fn deploy(&mut self) -> Result<String> {
        self.deploy_canary(0.0)
    }
    fn deploy_canary(&mut self, seconds: f64) -> Result<String> {
        self.deploy_with_options(seconds, false)
    }
    fn deploy_with_options(&mut self, seconds: f64, allow_free_model_drop: bool) -> Result<String> {
        self.ops.deploy(
            &self.binary,
            &self.config,
            seconds,
            &[],
            ProbeModels::Free(&[]),
            allow_free_model_drop,
        )
    }
    fn called(&self, action: &str, slot: &str) -> bool {
        self.ops
            .runtime
            .calls
            .contains(&vec![action.into(), slot.into()])
    }
}

#[test]
fn handoff_installs_idle_slot_and_records_reboot_target() {
    let mut f = Fixture::new();
    assert_eq!(f.deploy().unwrap(), "b");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["b".into()]));
    assert_eq!(
        fs::read(f.temp.0.join("bin/llmux-server-b")).unwrap(),
        b"binary"
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("llmux-b.toml")).unwrap(),
        FREE_CONFIG
    );
    let record: Value =
        serde_json::from_slice(&fs::read(f.temp.0.join("active.json")).unwrap()).unwrap();
    assert_eq!(record["slot"], "b");
    let calls = &f.ops.runtime.calls;
    assert!(
        calls.iter().position(|v| v == &["start", "b"]).unwrap()
            < calls.iter().position(|v| v == &["stop", "a"]).unwrap()
    );
    assert!(f.called("enable", "b"));
    assert!(f.called("disable", "a"));
    assert_eq!(f.deploy().unwrap(), "a");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
}

#[test]
fn billing_guard_rejects_flips_before_staging_against_the_running_slot() {
    for (live_billing, candidate_billing, transition) in [
        ("\nbilling = \"free\"", "", "free -> billed"),
        ("", "\nbilling = \"free\"", "billed -> free"),
        (
            "\nbilling = \"free\"",
            "\nbilling = \"owned_subscription\"",
            "free -> owned_subscription",
        ),
    ] {
        let mut f = Fixture::new();
        f.ops.runtime.active = BTreeSet::from(["b".into()]);
        let base = FREE_CONFIG
            .trim_end_matches("billing = \"free\"\n")
            .trim_end();
        let candidate = format!("{base}{candidate_billing}");
        let live = format!("{base}{live_billing}");
        let record = r#"{"slot":"a","listen":"127.0.0.1:8080"}"#;
        fs::create_dir(f.temp.0.join("bin")).unwrap();
        fs::write(f.temp.0.join("bin/llmux-server-a"), b"rollback binary").unwrap();
        fs::write(
            f.temp.0.join("llmux-a.toml"),
            format!("# rollback\n{candidate}"),
        )
        .unwrap();
        fs::write(f.temp.0.join("llmux-b.toml"), &live).unwrap();
        fs::write(f.temp.0.join("active.json"), record).unwrap();
        fs::write(&f.config, &candidate).unwrap();

        let error = f.deploy_canary(1.0).unwrap_err().to_string();
        assert!(
            error.contains(&format!("test-leg: {transition}")),
            "{error}"
        );
        assert!(f
            .ops
            .runtime
            .calls
            .iter()
            .all(|call| matches!(call[0].as_str(), "check" | "is-active")));
        assert_eq!(
            fs::read(f.temp.0.join("bin/llmux-server-a")).unwrap(),
            b"rollback binary"
        );
        assert_eq!(
            fs::read_to_string(f.temp.0.join("llmux-a.toml")).unwrap(),
            format!("# rollback\n{candidate}")
        );
        assert_eq!(
            fs::read_to_string(f.temp.0.join("llmux-b.toml")).unwrap(),
            live
        );
        assert_eq!(
            fs::read_to_string(f.temp.0.join("active.json")).unwrap(),
            record
        );
    }
}

#[test]
fn billing_guard_rejects_an_unavailable_or_invalid_live_baseline() {
    for invalid in [None, Some("\"synthetic-secret\""), Some("models = []")] {
        let mut f = Fixture::new();
        let path = f.temp.0.join("llmux-a.toml");
        if let Some(invalid) = invalid {
            fs::write(&path, invalid).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        let error = f.deploy().unwrap_err().to_string();
        assert!(error.contains("active slot a"), "{error}");
        assert!(!error.contains("synthetic-secret"), "{error}");
        assert!(!f.called("start", "b"));
        assert!(!f.temp.0.join("llmux-b.toml").exists());
    }
}

#[test]
fn the_billing_gate_rejects_the_m11_flash_flip_without_an_acknowledgement() {
    // M11: `deepseek-v4.1-flash-1017-1` differs from the serving slots in
    // exactly one identity field, `billing` (`free` served, `billed` in the
    // candidate). Model, leg and credential sets are identical, so item 3 has
    // nothing to reject: the refusal has to come from the billing gate, and
    // it has to name the one class change and its acknowledgement.
    let mut f = Fixture::new();
    f.ops.runtime.active = BTreeSet::from(["b".into()]);
    let live = FREE_CONFIG;
    let candidate = FREE_CONFIG.replace("\nbilling = \"free\"", "");
    let record = r#"{"slot":"a","listen":"127.0.0.1:8080"}"#;
    fs::create_dir(f.temp.0.join("bin")).unwrap();
    fs::write(f.temp.0.join("bin/llmux-server-a"), b"rollback binary").unwrap();
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        format!("# rollback\n{candidate}"),
    )
    .unwrap();
    fs::write(f.temp.0.join("llmux-b.toml"), live).unwrap();
    fs::write(f.temp.0.join("active.json"), record).unwrap();
    fs::write(&f.config, &candidate).unwrap();

    let error = f.deploy_canary(1.0).unwrap_err().to_string();
    assert!(error.contains("test-leg: free -> billed"), "{error}");
    assert!(
        error.contains("--ack-billing-change=test-leg:free:billed"),
        "the refusal must name the acknowledgement the site can give: {error}"
    );
    assert!(
        !error.contains("drops inventory"),
        "the sets are identical, so item 3 must not be the refusal: {error}"
    );
    assert!(f
        .ops
        .runtime
        .calls
        .iter()
        .all(|call| matches!(call[0].as_str(), "check" | "is-active")));
    assert_eq!(
        fs::read(f.temp.0.join("bin/llmux-server-a")).unwrap(),
        b"rollback binary"
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("llmux-a.toml")).unwrap(),
        format!("# rollback\n{candidate}")
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("llmux-b.toml")).unwrap(),
        live
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("active.json")).unwrap(),
        record
    );
}

#[test]
fn inventory_guard_rejects_a_candidate_that_drops_a_served_leg() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        FREE_CONFIG.to_owned() + &leg("removed", "free"),
    )
    .unwrap();
    let error = f.deploy().unwrap_err().to_string();
    assert!(
        error.contains("deployments dropped without sweep evidence") && error.contains("removed"),
        "{error}"
    );
    assert!(
        !f.called("start", "b"),
        "the guard must stop the deploy before the idle slot starts"
    );
}

#[test]
fn inventory_guard_rejects_a_candidate_that_drops_a_served_model_without_sweep_evidence() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        FREE_CONFIG.to_owned() + &model("unprobed", &[leg("unprobed-leg", "free")]),
    )
    .unwrap();
    let error = f.deploy().unwrap_err().to_string();
    assert!(
        error.contains("models dropped without sweep evidence") && error.contains("unprobed"),
        "{error}"
    );
}

#[test]
fn inventory_guard_allows_a_model_the_sweep_named_dead() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        FREE_CONFIG.to_owned() + &model("swept", &[leg("swept-leg", "free")]),
    )
    .unwrap();
    fs::write(f.temp.0.join("dead-models.json"), b"[\"swept\"]").unwrap();
    // The candidate keeps every surviving lane and adds one; the swept model
    // and its leg are the only removals, and the sweep named that model.
    fs::write(&f.config, FREE_CONFIG.to_owned() + &leg("added", "billed")).unwrap();
    assert_eq!(f.deploy().unwrap(), "b");
}

#[test]
fn inventory_guard_rejects_a_dropped_credential_even_when_a_model_was_swept() {
    let mut f = Fixture::new();
    let credential = "[[credentials]]\nkind = \"api_key\"\nid = \"served-credential\"\nprovider = \"openai\"\nkey = \"test\"\n\n";
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        format!("{credential}{FREE_CONFIG}"),
    )
    .unwrap();
    fs::write(
        &f.config,
        FREE_CONFIG.to_owned() + &model("swept", &[leg("swept-leg", "free")]),
    )
    .unwrap();
    fs::write(f.temp.0.join("dead-models.json"), b"[\"swept\"]").unwrap();
    let error = f.deploy().unwrap_err().to_string();
    assert!(
        error.contains("credentials dropped") && error.contains("served-credential"),
        "{error}"
    );
}

#[test]
fn billing_guard_allows_unchanged_ids_and_additions() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.0.join("llmux-a.toml"),
        FREE_CONFIG.to_owned() + &leg("default-billed", "billed"),
    )
    .unwrap();
    fs::write(
        &f.config,
        FREE_CONFIG.to_owned() + &leg("default-billed", "billed") + &leg("added", "billed"),
    )
    .unwrap();
    assert_eq!(f.deploy().unwrap(), "b");
}
#[test]
fn first_install() {
    let mut f = Fixture::new();
    f.ops.runtime.active.clear();
    assert_eq!(f.deploy().unwrap(), "a");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
}
#[test]
fn failed_health_keeps_old() {
    let mut f = Fixture::new();
    f.ops.runtime.healthy = false;
    assert!(f.deploy().unwrap_err().to_string().contains("health"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
    assert!(f.called("stop", "b"));
}
#[test]
fn shared_health_from_old_slot_does_not_allow_handoff() {
    let mut f = Fixture::new();
    f.ops.runtime.healthy_pid = 5678;
    assert!(f.deploy().unwrap_err().to_string().contains("health"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
}
#[test]
fn new_slot_must_answer_again_after_canary() {
    let mut f = Fixture::new();
    f.ops.runtime.health_pids.push_back(1234);
    f.ops.runtime.healthy_pid = 5678;
    assert!(f
        .deploy_canary(1.0)
        .unwrap_err()
        .to_string()
        .contains("health"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
}
#[test]
fn failed_inference_after_canary_keeps_old_slot() {
    let mut f = Fixture::new();
    f.ops.runtime.inference_errors = [None, Some("new slot chat probe returned HTTP 502")].into();
    assert!(f
        .deploy_canary(1.0)
        .unwrap_err()
        .to_string()
        .contains("HTTP 502"));
    assert_eq!(f.ops.runtime.inference_pids, ["1234", "1234"]);
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
}
#[test]
fn new_slot_must_still_be_active_after_final_health_check() {
    let mut f = Fixture::new();
    f.ops.runtime.states = std::iter::repeat_with(stable)
        .take(9)
        .chain([json!({"ActiveState":"deactivating","NRestarts":"0","MainPID":"1234"})])
        .collect();
    assert!(f
        .deploy_canary(1.0)
        .unwrap_err()
        .to_string()
        .contains("new slot"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
}
#[test]
fn failed_start_keeps_old() {
    let mut f = Fixture::new();
    f.ops.runtime.fail_start = true;
    assert!(f.deploy().unwrap_err().to_string().contains("start"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(f.called("stop", "b"));
}
#[test]
fn old_health_does_not_mask_new_slot_failure() {
    for state in [
        json!({}),
        json!({"ActiveState":"failed","NRestarts":"0","MainPID":"0"}),
        json!({"ActiveState":"active","NRestarts":"1","MainPID":"1234"}),
        json!({"ActiveState":"active","NRestarts":"0","MainPID":"0"}),
    ] {
        let mut f = Fixture::new();
        f.ops.runtime.states.push_back(state);
        assert!(f.deploy().unwrap_err().to_string().contains("new slot"));
        assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
        assert!(!f.called("stop", "a"));
        assert!(f.called("stop", "b"));
    }
}
#[test]
fn new_slot_must_stay_stable_for_settle_window() {
    let mut f = Fixture::new();
    f.ops.runtime.states = VecDeque::from([
        stable(),
        stable(),
        json!({"ActiveState":"active","NRestarts":"0","MainPID":"5678"}),
    ]);
    assert!(f.deploy().unwrap_err().to_string().contains("new slot"));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert!(!f.called("stop", "a"));
}
#[test]
fn healthy_slot_is_observed_for_three_seconds() {
    let mut f = Fixture::new();
    f.deploy().unwrap();
    assert!(f.ops.runtime.waits.iter().sum::<f64>() >= 3.0);
    assert!(
        f.ops
            .runtime
            .calls
            .iter()
            .filter(|v| v == &&["show", "b"])
            .count()
            >= 2
    );
}
#[test]
fn cli_checks_new_unit_properties() {
    let mut f = Fixture::new();
    f.deploy().unwrap();
    let probes: Vec<_> = f
        .ops
        .runtime
        .calls
        .iter()
        .filter(|c| c[0] == "show")
        .map(|c| llmux2_ops::systemctl_args(&c[0], &c[1]))
        .collect();
    assert!(probes.len() >= 2);
    assert!(probes.iter().all(|c| c
        == &[
            "--user",
            "show",
            "-p",
            "ActiveState,NRestarts,MainPID",
            "llmux2@b.service"
        ]));
}
#[test]
fn canary_window_observes_new_slot_before_handoff() {
    let mut f = Fixture::new();
    assert_eq!(f.deploy_canary(1.2).unwrap(), "b");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["b".into()]));
    assert_eq!(
        f.ops
            .runtime
            .calls
            .iter()
            .filter(|v| v == &&["show", "b"])
            .count(),
        11
    );
    let waits: Vec<f64> = f.ops.runtime.waits.clone();
    assert_eq!(waits.len(), 6 + 3);
    assert_eq!(waits.iter().sum::<f64>(), 6.0 * 0.5 + 1.2);
    let calls = &f.ops.runtime.calls;
    let last_show = calls.iter().rposition(|v| v == &["show", "b"]).unwrap();
    assert!(calls.iter().position(|v| v == &["stop", "a"]).unwrap() > last_show);
    assert!(f.called("enable", "b"));
}
#[test]
fn canary_failure_keeps_old_and_stops_new() {
    for state in [
        json!({"ActiveState":"failed","NRestarts":"0","MainPID":"1234"}),
        json!({"ActiveState":"active","NRestarts":"1","MainPID":"1234"}),
        json!({"ActiveState":"active","NRestarts":"0","MainPID":"5678"}),
        json!({"ActiveState":"active","NRestarts":"0","MainPID":"0"}),
    ] {
        let mut f = Fixture::new();
        f.ops.runtime.states =
            VecDeque::from_iter(std::iter::repeat_with(stable).take(7).chain([state]));
        let error = f.deploy_canary(2.0).unwrap_err().to_string();
        assert!(error.contains("canary"), "{error}");
        assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
        assert!(f.called("stop", "b"));
        assert!(!f.called("stop", "a"));
        assert!(!f.temp.0.join("active.json").exists());
    }
}
#[test]
fn inactive_slot_is_restored_after_canary_abort() {
    let mut f = Fixture::new();
    let prior_binary = f.temp.0.join("bin/llmux-server-b");
    let prior_config = f.temp.0.join("llmux-b.toml");
    fs::create_dir(prior_binary.parent().unwrap()).unwrap();
    fs::write(&prior_binary, b"rollback binary").unwrap();
    fs::set_permissions(&prior_binary, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(&prior_config, b"# rollback config").unwrap();
    fs::set_permissions(&prior_config, fs::Permissions::from_mode(0o640)).unwrap();
    let record = r#"{"slot":"a","listen":"127.0.0.1:8080"}"#;
    fs::write(f.temp.0.join("active.json"), record).unwrap();
    f.ops.runtime.states = std::iter::repeat_with(stable)
        .take(7)
        .chain([json!({"ActiveState":"active","NRestarts":"1","MainPID":"4321"})])
        .collect();

    let error = f.deploy_canary(2.0).unwrap_err().to_string();
    assert!(error.contains("canary window"), "{error}");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    assert_eq!(
        fs::read_to_string(f.temp.0.join("active.json")).unwrap(),
        record
    );
    assert_eq!(fs::read(&prior_binary).unwrap(), b"rollback binary");
    assert_eq!(fs::read(&prior_config).unwrap(), b"# rollback config");
    for (path, mode) in [(&prior_binary, 0o750), (&prior_config, 0o640)] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
        assert_eq!(
            fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with('.')
                })
                .count(),
            0
        );
    }
}
#[test]
fn inactive_slot_is_restored_after_readiness_refusal_even_if_partial() {
    for (had_binary, had_config) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut f = Fixture::new();
        let binary = f.temp.0.join("bin/llmux-server-b");
        let config = f.temp.0.join("llmux-b.toml");
        if had_binary {
            fs::create_dir(binary.parent().unwrap()).unwrap();
            fs::write(&binary, b"rollback binary").unwrap();
        }
        if had_config {
            fs::write(&config, b"# rollback config").unwrap();
        }
        f.ops.runtime.inference_errors = [Some("new slot exposes no eligible free model")].into();

        let error = f.deploy_canary(2.0).unwrap_err().to_string();
        assert!(error.contains("no eligible free model"), "{error}");
        assert!(f.called("stop", "b"));
        assert!(!f.called("stop", "a"));
        for (path, prior) in [
            (&binary, had_binary.then_some(b"rollback binary".as_slice())),
            (
                &config,
                had_config.then_some(b"# rollback config".as_slice()),
            ),
        ] {
            match prior {
                Some(bytes) => assert_eq!(fs::read(path).unwrap(), bytes),
                None => assert_eq!(fs::read(path).unwrap_err().kind(), io::ErrorKind::NotFound),
            }
        }
    }
}
#[test]
fn inactive_slot_is_restored_after_installed_config_refusal() {
    let mut f = Fixture::new();
    let binary = f.temp.0.join("bin/llmux-server-b");
    fs::create_dir(binary.parent().unwrap()).unwrap();
    fs::write(&binary, b"rollback binary").unwrap();
    f.ops.runtime.listens = ["127.0.0.1:8080".into(), "0.0.0.0:8080".into()].into();

    let error = f.deploy_canary(2.0).unwrap_err().to_string();
    assert!(error.contains("changed its listen address"), "{error}");
    assert!(!f.called("start", "b"));
    assert_eq!(fs::read(&binary).unwrap(), b"rollback binary");
    assert!(!f.temp.0.join("llmux-b.toml").exists());
}
#[test]
fn inactive_slot_restore_failure_reports_both_errors_and_restores_other_file() {
    let mut f = Fixture::new();
    let binary = f.temp.0.join("bin/llmux-server-b");
    let config = f.temp.0.join("llmux-b.toml");
    fs::create_dir(binary.parent().unwrap()).unwrap();
    fs::write(&binary, b"rollback binary").unwrap();
    fs::write(&config, b"# rollback config").unwrap();
    f.ops.runtime.inference_errors = [Some("new slot exposes no eligible free model")].into();
    f.ops.runtime.block_restore_on_stop = Some(binary.clone());

    let error = f.deploy_canary(2.0).unwrap_err().to_string();
    assert!(error.contains("no eligible free model"), "{error}");
    assert!(
        error.contains("inactive slot restoration failed"),
        "{error}"
    );
    assert!(error.contains(&*binary.to_string_lossy()), "{error}");
    assert_eq!(fs::read(&config).unwrap(), b"# rollback config");
    let backup = fs::read_dir(binary.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_file())
        .unwrap();
    assert_eq!(fs::read(&backup).unwrap(), b"rollback binary");
    assert!(error.contains(&*backup.to_string_lossy()), "{error}");
}

fn reject_candidate_with_failed_stop(f: &mut Fixture) -> String {
    f.ops.runtime.inference_errors = [Some("new slot exposes no eligible free model")].into();
    f.ops
        .runtime
        .failures
        .insert(("stop".into(), "b".into()), "cleanup failed".into());
    let error = f.deploy_canary(2.0).unwrap_err().to_string();
    assert!(error.contains("no eligible free model"), "{error}");
    assert!(
        error.contains("new slot cleanup also failed: cleanup failed"),
        "{error}"
    );
    assert_eq!(
        f.ops.runtime.active,
        BTreeSet::from(["a".into(), "b".into()])
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("bin/llmux-server-b")).unwrap(),
        "binary"
    );
    assert_eq!(
        fs::read_to_string(f.temp.0.join("llmux-b.toml")).unwrap(),
        FREE_CONFIG
    );
    error
}

#[test]
fn failed_candidate_stop_keeps_launch_files_and_reports_retained_backups() {
    let mut f = Fixture::new();
    let bin_dir = f.temp.0.join("bin");
    fs::create_dir(&bin_dir).unwrap();
    fs::write(bin_dir.join("llmux-server-b"), b"rollback binary").unwrap();
    fs::write(f.temp.0.join("llmux-b.toml"), b"# rollback config").unwrap();

    let error = reject_candidate_with_failed_stop(&mut f);
    for (dir, expected) in [
        (&bin_dir, b"rollback binary".as_slice()),
        (&f.temp.0, b"# rollback config".as_slice()),
    ] {
        let backup = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| fs::read(path).is_ok_and(|bytes| bytes == expected))
            .unwrap();
        assert!(error.contains(&*backup.to_string_lossy()), "{error}");
    }
}

#[test]
fn failed_candidate_stop_keeps_launch_files_without_backups() {
    let mut f = Fixture::new();
    reject_candidate_with_failed_stop(&mut f);
}

#[test]
fn canary_window_also_runs_on_first_install() {
    let mut f = Fixture::new();
    f.ops.runtime.active.clear();
    f.ops.runtime.states = VecDeque::from_iter(
        std::iter::repeat_with(stable)
            .take(7)
            .chain([json!({"ActiveState":"failed","NRestarts":"0","MainPID":"1234"})]),
    );
    assert!(f
        .deploy_canary(1.0)
        .unwrap_err()
        .to_string()
        .contains("canary"));
    assert!(f.ops.runtime.active.is_empty());
    assert!(f.called("stop", "a"));
}
#[test]
fn stopped_slots_deploy_to_the_unrecorded_slot() {
    for canary in [0.0, 1.0] {
        let mut f = Fixture::new();
        f.ops.runtime.active.clear();
        fs::create_dir(f.temp.0.join("bin")).unwrap();
        fs::write(f.temp.0.join("bin/llmux-server-a"), b"good").unwrap();
        fs::write(
            f.temp.0.join("active.json"),
            json!({"slot":"a","listen":"127.0.0.1:8080"}).to_string(),
        )
        .unwrap();
        f.ops.runtime.states = VecDeque::from_iter(
            std::iter::repeat_with(stable)
                .take(7)
                .chain([json!({"ActiveState":"failed","NRestarts":"0","MainPID":"1234"})]),
        );
        if canary > 0.0 {
            assert!(f
                .deploy_canary(canary)
                .unwrap_err()
                .to_string()
                .contains("canary"));
        } else {
            f.ops.runtime.healthy = false;
            assert!(f.deploy().unwrap_err().to_string().contains("health"));
        }
        assert_eq!(
            fs::read(f.temp.0.join("bin/llmux-server-a")).unwrap(),
            b"good"
        );
        assert!(!f.called("stop", "a"));
        assert!(f.called("stop", "b"));
    }
}
#[test]
fn record_with_only_a_valid_slot_still_guides_slot_choice() {
    let mut f = Fixture::new();
    f.ops.runtime.active.clear();
    fs::create_dir(f.temp.0.join("bin")).unwrap();
    fs::write(f.temp.0.join("bin/llmux-server-a"), b"good").unwrap();
    fs::write(
        f.temp.0.join("active.json"),
        json!({"slot":"a","listen":"bad"}).to_string(),
    )
    .unwrap();
    f.ops.runtime.healthy = false;
    assert!(f.deploy().unwrap_err().to_string().contains("health"));
    assert_eq!(
        fs::read(f.temp.0.join("bin/llmux-server-a")).unwrap(),
        b"good"
    );
    assert!(f.called("stop", "b"));
}
#[test]
fn invalid_record_does_not_block_redeploy() {
    let mut f = Fixture::new();
    f.ops.runtime.active.clear();
    fs::write(f.temp.0.join("active.json"), "{").unwrap();
    assert_eq!(f.deploy().unwrap(), "a");
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["a".into()]));
    let record: Value =
        serde_json::from_slice(&fs::read(f.temp.0.join("active.json")).unwrap()).unwrap();
    assert_eq!(record["slot"], "a");
}
#[test]
fn invalid_config_does_not_touch_units() {
    let mut f = Fixture::new();
    f.ops.runtime.fail_check = true;
    assert!(f.deploy().unwrap_err().to_string().contains("invalid"));
    assert!(!f
        .ops
        .runtime
        .calls
        .iter()
        .any(|v| v[0] == "start" || v[0] == "stop"));
}
#[test]
fn guard_recovers_only_when_no_active_slot_and_unhealthy() {
    let mut f = Fixture::new();
    fs::write(
        f.temp.0.join("active.json"),
        json!({"slot":"b","listen":"127.0.0.1:8080"}).to_string(),
    )
    .unwrap();
    f.ops.runtime.healthy = false;
    f.ops.guard().unwrap();
    assert!(!f.called("start", "b"));
    f.ops.runtime.active.clear();
    f.ops.runtime.healthy = true;
    f.ops.guard().unwrap();
    assert!(!f.called("start", "b"));
    f.ops.runtime.healthy = false;
    f.ops.guard().unwrap();
    assert!(f.called("start", "b"));
}
#[test]
fn guard_without_record_is_noop() {
    let mut f = Fixture::new();
    f.ops.runtime.active.clear();
    f.ops.guard().unwrap();
    assert!(!f.ops.runtime.calls.iter().any(|v| v[0] == "start"));
}
#[test]
fn restarting_slot_is_busy() {
    assert!(llmux2_ops::unit_active(3, "activating").unwrap());
    assert!(!llmux2_ops::unit_active(3, "inactive").unwrap());
    let mut f = Fixture::new();
    assert_eq!(f.ops.status().unwrap()["active"], json!(["a"]));
}

#[test]
fn installed_check_runs_before_start_and_sampling_is_exact() {
    let mut f = Fixture::new();
    f.deploy().unwrap();
    let calls = &f.ops.runtime.calls;
    let checks: Vec<_> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c[0] == "check")
        .collect();
    assert_eq!(checks.len(), 2);
    assert!(checks[1].0 < calls.iter().position(|c| c == &["start", "b"]).unwrap());
    assert_eq!(
        checks[1].1[1],
        f.temp.0.join("bin/llmux-server-b").display().to_string()
    );
    assert_eq!(calls.iter().filter(|c| c == &&["show", "b"]).count(), 8);
    assert_eq!(f.ops.runtime.waits, vec![0.5; 6]);
    assert_eq!(f.ops.runtime.health_calls, 1);
    for (path, mode) in [
        ("bin/llmux-server-b", 0o700),
        ("llmux-b.toml", 0o600),
        ("active.json", 0o600),
    ] {
        assert_eq!(
            fs::metadata(f.temp.0.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            mode
        );
    }
}
#[test]
fn failed_health_has_sixty_attempts_and_cleanup_wording() {
    let mut f = Fixture::new();
    f.ops.runtime.healthy = false;
    assert_eq!(
        f.deploy().unwrap_err().to_string(),
        "deployment failed; old slot unchanged: new slot health check timed out"
    );
    assert_eq!(f.ops.runtime.health_calls, 60);
    assert_eq!(f.ops.runtime.waits, vec![0.5; 66]);
    assert!(!f.temp.0.join("active.json").exists());
}
#[test]
fn conflicting_slots_and_installed_listen_fail_before_start() {
    let mut f = Fixture::new();
    f.ops.runtime.active.insert("b".into());
    assert_eq!(
        f.deploy().unwrap_err().to_string(),
        "both slots are active; inspect status and stop the unwanted slot first"
    );
    assert!(!f.temp.0.join("bin").exists());
    let mut f = Fixture::new();
    f.ops.runtime.listens = VecDeque::from(["127.0.0.1:8080".into(), "0.0.0.0:8080".into()]);
    assert_eq!(
        f.deploy().unwrap_err().to_string(),
        "installed configuration changed its listen address"
    );
    assert!(!f.called("start", "b"));
    assert!(!f.called("stop", "b"));
}
#[test]
fn cleanup_and_handoff_errors_keep_their_exact_wording() {
    let mut f = Fixture::new();
    f.ops.runtime.fail_start = true;
    f.ops
        .runtime
        .failures
        .insert(("stop".into(), "b".into()), "cleanup failed".into());
    assert_eq!(
        f.deploy().unwrap_err().to_string(),
        "deployment failed: start failed; new slot cleanup also failed: cleanup failed"
    );
    for (action, slot) in [("stop", "a"), ("enable", "b"), ("disable", "a")] {
        let mut f = Fixture::new();
        f.ops
            .runtime
            .failures
            .insert((action.into(), slot.into()), "unit failed".into());
        assert_eq!(
            f.deploy().unwrap_err().to_string(),
            "handoff reached old-slot stop; new slot remains running; inspect status: unit failed"
        );
        assert!(f.ops.runtime.active.contains("b"));
        assert!(!f.called("stop", "b"));
        assert_eq!(
            fs::read(f.temp.0.join("bin/llmux-server-b")).unwrap(),
            b"binary"
        );
        assert_eq!(
            fs::read_to_string(f.temp.0.join("llmux-b.toml")).unwrap(),
            FREE_CONFIG
        );
    }
}
#[test]
fn record_write_failure_after_handoff_leaves_new_slot_running() {
    let mut f = Fixture::new();
    fs::create_dir(f.temp.0.join("active.json")).unwrap();
    assert!(f
        .deploy()
        .unwrap_err()
        .to_string()
        .starts_with("handoff reached old-slot stop; new slot remains running; inspect status: "));
    assert_eq!(f.ops.runtime.active, BTreeSet::from(["b".into()]));
    assert!(!f.called("stop", "b"));
}

#[test]
fn candidate_with_far_fewer_free_models_is_refused_before_readiness_and_old_slot_keeps_serving() {
    // The 2026-12-08 regression: a readiness fix let a build through that
    // cut the free-only catalog from 167 models to 2.
    let mut f = Fixture::new();
    f.ops.runtime.active_free = [Some(167)].into();
    f.ops.runtime.candidate_free = [2].into();
    let error = f.deploy().unwrap_err().to_string();
    assert!(
        error.contains("new slot exposes far fewer free models than the active slot: 167 -> 2"),
        "{error}"
    );
    assert!(f.called("stop", "b"));
    assert!(!f.called("stop", "a"));
    assert!(
        f.ops.runtime.inference_pids.is_empty(),
        "readiness chat must not run after the free-model refusal: {:?}",
        f.ops.runtime.inference_pids
    );
}

#[test]
fn candidate_below_half_the_active_free_models_is_refused_at_odd_counts() {
    // Integer division rounded half down: 1 -> 0 and 3 -> 1 passed as "at
    // least half" although the candidate exposes less than half. The
    // spec's threshold is "below half", at every count.
    for (active, candidate) in [(1, 0), (3, 1), (5, 2), (167, 83)] {
        let mut f = Fixture::new();
        f.ops.runtime.active_free = [Some(active)].into();
        f.ops.runtime.candidate_free = [candidate].into();
        let error = f.deploy().unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "new slot exposes far fewer free models than the active slot: {active} -> {candidate}"
            )),
            "{active} -> {candidate}: {error}"
        );
        assert!(!f.called("stop", "a"), "{active} -> {candidate}");
        assert!(
            f.ops.runtime.inference_pids.is_empty(),
            "{active} -> {candidate}"
        );
    }
}

#[test]
fn candidate_with_at_least_half_the_active_free_models_continues_to_readiness() {
    for (active, candidate) in [(167, 160), (167, 84), (20, 10), (20, 19), (1, 1), (0, 0)] {
        let mut f = Fixture::new();
        f.ops.runtime.active_free = [Some(active)].into();
        f.ops.runtime.candidate_free = [candidate].into();
        assert_eq!(f.deploy().unwrap(), "b", "{active} -> {candidate}");
        assert_eq!(
            f.ops.runtime.inference_pids.len(),
            1,
            "{active} -> {candidate}"
        );
        assert!(f.called("stop", "a"), "{active} -> {candidate}");
    }
}

#[test]
fn free_model_comparison_is_skipped_without_an_active_slot_or_a_readable_active_catalog() {
    // First install: no slot is active, so there is nothing to compare against.
    let mut f = Fixture::new();
    f.ops.runtime.active = BTreeSet::new();
    f.ops.runtime.active_free = [Some(167)].into();
    assert_eq!(f.deploy().unwrap(), "a");
    // The active slot cannot be read (HTTP or transport error, no catalog):
    // that says nothing about the candidate, so readiness proceeds.
    let mut f = Fixture::new();
    f.ops.runtime.active_free = [None].into();
    assert_eq!(f.deploy().unwrap(), "b");
    assert_eq!(f.ops.runtime.inference_pids.len(), 1);
}

#[test]
fn allow_free_model_drop_skips_only_the_free_model_comparison() {
    let mut f = Fixture::new();
    f.ops.runtime.active_free = [Some(167)].into();
    f.ops.runtime.candidate_free = [2].into();
    f.ops.runtime.inference_errors = [Some("readiness chat failed")].into();
    let error = f.deploy_with_options(0.0, true).unwrap_err().to_string();
    assert!(error.contains("readiness chat failed"), "{error}");
    assert!(f.called("stop", "b"));
    assert!(!f.called("stop", "a"));
    // The bypass skips the comparison only: neither slot's catalog was read.
    assert_eq!(f.ops.runtime.active_free.len(), 1);
    assert_eq!(f.ops.runtime.candidate_free.len(), 1);
    assert_eq!(f.ops.runtime.inference_pids.len(), 1);
}
#[test]
fn atomic_write_replaces_private_files_and_cleans_failed_temporaries() {
    let temp = Temp::new();
    let path = temp.0.join("target");
    llmux2_ops::atomic_write(&path, |out| out.write_all(b"old"), 0o600).unwrap();
    let error = llmux2_ops::atomic_write(
        &path,
        |out| {
            out.write_all(b"partial")?;
            Err(io::Error::other("writer failed"))
        },
        0o700,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "writer failed");
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    llmux2_ops::atomic_write(&path, |out| out.write_all(b"new"), 0o700).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let directory = temp.0.join("directory");
    fs::create_dir(&directory).unwrap();
    assert!(llmux2_ops::atomic_write(&directory, |_| Ok(()), 0o600).is_err());
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 2);
}
#[test]
fn record_and_status_validate_inputs_and_guard_ignores_records_when_busy() {
    let mut f = Fixture::new();
    assert_eq!(
        f.ops.status().unwrap(),
        json!({"active":["a"],"recorded":null,"healthy":false})
    );
    let record = f.temp.0.join("active.json");
    for text in [
        "{",
        "{}",
        r#"{"slot":"c"}"#,
        r#"{"slot":"a","listen":"bad"}"#,
        r#"{"slot":"a"}"#,
    ] {
        fs::write(&record, text).unwrap();
        assert!(f.ops.record().is_err());
        f.ops.guard().unwrap();
    }
    fs::write(
        &record,
        json!({"slot":"a","listen":"[::]:8080"}).to_string(),
    )
    .unwrap();
    assert_eq!(f.ops.status().unwrap()["healthy"], true);
}
#[test]
fn address_and_unit_state_mapping() {
    for (listen, host, port) in [
        ("0.0.0.0:80", "127.0.0.1", 80),
        ("[::]:90", "::1", 90),
        ("[2001:db8::1]:443", "2001:db8::1", 443),
        ("127.0.0.2:12", "127.0.0.2", 12),
    ] {
        assert_eq!(
            llmux2_ops::address_parts(listen).unwrap(),
            (host.parse::<IpAddr>().unwrap(), port)
        );
    }
    for listen in ["bad", "localhost:12", "127.0.0.1:x"] {
        assert!(llmux2_ops::address_parts(listen).is_err());
    }
    for code in [0, 3] {
        for state in [
            "active",
            "reloading",
            "activating",
            "deactivating",
            "refreshing",
        ] {
            assert!(llmux2_ops::unit_active(code, state).unwrap());
        }
        for state in ["inactive", "failed"] {
            assert!(!llmux2_ops::unit_active(code, state).unwrap());
        }
        assert_eq!(
            llmux2_ops::unit_active(code, "unknown")
                .unwrap_err()
                .to_string(),
            "unexpected unit state: unknown"
        );
    }
    assert!(llmux2_ops::unit_active(1, "active").is_err());
}

#[test]
fn scoped_ipv6_is_accepted_by_deploy_status_and_guard() {
    for listen in ["[fe80::1%2]:8080", "[fe80::1%eth0]:8080", "[::%eth0]:8080"] {
        assert!(llmux2_ops::address_parts(listen).is_ok(), "{listen}");
        let mut f = Fixture::new();
        f.ops.runtime.listens.extend([listen.into(), listen.into()]);
        assert_eq!(f.deploy().unwrap(), "b");
        assert_eq!(f.ops.status().unwrap()["recorded"]["listen"], listen);
        f.ops.runtime.active.clear();
        f.ops.runtime.healthy = false;
        f.ops.guard().unwrap();
        assert!(f.ops.runtime.active.contains("b"));
    }
    assert_eq!(
        llmux2_ops::address_parts("[::%eth0]:8080").unwrap().0,
        "::1".parse::<IpAddr>().unwrap()
    );
    for listen in [
        "[fe80::1%]:8080",
        "[fe80::1%eth%0]:8080",
        "127.0.0.1%2:8080",
    ] {
        assert!(llmux2_ops::address_parts(listen).is_err());
    }
}
#[test]
fn scoped_ipv6_health_probe_connects_over_loopback() {
    use std::io::{BufRead, BufReader};
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.0 200 OK\r\n\r\nok")
                .unwrap();
        }
    });
    for zone in ["1", "lo"] {
        assert!(llmux2_ops::health(&format!("[::1%{zone}]:{port}")).unwrap());
    }
    server.join().unwrap();
    assert!(!llmux2_ops::health("[fe80::1%llmux-no-interface]:8080").unwrap());
}
#[test]
fn health_requires_http_200_and_exact_ok_body() {
    use std::io::{BufRead, BufReader};
    for (response, expected) in [
        ("HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nokay", false),
        ("HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nok\n", false),
        ("HTTP/1.0 200 OK\r\n\r\nok-degraded", false),
        ("HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok", true),
        ("HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\nok", false),
        ("HTTP/1.0 200 OK\r\nContent-Length: 1\r\n\r\nok", false),
        ("HTTP/1.0 200 OK\r\nContent-Length: wat\r\n\r\nok", false),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n", true),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\no\r\n1;ext=yes\r\nk\r\n0\r\n\r\n", true),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nok\n\r\n0\r\n\r\n", false),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nwat\r\nok\r\n", false),
        ("HTTP/1.0 503 Unavailable\r\n\r\nok", false),
        ("HTTP/1.1 200 OK\r\n\r\nno", false),
        ("garbage\r\n\r\nok", false),
        ("HTTP/1.0 200 OK\r\n", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /healthz HTTP/1.0\r\n");
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
        });
        assert_eq!(
            llmux2_ops::health(&format!("0.0.0.0:{}", address.port())).unwrap(),
            expected
        );
        thread.join().unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    assert!(!llmux2_ops::health(&address.to_string()).unwrap());
    assert!(llmux2_ops::health("127.0.0.1:65536").is_err());
}
