//! prune.sh end-to-end: the EXIT trap must shred the plaintext credential
//! export on every exit path — success, a failed import, or an early bail —
//! and never delete the shared secrets directory.
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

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
        fs::write(dir.join("export.json"), b"{\"credentials\":[]}").unwrap();
        fs::write(dir.join("dead-models.json"), b"[]").unwrap();
        fs::write(dir.join("site.toml"), b"{}").unwrap();
        fs::write(dir.join("import.env"), b"IMPORT_FLAGS=()\n").unwrap();
        fs::write(
            dir.join("active.json"),
            b"{\"slot\":\"a\",\"listen\":\"127.0.0.1:8090\"}",
        )
        .unwrap();
        fs::write(dir.join("llmux-a.toml"), b"[server]\n").unwrap();
        Self { home }
    }

    fn stub(&self, name: &str, script: &str) {
        let path = self.home.join("llmux2/bin").join(name);
        fs::write(&path, format!("#!/usr/bin/env bash\n{script}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    /// A deploy stub that logs every invocation, so a test can see whether
    /// the hold step ran before the swap and what inputs prune gave it.
    fn deploy_stub(&self) {
        self.stub(
            "llmux2-deploy",
            r#"printf '%s\n' "$*" >> "$HOME/llmux2/deploy.log"
exit 0
"#,
        );
    }

    fn run(&self) -> Output {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("prune.sh");
        Command::new("bash")
            .arg(script)
            .env("HOME", &self.home)
            .env_remove("LLMUX_IMPORT_SNAPSHOT")
            .output()
            .unwrap()
    }

    fn export_exists(&self) -> bool {
        self.home.join("llmux2/export.json").exists()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn prune_regenerates_twice_from_a_retained_snapshot_without_a_live_export() {
    let fixture = Fixture::new();
    let dir = fixture.home.join("llmux2");
    let snapshot = dir.join("export.snapshot.json");
    let contents = b"{\"credentials\":[]}";
    fs::rename(dir.join("export.json"), &snapshot).unwrap();
    fixture.stub(
        "llmux-import",
        "test -s \"${LLMUX_IMPORT_SNAPSHOT:-}\" || exit 1\ntouch \"$HOME/llmux2/llmux-next.toml\"\n",
    );
    fixture.deploy_stub();
    fixture.stub("sync-ci2-models.sh", "touch \"$HOME/llmux2/keysync-ran\"\n");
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
    assert_eq!(lines.len(), 4, "each run holds before it deploys: {log}");
    for (hold, deploy) in [(0, 1), (2, 3)] {
        assert!(
            lines[hold].starts_with("hold-drift --config ")
                && lines[hold].contains("--observed-at "),
            "run did not hold the billing drift first: {log}"
        );
        assert!(
            lines[deploy].starts_with("deploy --binary "),
            "run did not deploy after the hold: {log}"
        );
    }
    // The hold can only bind the drift to the served slot if prune hands it
    // every input the importer consumed; a missing flag fails the real step.
    for (hold, _) in [(0, 1), (2, 3)] {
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
            let line = format!("{} ", lines[hold]);
            assert!(
                line.contains(&format!(" {flag} {}", path.display())),
                "hold step did not receive {flag}: {log}"
            );
        }
    }
    assert!(!dir.join("keysync-ran").exists());
}

#[test]
fn prune_rejects_a_snapshot_that_uses_the_legacy_export_file() {
    for snapshot_name in ["archive.json", "export.snapshot.json", "export.json"] {
        let fixture = Fixture::new();
        let dir = fixture.home.join("llmux2");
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
        fixture.stub("llmux-import", "touch \"$HOME/llmux2/llmux-next.toml\"\n");
        fixture.deploy_stub();

        let output = fixture.run();
        assert!(
            !output.status.success(),
            "prune accepted a snapshot using the reserved legacy export: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("export.json is reserved"));
        assert!(!dir.join("llmux-next.toml").exists(), "import must not run");
        assert_eq!(
            fs::read(dir.join("export.json")).ok().as_deref(),
            Some(b"{\"credentials\":[]}".as_slice()),
            "prune removed or damaged export.json while rejecting the snapshot"
        );
        assert_eq!(fs::read(snapshot).unwrap(), b"{\"credentials\":[]}");
    }
}

#[test]
fn the_export_is_shredded_when_import_env_fails() {
    let fixture = Fixture::new();
    fs::write(
        fixture.home.join("llmux2/import.env"),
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
        let dir = fixture.home.join("llmux2");
        let snapshot = dir.join(snapshot_name);
        fs::write(&snapshot, b"{\"credentials\":[]}").unwrap();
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
    let dir = fixture.home.join("llmux2");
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
    fixture.stub("llmux-server", "true\n");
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
    fixture.stub(
        "llmux-import",
        "touch \"$HOME/llmux2/llmux-next.toml\"\nexit 0\n",
    );
    fixture.deploy_stub();
    fixture.stub("llmux-server", "true\n");
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.export_exists(), "export.json survived a clean run");
    assert!(
        fixture.home.join("llmux2/secrets").exists(),
        "the shared secrets directory was removed"
    );
}

#[test]
fn the_import_receives_the_recorded_active_slot_config_as_trusted_input() {
    let fixture = Fixture::new();
    fs::write(
        fixture.home.join("llmux2/active.json"),
        b"{\"slot\":\"a\",\"listen\":\"127.0.0.1:8090\"}",
    )
    .unwrap();
    fs::write(fixture.home.join("llmux2/llmux-a.toml"), b"[server]\n").unwrap();
    fixture.stub(
        "llmux-import",
        "printf '%s\n' \"$@\" > \"$HOME/llmux2/import.args\"\ntouch \"$HOME/llmux2/llmux-next.toml\"\n",
    );
    fixture.deploy_stub();
    fixture.stub("llmux-server", "true\n");
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(fixture.home.join("llmux2/import.args")).unwrap();
    let trusted = fixture.home.join("llmux2/llmux-a.toml");
    assert!(
        args.contains(&format!("--trusted-config\n{}\n", trusted.display())),
        "active config was not passed as trusted input: {args}"
    );
}

#[test]
fn prune_never_deploys_when_the_hold_step_fails() {
    let fixture = Fixture::new();
    let dir = fixture.home.join("llmux2");
    fixture.stub("llmux-import", "touch \"$HOME/llmux2/llmux-next.toml\"\n");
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
        "hold-drift\n",
        "the swap ran after the hold step failed"
    );
}

#[test]
fn the_export_is_shredded_on_the_early_bails() {
    // No site overlay -> the run bails before importing.
    let fixture = Fixture::new();
    fs::remove_file(fixture.home.join("llmux2/site.toml")).unwrap();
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
    let dir = fixture.home.join("llmux2");
    // The site reads its catalog from a file it passes to the importer as
    // `--input`; the environment default is a different, older file, so a
    // hold that recorded the default would bind the drift to the wrong bytes.
    let named = dir.join("site-snapshot.json");
    fs::write(&named, b"{\"credentials\":[]}").unwrap();
    fs::write(dir.join("export.snapshot.json"), b"{\"credentials\":[]}").unwrap();
    fs::write(
        dir.join("import.env"),
        b"IMPORT_FLAGS=(--input \"$HOME/llmux2/site-snapshot.json\")\n",
    )
    .unwrap();
    fixture.stub(
        "llmux-import",
        "printf '%s\n' \"$@\" > \"$HOME/llmux2/import.args\"\ntouch \"$HOME/llmux2/llmux-next.toml\"\n",
    );
    fixture.deploy_stub();
    fixture.stub("llmux-server", "true\n");
    let output = fixture.run();
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The importer read the named file, so the hold must record the same one.
    let args = fs::read_to_string(dir.join("import.args")).unwrap();
    assert!(
        args.contains(&format!("--input\n{}\n", named.display())),
        "the importer did not read the named snapshot: {args}"
    );
    let log = fs::read_to_string(dir.join("deploy.log")).unwrap();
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
