//! prune.sh end-to-end: the released wrapper refuses to run when its bytes do
//! not match the hash the release installed, proves the producer's declared
//! inputs, refuses a snapshot without a fresh manifest, applies the declared
//! site patch, and still shreds the plaintext credential export on every exit
//! path without touching the shared secrets directory.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The serving slot's configuration. The snapshot manifest has to cover every
/// model, leg and credential this file carries, so the fixture states the same
/// set on both sides.
const ACTIVE: &str = r#"
[server]
listen = "127.0.0.1:8090"

[[models]]
name = "served-model"
[[models.deployments]]
id = "served-leg"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

const MODELS: &[&str] = &["served-model"];
const DEPLOYMENTS: &[&str] = &["served-leg"];
const CREDENTIALS: &[&str] = &[];

fn sha256(path: &Path) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(fs::read(path).unwrap());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The snapshot holds decrypted provider keys, so it is written 0600.
fn set_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions).unwrap();
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Fixture {
    home: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "llmux2-ops-prune-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let dir = home.join("llmux2");
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("secrets")).unwrap();
        // The released wrapper is installed with the hash of its own bytes.
        // The harness runs the repo source, so its hash is the released one.
        fs::write(
            dir.join("bin/llmux2-prune.sh.sha256"),
            format!("{}\n", sha256(&Self::script())),
        )
        .unwrap();
        // The reviewed parked-legs list ships the same way: the wrapper refuses
        // to decide which legs to leave out from bytes it cannot prove.
        let parked = dir.join("bin/parked-legs.toml");
        fs::write(&parked, b"schema_version = 1\n").unwrap();
        fs::write(
            dir.join("bin/parked-legs.toml.sha256"),
            format!("{}\n", sha256(&parked)),
        )
        .unwrap();
        fs::write(dir.join("export.json"), b"{\"credentials\":[]}").unwrap();
        set_private(&dir.join("export.json"));
        fs::write(dir.join("dead-models.json"), b"[]").unwrap();
        fs::write(dir.join("site.toml"), b"{}").unwrap();
        fs::write(dir.join("site-patch.toml"), b"schema_version = 1\n").unwrap();
        fs::write(dir.join("import.env"), b"IMPORT_FLAGS=()\n").unwrap();
        fs::write(
            dir.join("active.json"),
            b"{\"slot\":\"a\",\"listen\":\"127.0.0.1:8090\"}",
        )
        .unwrap();
        fs::write(dir.join("llmux-a.toml"), ACTIVE).unwrap();
        // Written after the snapshot, so the statement is about those bytes.
        Self::write_manifest_for(
            &dir.join("export.json"),
            unix_now(),
            MODELS,
            DEPLOYMENTS,
            CREDENTIALS,
        );
        Self { home }
    }

    fn dir(&self) -> PathBuf {
        self.home.join("llmux2")
    }

    fn script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("prune.sh")
    }

    fn write_manifest_for(
        snapshot: &Path,
        observed_at: u64,
        models: &[&str],
        deployments: &[&str],
        credentials: &[&str],
    ) {
        let manifest = serde_json::json!({
            "schema_version": 1,
            "observed_at_unix": observed_at,
            "source": "site-dump",
            "models": models,
            "deployments": deployments,
            "credentials": credentials,
        });
        let path = PathBuf::from(format!("{}.manifest.json", snapshot.display()));
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    /// Keep the snapshot instead of the transient export, and record a fresh
    /// statement about its bytes.
    fn retain_snapshot(&self) {
        let dir = self.dir();
        let export = dir.join("export.json");
        let retained = dir.join("export.snapshot.json");
        fs::rename(&export, &retained).unwrap();
        // A fresh manifest: the retained bytes are what the site now reads.
        Self::write_manifest_for(&retained, unix_now(), MODELS, DEPLOYMENTS, CREDENTIALS);
    }

    fn stub(&self, name: &str, script: &str) {
        let path = self.dir().join("bin").join(name);
        fs::write(&path, format!("#!/usr/bin/env bash\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// A deploy stub that logs every invocation, so a test can see the order of
    /// the freshness, site-patch, hold and deploy steps.
    fn deploy_stub(&self) {
        self.stub(
            "llmux2-deploy",
            r#"printf '%s\n' "$*" >> "$HOME/llmux2/deploy.log"
exit 0
"#,
        );
    }

    fn import_stub(&self) {
        self.stub(
            "llmux-import",
            r#"printf '%s\n' "$@" >> "$HOME/llmux2/import.args"
if [[ "$1" == "--verify-trusted" ]]; then
    printf 'verify-trusted\n' >> "$HOME/llmux2/steps.log"
    printf '%s\n' "$@" > "$HOME/llmux2/verify.args"
    [[ ! -f "$HOME/llmux2/verify.refuses" ]] || exit 4
    exit 0
fi
printf 'import\n' >> "$HOME/llmux2/steps.log"
touch "$HOME/llmux2/llmux-next.toml"
"#,
        );
    }

    /// The real `freshness` checker. A test that asserts the wrapper stops on
    /// a bad manifest has to run the checker itself: a logging stub exits 0
    /// no matter what the wrapper asks, which would prove only that the
    /// wrapper called something.
    fn real_deploy(&self) {
        let binary = env!("CARGO_BIN_EXE_llmux2-deploy");
        let target = self.dir().join("bin/llmux2-deploy");
        fs::write(
            &target,
            format!("#!/usr/bin/env bash\nexec '{binary}' \"$@\"\n"),
        )
        .unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self) -> Output {
        self.run_path(&Self::script())
    }

    fn run_path(&self, script: &Path) -> Output {
        Command::new("bash")
            .arg(script)
            .env("HOME", &self.home)
            .env_remove("LLMUX_IMPORT_SNAPSHOT")
            .output()
            .unwrap()
    }

    fn export_exists(&self) -> bool {
        self.dir().join("export.json").exists()
    }

    fn candidate_exists(&self) -> bool {
        self.dir().join("llmux-next.toml").exists()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn assert_rejected(fixture: &Fixture, output: &Output, expected: &str) {
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        !output.status.success(),
        "prune accepted a state it must refuse: {error}"
    );
    assert!(error.contains(expected), "{error}");
    assert!(
        !fixture.candidate_exists(),
        "the import must not run before the contract is proven: {error}"
    );
}

#[test]
fn prune_regenerates_twice_from_a_retained_snapshot_without_a_live_export() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fixture.retain_snapshot();
    let snapshot = dir.join("export.snapshot.json");
    let contents = b"{\"credentials\":[]}";
    fixture.import_stub();
    fixture.deploy_stub();
    for _ in 0..2 {
        let output = fixture.run();
        assert!(
            output.status.success(),
            "prune failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&snapshot).unwrap(), contents);
        assert!(!fixture.export_exists());
    }
    let log = fs::read_to_string(dir.join("deploy.log")).unwrap();
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(
        lines.len(),
        8,
        "each run proves freshness, patches the site, holds the drift, then deploys: {log}"
    );
    for base in [0, 4] {
        assert!(
            lines[base].starts_with("freshness --snapshot "),
            "run did not prove the snapshot first: {log}"
        );
        assert!(
            lines[base + 1].starts_with("site-patch --config "),
            "run did not apply the declared site patch: {log}"
        );
        assert!(
            lines[base + 2].starts_with("hold-drift --config ")
                && lines[base + 2].contains("--observed-at "),
            "run did not hold the billing drift before the swap: {log}"
        );
        assert!(
            lines[base + 3].starts_with("deploy --binary "),
            "run did not deploy last: {log}"
        );
    }
    // The hold can only bind the drift to the served slot if it receives every
    // input the importer consumed; a missing flag fails the real step.
    for base in [0, 4] {
        let hold = format!("{} ", lines[base + 2]);
        for (flag, path) in [
            ("--config", dir.join("llmux-next.toml")),
            ("--snapshot", snapshot.clone()),
            ("--site", dir.join("site.toml")),
            ("--dead-models", dir.join("dead-models.json")),
            ("--importer", dir.join("bin/llmux-import")),
            ("--import-env", dir.join("import.env")),
        ] {
            // A trailing space lets the last flag on the line match too; no
            // path contains one, so a flag/value pair is unambiguous.
            assert!(
                hold.contains(&format!(" {flag} {}", path.display())),
                "hold step did not receive {flag}: {log}"
            );
        }
    }
    let patch = format!("{} ", lines[1]);
    assert!(
        patch.contains(&format!(
            " --config {}",
            dir.join("llmux-next.toml").display()
        )) && patch.contains(&format!(
            " --patch {}",
            dir.join("site-patch.toml").display()
        )),
        "site patch step did not receive the candidate and the declaration: {log}"
    );
}

#[test]
fn prune_rejects_a_snapshot_that_uses_the_legacy_export_file() {
    for snapshot_name in ["archive.json", "export.snapshot.json", "export.json"] {
        let fixture = Fixture::new();
        let dir = fixture.dir();
        let snapshot = dir.join(snapshot_name);
        if snapshot_name != "export.json" {
            fs::hard_link(dir.join("export.json"), &snapshot).unwrap();
        }
        if snapshot_name != "export.snapshot.json" {
            fs::write(
                dir.join("import.env"),
                format!(
                    "IMPORT_FLAGS=()\nLLMUX_IMPORT_SNAPSHOT=\"$HOME/llmux2/{snapshot_name}\"\n"
                ),
            )
            .unwrap();
        }
        fixture.import_stub();
        fixture.deploy_stub();

        let output = fixture.run();
        assert!(
            !output.status.success(),
            "prune accepted a snapshot using the reserved legacy export: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("reserved for transient filter results"));
        assert!(!fixture.candidate_exists(), "import must not run");
        assert_eq!(
            fs::read(dir.join("export.json")).ok().as_deref(),
            Some(b"{\"credentials\":[]}".as_slice()),
            "prune removed or damaged export.json while rejecting the snapshot"
        );
        assert_eq!(fs::read(snapshot).unwrap(), b"{\"credentials\":[]}");
    }
}

#[test]
fn a_leftover_filter_result_is_removed_on_a_failing_path() {
    // The old filter wrote export.filtered.json and the wrapper read it as the
    // snapshot. It holds the same decrypted provider keys, so a box that still
    // has the file must not keep it after a run that fails early.
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let filtered = dir.join("export.filtered.json");
    fs::write(
        &filtered,
        b"{\"credentials\":[{\"key\":\"sk-live-marker-value\"}]}",
    )
    .unwrap();
    set_private(&filtered);
    fs::remove_file(dir.join("site.toml")).unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(!output.status.success());
    assert!(
        !filtered.exists(),
        "the filter result survived a failing run"
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-marker-value"),
        "the cleanup must not print the file's content: {error}"
    );
}

#[test]
fn a_filter_result_may_not_be_declared_as_the_snapshot() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let filtered = dir.join("export.filtered.json");
    fs::write(&filtered, b"{\"credentials\":[]}").unwrap();
    set_private(&filtered);
    fs::write(
        dir.join("import.env"),
        b"IMPORT_FLAGS=()\nLLMUX_IMPORT_SNAPSHOT=\"$HOME/llmux2/export.filtered.json\"\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("reserved for transient filter results"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.candidate_exists(), "import must not run");
}

#[test]
fn an_import_flag_may_not_name_a_reserved_transient_as_the_snapshot() {
    // IMPORT_FLAGS is a declaration too: naming export.json or the old
    // filter's result there would make the reserved transient the input the
    // hold records and the freshness check reads, which the reservation
    // forbids just as much as LLMUX_IMPORT_SNAPSHOT does.
    for snapshot_name in ["export.json", "export.filtered.json"] {
        let fixture = Fixture::new();
        let dir = fixture.dir();
        if snapshot_name == "export.filtered.json" {
            fs::write(dir.join(snapshot_name), b"{\"credentials\":[]}").unwrap();
            set_private(&dir.join(snapshot_name));
        }
        fs::write(
            dir.join("import.env"),
            format!("IMPORT_FLAGS=(--input \"$HOME/llmux2/{snapshot_name}\")\n"),
        )
        .unwrap();
        fixture.import_stub();
        fixture.deploy_stub();
        let output = fixture.run();
        assert!(
            !output.status.success(),
            "prune accepted {snapshot_name} as an --input snapshot: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("reserved for transient filter results"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!fixture.candidate_exists(), "import must not run");
    }
}

/// Declare a reserved transient in the environment, in `--input`, or in both,
/// and prove the run is refused before the import. Each source is checked on
/// its own: a valid value in one must not stand in for the other's check.
fn assert_mixed_declaration_refused(env_name: &str, flag_name: &str, filtered_declared: bool) {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let filtered = dir.join("export.filtered.json");
    if filtered_declared {
        fs::write(&filtered, b"{\"credentials\":[]}").unwrap();
        set_private(&filtered);
    }
    let snapshot = dir.join("site-snapshot.json");
    fs::write(&snapshot, b"{\"credentials\":[]}").unwrap();
    set_private(&snapshot);
    Fixture::write_manifest_for(&snapshot, unix_now(), &[], &[], &[]);
    fs::write(
        dir.join("import.env"),
        format!(
            "IMPORT_FLAGS=(--input \"$HOME/llmux2/{flag_name}\")\nLLMUX_IMPORT_SNAPSHOT=\"$HOME/llmux2/{env_name}\"\n"
        ),
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        !output.status.success(),
        "prune accepted the mixed declaration env={env_name} --input={flag_name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("reserved for transient filter results"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.candidate_exists(), "import must not run");
    assert!(
        !dir.join("import.args").exists(),
        "the importer must not be invoked at all"
    );
    assert!(
        !filtered.exists(),
        "a refused run must not leave the filter's result behind"
    );
    assert_eq!(
        fs::read(&snapshot).ok().as_deref(),
        Some(b"{\"credentials\":[]}".as_slice()),
        "the site's named snapshot must survive the refusal"
    );
}

#[test]
fn a_reserved_environment_name_is_not_hidden_by_a_valid_import_flag() {
    // The regression: the environment name was overwritten by the --input
    // name, so this mix succeeded and left export.json (a decrypted dump) on
    // disk after a run that exited 0.
    assert_mixed_declaration_refused("export.json", "site-snapshot.json", false);
}

#[test]
fn a_valid_environment_name_is_not_hidden_by_a_reserved_import_flag() {
    assert_mixed_declaration_refused("site-snapshot.json", "export.json", false);
}

#[test]
fn two_reserved_names_in_one_declaration_are_refused() {
    assert_mixed_declaration_refused("export.json", "export.filtered.json", true);
}

#[test]
fn the_export_is_shredded_when_import_env_fails() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("import.env"),
        b"IMPORT_FLAGS=()\nfalse\n",
    )
    .unwrap();
    let output = fixture.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !fixture.export_exists(),
        "export.json survived a failed import.env"
    );
}

#[test]
fn a_retained_snapshot_is_preserved_when_import_env_fails() {
    for snapshot_name in ["export.snapshot.json", "archive.json", "export.json"] {
        let fixture = Fixture::new();
        let dir = fixture.dir();
        let snapshot = dir.join(snapshot_name);
        fs::write(&snapshot, b"{\"credentials\":[]}").unwrap();
        set_private(&snapshot);
        let import_env = if snapshot_name == "export.snapshot.json" {
            "IMPORT_FLAGS=()\nfalse\n".to_string()
        } else {
            format!(
                "IMPORT_FLAGS=()\nLLMUX_IMPORT_SNAPSHOT=\"$HOME/llmux2/{snapshot_name}\"\nfalse\n"
            )
        };
        fs::write(dir.join("import.env"), import_env).unwrap();
        let output = fixture.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            fs::read(snapshot).ok().as_deref(),
            Some(b"{\"credentials\":[]}".as_slice()),
            "failed import.env removed or damaged the declared snapshot {snapshot_name}"
        );
    }
}

#[test]
fn cleanup_preserves_hard_linked_bytes_when_import_env_fails_before_selecting_a_snapshot() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let archive = dir.join("archive.json");
    fs::hard_link(dir.join("export.json"), &archive).unwrap();
    fs::write(
        dir.join("import.env"),
        b"IMPORT_FLAGS=()\nfalse\nLLMUX_IMPORT_SNAPSHOT=\"$HOME/llmux2/archive.json\"\n",
    )
    .unwrap();

    assert_eq!(fixture.run().status.code(), Some(1));
    assert!(!fixture.export_exists());
    assert_eq!(
        fs::read(archive).unwrap(),
        b"{\"credentials\":[]}",
        "legacy cleanup damaged the hard-linked archive"
    );
}

#[test]
fn the_export_is_shredded_when_the_import_fails() {
    let fixture = Fixture::new();
    fixture.stub("llmux-import", "exit 1\n");
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(!output.status.success(), "failing import must fail the run");
    assert!(
        !fixture.export_exists(),
        "export.json survived a failed import: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_export_is_shredded_after_a_successful_run() {
    let fixture = Fixture::new();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.export_exists(), "export.json survived a clean run");
    assert!(
        fixture.dir().join("secrets").exists(),
        "the shared secrets directory was removed"
    );
    assert_eq!(
        fs::read_to_string(fixture.dir().join("bin/llmux2-prune.sh.sha256"))
            .unwrap()
            .trim(),
        sha256(&Fixture::script()),
        "the released hash is the contract the wrapper proves itself against"
    );
}

#[test]
fn the_import_receives_the_recorded_active_slot_config_as_trusted_input() {
    let fixture = Fixture::new();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(fixture.dir().join("import.args")).unwrap();
    let trusted = fixture.dir().join("llmux-a.toml");
    assert!(
        args.contains(&format!("--trusted-config\n{}\n", trusted.display())),
        "active config was not passed as trusted input: {args}"
    );
}

#[test]
fn prune_never_deploys_when_the_hold_step_fails() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fixture.import_stub();
    fixture.stub(
        "llmux2-deploy",
        "printf '%s\\n' \"$1\" >> \"$HOME/llmux2/deploy.log\"\nif [[ \"$1\" == \"hold-drift\" ]]; then exit 3; fi\nexit 0\n",
    );
    let output = fixture.run();
    assert!(
        !output.status.success(),
        "a failed hold step still deployed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.join("deploy.log")).unwrap(),
        "freshness\nsite-patch\nhold-drift\n",
        "the swap ran after the hold step failed"
    );
}

#[test]
fn the_patched_candidate_is_verified_before_the_hold_and_the_swap() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fixture.import_stub();
    fixture.stub(
        "llmux2-deploy",
        "printf '%s\\n' \"$1\" >> \"$HOME/llmux2/steps.log\"\nexit 0\n",
    );
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.join("steps.log")).unwrap(),
        "freshness\nimport\nsite-patch\nverify-trusted\nhold-drift\ndeploy\n",
        "the guard must judge the bytes the declared rules produced"
    );
}

#[test]
fn a_refused_post_patch_guard_stops_the_run_before_the_hold_and_the_swap() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fixture.import_stub();
    fixture.stub(
        "llmux2-deploy",
        "printf '%s\\n' \"$1\" >> \"$HOME/llmux2/steps.log\"\nexit 0\n",
    );
    fs::write(dir.join("verify.refuses"), b"").unwrap();
    let output = fixture.run();
    assert!(
        !output.status.success(),
        "a refused candidate was held and swapped: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.join("steps.log")).unwrap(),
        "freshness\nimport\nsite-patch\nverify-trusted\n",
        "the run continued past a refused candidate"
    );
    let args = fs::read_to_string(dir.join("verify.args")).unwrap();
    assert!(
        args.contains("--verify-trusted\n")
            && args.contains(&format!(
                "--trusted-config\n{}\n",
                dir.join("llmux-a.toml").display()
            )),
        "the guard did not receive the patched candidate and the served slot: {args}"
    );
}

#[test]
fn the_export_is_shredded_on_the_early_bails() {
    // No site overlay -> the run bails before importing.
    let fixture = Fixture::new();
    fs::remove_file(fixture.dir().join("site.toml")).unwrap();
    let output = fixture.run();
    assert!(!output.status.success());
    assert!(
        !fixture.export_exists(),
        "export.json survived an early bail"
    );
}

#[test]
fn the_hold_records_the_snapshot_a_site_names_in_its_import_flags() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    // The site reads its catalog from a file it passes to the importer as
    // `--input`; the environment default is a different, older file, so a
    // hold that recorded the default would bind the drift to the wrong bytes.
    let named = dir.join("site-snapshot.json");
    fs::write(&named, b"{\"credentials\":[]}").unwrap();
    set_private(&named);
    fs::write(dir.join("export.snapshot.json"), b"{\"credentials\":[]}").unwrap();
    set_private(&dir.join("export.snapshot.json"));
    Fixture::write_manifest_for(&named, unix_now(), MODELS, DEPLOYMENTS, CREDENTIALS);
    fs::write(
        dir.join("import.env"),
        b"IMPORT_FLAGS=(--input \"$HOME/llmux2/site-snapshot.json\")\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The importer read the named file, so freshness and the hold must use it.
    let args = fs::read_to_string(dir.join("import.args")).unwrap();
    assert!(
        args.contains(&format!("--input\n{}\n", named.display())),
        "the importer did not read the named snapshot: {args}"
    );
    let log = fs::read_to_string(dir.join("deploy.log")).unwrap();
    let freshness = log
        .lines()
        .find(|line| line.starts_with("freshness "))
        .unwrap_or_else(|| panic!("no freshness step in: {log}"));
    assert!(
        format!("{freshness} ").contains(&format!(" --snapshot {} ", named.display())),
        "freshness proved a snapshot the import did not read: {log}"
    );
    let hold = log
        .lines()
        .find(|line| line.starts_with("hold-drift "))
        .unwrap_or_else(|| panic!("no hold step in: {log}"));
    assert!(
        format!("{hold} ").contains(&format!(" --snapshot {} ", named.display())),
        "the hold recorded a snapshot the import did not read: {log}"
    );
    assert!(
        !hold.contains(&format!(
            "--snapshot {}",
            dir.join("export.snapshot.json").display()
        )),
        "the hold recorded the environment default over the site's own input: {log}"
    );
}

#[test]
fn a_wrapper_that_is_not_the_released_file_refuses_to_run() {
    // No hash beside the wrapper: the box cannot prove which contract it runs.
    let fixture = Fixture::new();
    fs::remove_file(fixture.dir().join("bin/llmux2-prune.sh.sha256")).unwrap();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no released wrapper hash");

    // An installed copy edited after the release wrote its hash.
    let fixture = Fixture::new();
    let installed = fixture.dir().join("bin/llmux2-prune.sh");
    fs::copy(Fixture::script(), &installed).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
    let mut text = fs::read_to_string(&installed).unwrap();
    text.push_str("\n# a local edit the release never shipped\n");
    fs::write(&installed, text).unwrap();
    let output = fixture.run_path(&installed);
    assert_rejected(&fixture, &output, "is not the released file");
}

#[test]
fn a_parked_legs_list_that_is_not_the_released_file_refuses_to_run() {
    // A box that installs the list without its released hash cannot prove
    // which supplies it parked.
    let fixture = Fixture::new();
    fs::remove_file(fixture.dir().join("bin/parked-legs.toml.sha256")).unwrap();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no released parked-legs hash");

    // A local edit of the installed list after the release wrote its hash.
    let fixture = Fixture::new();
    let parked = fixture.dir().join("bin/parked-legs.toml");
    let mut text = fs::read_to_string(&parked).unwrap();
    text.push_str("\n[[parked]]\ndeployment = \"served-leg\"\nmodel = \"served-model\"\ncredential = \"upstream-c\"\nreason = \"no_success_in_seven_days\"\nevidence_date = \"2026-12-28\"\n");
    fs::write(&parked, text).unwrap();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "is not the released file");
}

#[test]
fn a_snapshot_without_a_manifest_stops_before_the_import() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.dir().join("export.json.manifest.json")).unwrap();
    fixture.import_stub();
    fixture.real_deploy();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no readable snapshot manifest");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("observed_at_unix"),
        "the failure must name what the producer has to record: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_legacy_copy_of_the_dump_is_not_a_snapshot() {
    // The box kept the dump's bytes under the default snapshot name and wrote
    // no manifest. Renaming the legacy transient does not make it a snapshot:
    // the run refuses it before it removes the candidate or starts the import.
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fs::rename(dir.join("export.json"), dir.join("export.snapshot.json")).unwrap();
    fs::remove_file(dir.join("export.json.manifest.json")).unwrap();
    fixture.import_stub();
    fixture.real_deploy();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no readable snapshot manifest");
}

#[test]
fn a_stale_snapshot_manifest_stops_before_the_import() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fs::write(
        dir.join("import.env"),
        b"IMPORT_FLAGS=()\nLLMUX_SNAPSHOT_MAX_AGE_SECONDS=10\n",
    )
    .unwrap();
    Fixture::write_manifest_for(
        &dir.join("export.json"),
        unix_now() - 600,
        MODELS,
        DEPLOYMENTS,
        CREDENTIALS,
    );
    fixture.import_stub();
    fixture.real_deploy();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "past the 10s freshness limit");
}

#[test]
fn a_manifest_short_of_the_serving_slot_stops_before_the_import() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    Fixture::write_manifest_for(
        &dir.join("export.json"),
        unix_now(),
        &["other-model"],
        &["other-leg"],
        CREDENTIALS,
    );
    fixture.import_stub();
    fixture.real_deploy();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "disagrees with the serving slot");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("served-model"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_missing_site_patch_declaration_stops_the_run() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.dir().join("site-patch.toml")).unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no site patch at");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("schema_version = 1"),
        "the failure must say what a valid empty declaration looks like: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_untracked_lane_expiry_file_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("lane-expiries.toml"),
        b"[expiries]\n\"leg-a\" = \"2026-12-16T23:59:59Z\"\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked lane expiry file");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("site-patch.toml"),
        "the failure must name the tracked replacement: {error}"
    );
}

#[test]
fn an_untracked_site_patch_script_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("site-patch.py"),
        b"print('local hooks would be dropped by a release install')\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked site postprocessor");
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "the refusal must name the hook in tracked data, not run any step"
    );
}

#[test]
fn an_untracked_input_filter_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("filter-export.py"),
        b"# rewrote a connection key from secrets/\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked input filter");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("bin/export-filter.toml"),
        "the failure must say where the filter's rules live now: {error}"
    );
}

#[test]
fn the_untracked_admin_state_hook_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("apply-runtime-state.sh"),
        b"#!/usr/bin/env bash\n# re-applies credential state through the admin API, skip if absent\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked post-deploy hook");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("disable_credentials") && error.contains("site-patch.toml"),
        "the failure must say how to declare the credential state: {error}"
    );
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "a hook that would touch post-deploy state must not run"
    );
}

#[test]
fn the_untracked_ci2_sync_hook_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("sync-ci2-models.sh"),
        b"#!/usr/bin/env bash\n# podman exec omniroute ... allowed_models\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "omniroute-keysync.service");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("every 15 minutes") && error.contains("stop and disable"),
        "the failure must name the live unit and the order that keeps it alive: {error}"
    );
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "a live 15-minute job's script must never be dropped by a deploy"
    );
}

#[test]
fn an_untracked_hook_with_no_migration_note_still_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("post-deploy.sh"),
        b"#!/usr/bin/env bash\nexit 0\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked helper");
}

#[test]
fn the_released_wrapper_never_executes_a_container_step() {
    // `omniroute` is a live container, so this is not a claim that podman is
    // never called. check_producer asks `podman container exists` and
    // `podman image exists` about what producer.env declares; those are
    // queries. The wrapper never starts, execs into or reads a container.
    let script = fs::read_to_string(Fixture::script()).unwrap();
    for forbidden in [
        "podman exec",
        "podman run",
        "podman start",
        "podman logs",
        "podman rm",
    ] {
        assert!(
            !script.contains(forbidden),
            "the released wrapper must not execute a container step: {forbidden}"
        );
    }
    for query in ["podman container exists", "podman image exists"] {
        assert!(
            script.contains(query),
            "the declaration query must stay a query, not a step: {query}"
        );
    }
}

#[test]
fn the_live_keysync_hook_in_bin_stops_the_run() {
    // The keysync unit runs ~/llmux2/bin/sync-ci2-models.sh, so the scan
    // follows the name into bin/ instead of only reading the top level.
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("bin/sync-ci2-models.sh"),
        b"#!/usr/bin/env bash\n# podman exec omniroute ... allowed_models\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "bin/sync-ci2-models.sh");
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "the live unit's script must be refused before any step"
    );
}

#[test]
fn a_dotfile_helper_at_the_top_stops_the_run() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join(".post-deploy.sh"),
        b"#!/usr/bin/env bash\nexit 0\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked helper");
}

#[test]
fn a_snapshot_another_account_can_read_is_refused() {
    // The dump decrypts `enc:v1:` fields, so the snapshot is a secret file.
    // A copy with group or world read must not be imported.
    let fixture = Fixture::new();
    let snapshot = fixture.dir().join("export.json");
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(&snapshot).unwrap().permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&snapshot, permissions).unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "mode 644");
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "a readable snapshot must be refused before any step runs"
    );
}

#[test]
fn a_failed_check_never_echoes_snapshot_content() {
    // The snapshot's bytes are provider keys. Every failure path names the
    // file, its mode, its age or its coverage; none may print a value inside
    // it, because stderr becomes the journal.
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("export.json"),
        b"{\"credentials\":[{\"key\":\"sk-live-marker-value\"}]}",
    )
    .unwrap();
    set_private(&fixture.dir().join("export.json"));
    fs::remove_file(fixture.dir().join("export.json.manifest.json")).unwrap();
    fixture.import_stub();
    fixture.real_deploy();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no readable snapshot manifest");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !error.contains("sk-live-marker-value"),
        "the refusal must not echo snapshot content: {error}"
    );
}

#[test]
fn an_import_env_that_swallows_a_failure_cannot_pass() {
    // import.env is sourced, so it could redefine fail() or clear `set -e`.
    // It is read in a subshell instead: the wrapper's own failure must still
    // stop the run at the next missing declaration.
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("import.env"),
        b"IMPORT_FLAGS=(--nous-state x)\nfail() { exit 0; }\n",
    )
    .unwrap();
    fs::remove_file(fixture.dir().join("site-patch.toml")).unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "no site patch");
    assert!(
        !fixture.dir().join("deploy.log").exists(),
        "a redefined fail() in import.env must not let a step run"
    );
}

#[test]
fn an_import_env_that_exits_early_is_refused() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("import.env"),
        b"IMPORT_FLAGS=(--nous-state x)\nexit 0\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "did not complete");
}

#[test]
fn a_producer_env_that_swallows_a_failure_cannot_pass() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("producer.env"),
        b"PRODUCER_KEY=\"$HOME/llmux2/missing.key\"\nfail() { exit 0; }\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "producer input PRODUCER_KEY=");
}

#[test]
fn a_missing_producer_input_stops_before_the_import() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fs::write(
        dir.join("producer.env"),
        b"PRODUCER_DB=\"$HOME/llmux2/omniroute.sqlite\"\nPRODUCER_KEY=\"$HOME/llmux2/producer.key\"\n",
    )
    .unwrap();
    fs::write(dir.join("omniroute.sqlite"), b"db").unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "producer input PRODUCER_KEY=");
    assert!(
        !dir.join("deploy.log").exists(),
        "the producer preflight must run before any step: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The retire declaration ships like the parked list: the wrapper proves the
/// installed bytes against the sidecar the install wrote, and hands the path
/// to both readers, the import and the post-patch guard. Without the proof a
/// local edit could widen what a deploy may remove.
#[test]
fn the_retire_declaration_is_proven_and_passed_to_both_readers() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let retire = dir.join("bin/retire-credentials.toml");
    fs::write(&retire, b"schema_version = 1\n").unwrap();
    fs::write(
        dir.join("bin/retire-credentials.toml.sha256"),
        format!("{}\n", sha256(&retire)),
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = format!("--retire-credentials\n{}\n", retire.display());
    let args = fs::read_to_string(dir.join("import.args")).unwrap();
    assert!(
        args.contains(&expected),
        "the import did not receive the declaration: {args}"
    );
    let verify = fs::read_to_string(dir.join("verify.args")).unwrap();
    assert!(
        verify.contains(&expected),
        "the post-patch guard did not receive the declaration: {verify}"
    );
}

/// The release installs the host producer, its drop-in and (site data) the
/// vendored APSW wheel under `bin/`. The untracked-hook scan must let those
/// bytes through: it refuses the five legacy hook names at any depth and every
/// top-level `.py`/`.sh`/`.bash`, and none of the shipped names is either.
#[test]
fn the_shipped_host_producer_is_not_an_untracked_hook() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fs::create_dir_all(dir.join("bin/vendor")).unwrap();
    fs::write(
        dir.join("bin/dump-omniroute.py"),
        b"#!/usr/bin/env python3\n",
    )
    .unwrap();
    fs::write(dir.join("bin/refresh-export-host.conf"), b"[Service]\n").unwrap();
    fs::write(
        dir.join("bin/vendor/apsw-3.51.0.0-cp39-cp39-manylinux_2_28_aarch64.whl"),
        b"site data, not released\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "the release's own producer files must not stop the prune: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fixture.candidate_exists(),
        "the import must run with the host producer installed"
    );
}

/// A copy that is not the released file cannot decide what may leave the
/// catalog, and the run stops before the snapshot is read.
#[test]
fn a_retire_declaration_that_is_not_the_released_file_stops_the_run() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    let retire = dir.join("bin/retire-credentials.toml");
    fs::write(&retire, b"schema_version = 1\n").unwrap();
    fs::write(
        dir.join("bin/retire-credentials.toml.sha256"),
        "0000000000000000000000000000000000000000000000000000000000000000\n",
    )
    .unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "is not the released file");
}

/// A release that clears the completed entry installs no file at all: the
/// declaration is absent, and the run proceeds without it.
#[test]
fn an_absent_retire_declaration_is_no_retirement() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed without a declaration: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!dir.join("bin/retire-credentials.toml").exists());
    let args = fs::read_to_string(dir.join("import.args")).unwrap();
    assert!(
        !args.contains("--retire-credentials"),
        "a missing declaration was passed to the import: {args}"
    );
}

/// The allowance above must not have widened: a `.py` at the site root is the
/// same untracked helper the scan refused before, so it still stops the run.
#[test]
fn a_top_level_python_helper_is_still_refused_beside_the_host_producer() {
    let fixture = Fixture::new();
    let dir = fixture.dir();
    fs::create_dir_all(dir.join("bin/vendor")).unwrap();
    fs::write(
        dir.join("bin/dump-omniroute.py"),
        b"#!/usr/bin/env python3\n",
    )
    .unwrap();
    fs::write(dir.join("post-deploy.py"), b"print('local helper')\n").unwrap();
    fixture.import_stub();
    fixture.deploy_stub();
    let output = fixture.run();
    assert_rejected(&fixture, &output, "untracked helper");
}
