//! The tracked snapshot producer: the dump and the drop-in that publishes it.
//!
//! The box's prune drop-in ran `dump-omniroute.js` inside the OmniRoute
//! container and published the result `0600`. The dump is the box's, copied
//! byte for byte (the work order keeps it under `originals/`); the tracked
//! drop-in is that dump step followed by the tracked `export-filter` and
//! `snapshot-record` stages, so it is not the box's old file. The hashes
//! below are their reviewed identity: a release ships these bytes beside the
//! tools, and nothing starts the drop-in until a site installs it on its own
//! prune unit.
//!
//! The drop-in's arguments are executed here, not only matched as strings.
//! `snapshot-record` takes the slot config the gateway loads; passing the
//! `active.json` pointer made the box's first real run stop after the filter,
//! so the test writes the same fixture files and runs the same bash line the
//! unit runs, then requires the manifest beside the snapshot.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const DUMP_SHA256: &str = "76efc7f42503a3bc4276433f231288a30de38287eba095450f4fc837f9217f3f";
const DROP_IN_SHA256: &str = "854ad2d9e58e108a657aa74a5e86c2ff1030e4089f2d1b69b70d8f313af80242";
const HOST_DUMP_SHA256: &str = "2b29defdc6a9e57fd678aad71b51eb742d46ef1ddf8f6765438c8060055ab793";
const HOST_DROP_IN_SHA256: &str =
    "8bf6219cf112fe970b5fb2a73065e2fc4d7b92c86b4a76baf595edb927f9a2b6";
const HOST_DROP_IN: &str = include_str!("../producer/refresh-export-host.conf");
const HOST_DUMP: &str = "/usr/bin/sudo -n /usr/local/libexec/llmux2-dump-omniroute > \"$raw\"";
const HOST_PRODUCER_PATH: &str = "/usr/local/libexec/llmux2-dump-omniroute";
const DROP_IN: &str = include_str!("../producer/refresh-export.conf");
const CANDIDATE: &str = include_str!("fixtures/export-filter-candidate.json");
const EXPECTED: &str = include_str!("fixtures/export-filter-expected.json");
const RULES: &str = include_str!("../export-filter.toml");
const BOX_SECRET: &str = "/home/opc/llmux2/secrets/upstream-b81dac90-8af2-4bfd-8fc9-94c15b6cd3c6";
const DAHL_SECRET: &str = "approved-dahl-key-from-the-site-secret-file\n";
const BOX_ROOT: &str = "root=/home/opc/llmux2";
const BOX_DUMP: &str = "/usr/bin/sudo -n /usr/bin/podman exec -i omniroute node - < \"$root/dump-omniroute.js\" > \"$raw\"";
const ACTIVE: &str = r#"[server]
listen = "127.0.0.1:8090"

[[models]]
name = "served-model"
[[models.deployments]]
id = "served-leg"
provider = "openai_responses"
upstream_model = "gpt-5-mini"
billing = "free"
"#;

fn path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("producer")
        .join(name)
}

fn sha256(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(fs::read(path).expect("read the tracked producer file"));
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One step of the unit parser: a backslash makes the next character literal,
/// so `\"` reaches the shell as `"`. The box's failed read proved this happens
/// inside the unit's own single quotes as well, which is why a pattern written
/// with escaped quotes arrived without them.
fn unit_unescape(argument: &str) -> String {
    let mut out = String::with_capacity(argument.len());
    let mut chars = argument.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(
                chars
                    .next()
                    .expect("a unit escape must name the character it escapes"),
            );
        } else {
            out.push(c);
        }
    }
    out
}

/// The box paths in the drop-in's `ExecStartPre` replaced with a temporary
/// site and the container dump replaced with a copy of the fixture dump. The
/// slot read, both stages and their arguments stay the unit's own bytes.
fn script(root: &Path) -> String {
    let line = DROP_IN
        .lines()
        .find(|line| line.starts_with("ExecStartPre="))
        .expect("the drop-in must carry one ExecStartPre");
    let body = &line["ExecStartPre=".len()..];
    let open = body.find('\'').expect("the ExecStartPre command is quoted");
    let close = body
        .rfind('\'')
        .expect("the ExecStartPre command is quoted");
    let inner = &body[open + 1..close];
    assert!(
        !inner.contains('\''),
        "the payload cannot carry a single quote inside the unit's single-quoted command: {inner}"
    );
    // systemd unescapes the argument first, then turns `$$` into one literal
    // `$` before the shell sees the line. Skipping the unescape is what let
    // the previous test stay green while the box read no slot.
    let payload = unit_unescape(inner).replace("$$", "$");
    assert!(
        !payload.contains("$$"),
        "the unit's dollar escaping must be pairs: {payload}"
    );
    assert_eq!(
        payload.matches(BOX_ROOT).count(),
        1,
        "the drop-in must name the box site root once: {payload}"
    );
    assert_eq!(
        payload.matches(BOX_DUMP).count(),
        1,
        "the drop-in must run the container dump once: {payload}"
    );
    let script = payload
        .replace(BOX_ROOT, &format!("root={}", root.display()))
        .replace(BOX_DUMP, "/bin/cp -- \"$DUMP_FIXTURE\" \"$raw\"");
    // The unit's absolute `mv` is the box's; a test host may keep it in /bin.
    let mv = if Path::new("/usr/bin/mv").exists() {
        "/usr/bin/mv"
    } else {
        "/bin/mv"
    };
    let script = script.replace("/usr/bin/mv", mv);
    assert_eq!(
        script.matches("snapshot-record --export \"$root/export.snapshot.json\" --active \"$active\" --source omniroute-sqlite-dump").count(),
        1,
        "the drop-in must record the manifest from the slot config it resolved: {script}"
    );
    assert!(
        !script.contains("--active \"$root/active.json\""),
        "the pointer JSON is not the slot config the gateway loads: {script}"
    );
    script
}

/// The host drop-in's own bytes: the slot read, the host dump, the tracked
/// filter and the manifest record. The dump is replaced with a copy of the
/// fixture, so the test proves the wiring and the source name, not python.
fn host_script(root: &Path) -> String {
    host_script_with(root, "/bin/cp -- \"$DUMP_FIXTURE\" \"$raw\"")
}

/// The same line with the host dump replaced by whatever the test needs the
/// producer step to do, so a failing producer can be proven to stop the step.
fn host_script_with(root: &Path, dump: &str) -> String {
    let line = HOST_DROP_IN
        .lines()
        .find(|line| line.starts_with("ExecStartPre="))
        .expect("the host drop-in must carry one ExecStartPre");
    let body = &line["ExecStartPre=".len()..];
    let open = body.find('\'').expect("the ExecStartPre command is quoted");
    let close = body
        .rfind('\'')
        .expect("the ExecStartPre command is quoted");
    let inner = &body[open + 1..close];
    assert!(
        !inner.contains('\''),
        "the payload cannot carry a single quote inside the unit's single-quoted command: {inner}"
    );
    let payload = unit_unescape(inner).replace("$$", "$");
    assert!(
        !payload.contains("$$"),
        "the unit's dollar escaping must be pairs: {payload}"
    );
    assert_eq!(
        payload.matches(BOX_ROOT).count(),
        1,
        "the host drop-in must name the box site root once: {payload}"
    );
    assert_eq!(
        payload.matches(HOST_DUMP).count(),
        1,
        "the host drop-in must run the host dump once: {payload}"
    );
    assert!(
        !payload.contains("podman"),
        "the host drop-in must not ask the container: {payload}"
    );
    let script = payload
        .replace(BOX_ROOT, &format!("root={}", root.display()))
        .replace(HOST_DUMP, dump);
    // The unit's absolute `mv` is the box's; a test host may keep it in /bin.
    let mv = if Path::new("/usr/bin/mv").exists() {
        "/usr/bin/mv"
    } else {
        "/bin/mv"
    };
    let script = script.replace("/usr/bin/mv", mv);
    assert_eq!(
        script.matches("snapshot-record --export \"$root/export.snapshot.json\" --active \"$active\" --source host-sqlite-dump").count(),
        1,
        "the host drop-in must record the host producer's source: {script}"
    );
    script
}

struct Fixture {
    root: PathBuf,
    dump: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "llmux2-ops-producer-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("secrets")).unwrap();
        let tool = root.join("bin/llmux2-deploy");
        fs::copy(env!("CARGO_BIN_EXE_llmux2-deploy"), &tool).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let secret = root.join("secrets/dahl");
        fs::write(&secret, DAHL_SECRET).unwrap();
        let rules = RULES.replace(BOX_SECRET, secret.to_str().unwrap());
        assert!(
            rules.contains(secret.to_str().unwrap()),
            "the tracked rules must name the box's secret path"
        );
        fs::write(root.join("bin/export-filter.toml"), rules).unwrap();
        let dump = root.join("dump.json");
        fs::write(&dump, CANDIDATE).unwrap();
        fs::write(
            root.join("active.json"),
            r#"{"slot": "a", "listen": "127.0.0.1:8090"}"#,
        )
        .unwrap();
        fs::write(root.join("llmux-a.toml"), ACTIVE).unwrap();
        Self { root, dump }
    }

    fn run_script(&self, body: &str) -> std::process::Output {
        Command::new("/bin/bash")
            .arg("-c")
            .arg(body)
            .env("LLMUX2_OPS_ROOT", &self.root)
            .env("HOME", &self.root)
            .env("DUMP_FIXTURE", &self.dump)
            .output()
            .unwrap()
    }

    fn run(&self) -> std::process::Output {
        self.run_script(&script(&self.root))
    }

    fn snapshot(&self) -> PathBuf {
        self.root.join("export.snapshot.json")
    }

    fn manifest(&self) -> PathBuf {
        self.root.join("export.snapshot.json.manifest.json")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn the_tracked_dump_is_the_reviewed_producer() {
    assert_eq!(sha256(&path("dump-omniroute.js")), DUMP_SHA256);
}

#[test]
fn the_tracked_drop_in_publishes_the_snapshot_private() {
    let drop_in = path("refresh-export.conf");
    assert_eq!(sha256(&drop_in), DROP_IN_SHA256);
    let text = fs::read_to_string(&drop_in).unwrap();
    assert!(
        !text.contains("\\\""),
        "systemd unescapes a backslash and the next character before the shell sees the line, so the drop-in must not depend on escaped quotes: {text}"
    );
    assert!(
        text.contains("umask 077"),
        "the drop-in must publish the snapshot as a private file: {text}"
    );
    let dump = text
        .find("dump-omniroute.js")
        .expect("the drop-in must run the tracked dump");
    let filter = text
        .find("export-filter")
        .expect("the drop-in must run the tracked filter");
    let record = text
        .find("snapshot-record")
        .expect("the drop-in must record the manifest");
    assert!(
        dump < filter && filter < record,
        "the drop-in must run dump, then filter, then manifest record: {text}"
    );
    assert!(
        text.contains("export.snapshot.json"),
        "the drop-in must publish the snapshot prune reads: {text}"
    );
    assert!(
        !text.contains("/export.json"),
        "the drop-in must not retain a raw dump under the reserved name: {text}"
    );
}

#[test]
fn the_drop_in_records_the_manifest_from_the_active_slot() {
    let fixture = Fixture::new();
    let output = fixture.run();
    assert!(
        output.status.success(),
        "the drop-in failed: stdout {} stderr {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot = fixture.snapshot();
    let manifest = fixture.manifest();
    assert!(snapshot.is_file(), "no snapshot beside the fixture");
    assert!(manifest.is_file(), "no manifest beside the snapshot");
    assert_eq!(
        fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777,
        0o600,
        "the snapshot holds decrypted keys and must stay private"
    );
    let observed: Value = serde_json::from_str(&fs::read_to_string(&snapshot).unwrap()).unwrap();
    let expected: Value = serde_json::from_str(EXPECTED).unwrap();
    assert_eq!(
        observed, expected,
        "the filtered snapshot must be the tracked filter's output"
    );
    let manifest: Value = serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    assert_eq!(manifest["source"], "omniroute-sqlite-dump");
    assert_eq!(manifest["models"], serde_json::json!(["served-model"]));
    assert_eq!(manifest["deployments"], serde_json::json!(["served-leg"]));
    let leftovers: Vec<String> = fs::read_dir(&fixture.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".export"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the drop-in left temporary files behind: {leftovers:?}"
    );
    assert!(
        !fixture.root.join("export.json").exists(),
        "the drop-in must not retain a raw dump under the reserved name"
    );
}

#[test]
fn the_drop_in_refuses_before_the_dump_when_the_slot_is_unreadable() {
    let fixture = Fixture::new();
    // No fixture dump at this path: if the dump ran first, its error would
    // replace the slot message, so the message also proves the early exit.
    let missing_dump = fixture.root.join("dump-not-provided.json");
    let missing_dump_script = script(&fixture.root);
    fs::write(
        fixture.root.join("active.json"),
        r#"{"listen": "127.0.0.1:8090"}"#,
    )
    .unwrap();
    let no_slot = Command::new("/bin/bash")
        .arg("-c")
        .arg(&missing_dump_script)
        .env("LLMUX2_OPS_ROOT", &fixture.root)
        .env("HOME", &fixture.root)
        .env("DUMP_FIXTURE", &missing_dump)
        .output()
        .unwrap();
    assert!(
        !no_slot.status.success(),
        "an active.json without a slot must stop the step"
    );
    let stderr = String::from_utf8_lossy(&no_slot.stderr);
    assert!(
        stderr.contains("no deployed slot in"),
        "the failure must name the missing slot: {stderr}"
    );
    assert!(
        !stderr.contains("dump-not-provided"),
        "the slot must be resolved before the dump runs: {stderr}"
    );
    assert!(
        !fixture.snapshot().exists(),
        "a refused step must publish nothing"
    );

    fs::write(
        fixture.root.join("active.json"),
        r#"{"slot": "b", "listen": "127.0.0.1:8090"}"#,
    )
    .unwrap();
    let no_config = Command::new("/bin/bash")
        .arg("-c")
        .arg(&missing_dump_script)
        .env("LLMUX2_OPS_ROOT", &fixture.root)
        .env("HOME", &fixture.root)
        .env("DUMP_FIXTURE", &missing_dump)
        .output()
        .unwrap();
    assert!(
        !no_config.status.success(),
        "a slot without its config must stop the step"
    );
    let stderr = String::from_utf8_lossy(&no_config.stderr);
    assert!(
        stderr.contains("no active slot config at"),
        "the failure must name the missing slot config: {stderr}"
    );
    assert!(
        !stderr.contains("dump-not-provided"),
        "the slot config must be checked before the dump runs: {stderr}"
    );
    assert!(
        !fixture.snapshot().exists(),
        "a refused step must publish nothing"
    );
}

#[test]
fn the_host_dump_is_the_reviewed_producer() {
    assert_eq!(sha256(&path("dump-omniroute.py")), HOST_DUMP_SHA256);
}

#[test]
fn the_host_drop_in_replaces_the_container_step_with_the_host_dump() {
    let drop_in = path("refresh-export-host.conf");
    assert_eq!(sha256(&drop_in), HOST_DROP_IN_SHA256);
    let text = fs::read_to_string(&drop_in).unwrap();
    assert!(
        !text.contains("\\\""),
        "systemd unescapes a backslash before the shell sees the line: {text}"
    );
    assert!(
        text.contains("umask 077"),
        "the host drop-in must publish the snapshot as a private file: {text}"
    );
    assert!(
        !text.contains("podman"),
        "the host drop-in must not ask the container: {text}"
    );
    assert!(
        text.contains(HOST_PRODUCER_PATH),
        "the host drop-in must run the root-owned producer wrapper: {text}"
    );
    // The boundary: the drop-in is installed by the deploy account and runs
    // under sudo, so every name it hands to root must be a fixed root-owned path
    // with no caller-controlled environment and no deploy-account-writable
    // directory. `/usr/bin/env` plus `PYTHONPATH="$root/vendor"` let opc write
    // code that root then loads.
    assert!(
        !text.contains("/usr/bin/env"),
        "the drop-in must not hand root an environment through /usr/bin/env: {text}"
    );
    for forbidden in [
        "PYTHONPATH",
        "vendor",
        "$root/bin/dump-omniroute.py",
        "python3",
        "OMNIROUTE_DATA_DIR",
        "PRODUCER_",
    ] {
        assert!(
            !text.contains(forbidden),
            "the deploy-account-owned drop-in must not name {forbidden} for root: {text}"
        );
    }
    assert!(
        text.contains("set -euo pipefail"),
        "the drop-in must fail on any non-zero step: {text}"
    );
    let dump = text
        .find(HOST_PRODUCER_PATH)
        .expect("the host drop-in must run the host dump");
    let filter = text
        .find("export-filter")
        .expect("the host drop-in must run the tracked filter");
    let record = text
        .find("snapshot-record")
        .expect("the host drop-in must record the manifest");
    assert!(
        dump < filter && filter < record,
        "the host drop-in must run dump, then filter, then manifest record: {text}"
    );
    assert!(
        text.contains("--source host-sqlite-dump"),
        "the host drop-in must name the host producer as its source: {text}"
    );
    assert!(
        !text.contains("/export.json"),
        "the host drop-in must not retain a raw dump under the reserved name: {text}"
    );
}

#[test]
fn the_host_drop_in_publishes_the_snapshot_from_the_host_dump() {
    let fixture = Fixture::new();
    let output = fixture.run_script(&host_script(&fixture.root));
    assert!(
        output.status.success(),
        "the host drop-in failed: stdout {} stderr {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot = fixture.snapshot();
    let manifest = fixture.manifest();
    assert!(snapshot.is_file(), "no snapshot beside the fixture");
    assert!(manifest.is_file(), "no manifest beside the snapshot");
    assert_eq!(
        fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777,
        0o600,
        "the snapshot holds decrypted keys and must stay private"
    );
    let observed: Value = serde_json::from_str(&fs::read_to_string(&snapshot).unwrap()).unwrap();
    let expected: Value = serde_json::from_str(EXPECTED).unwrap();
    assert_eq!(
        observed, expected,
        "the filtered snapshot must be the tracked filter's output"
    );
    let manifest: Value = serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    assert_eq!(
        manifest["source"], "host-sqlite-dump",
        "the host drop-in must not claim the container producer"
    );
    assert_eq!(manifest["models"], serde_json::json!(["served-model"]));
    assert_eq!(manifest["deployments"], serde_json::json!(["served-leg"]));
    let leftovers: Vec<String> = fs::read_dir(&fixture.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".export"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the host drop-in left temporary files behind: {leftovers:?}"
    );
    assert!(
        !fixture.root.join("export.json").exists(),
        "the host drop-in must not retain a raw dump under the reserved name"
    );
}
#[test]
fn the_host_drop_in_publishes_nothing_when_the_dump_fails() {
    let fixture = Fixture::new();
    // A producer that exits non-zero after writing partial JSON: the drop-in
    // must keep the failed bytes out of the snapshot path, and must not leave
    // either temporary behind. The producer is a child of the step, not the step
    // itself: `exit 7` in the outer shell would end the script whatever it does
    // with `set -e`, so the failure is a subshell that exits non-zero.
    let failing = host_script_with(
        &fixture.root,
        "(printf '{\"partial\":1}' > \"$raw\"; exit 7)",
    );
    let output = fixture.run_script(&failing);
    assert!(
        !output.status.success(),
        "a failing dump must stop the step: stdout {} stderr {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !fixture.snapshot().exists(),
        "a failed dump published a snapshot"
    );
    assert!(
        !fixture.manifest().exists(),
        "a failed dump recorded a manifest"
    );
    let leftovers: Vec<String> = fs::read_dir(&fixture.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".export"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a failed dump left temporary files behind: {leftovers:?}"
    );
}

#[test]
fn the_steps_set_e_is_what_keeps_a_failed_producer_from_publishing() {
    // The companion of the test above: the same failing producer, run with the
    // step's `set -e` removed. The publish line is then reached with the
    // producer's leftovers, so the refusal above rests on `set -e` and nothing
    // else. A drop-in that loses it publishes on every failure.
    let fixture = Fixture::new();
    let failing = host_script_with(
        &fixture.root,
        "(printf '{\"partial\":1}' > \"$raw\"; exit 7)",
    );
    let mutated = failing.replace("set -euo pipefail", "set -uo pipefail");
    assert_ne!(
        mutated, failing,
        "the mutation must remove the step's errexit"
    );
    let _ = fixture.run_script(&mutated);
    assert!(
        fixture.snapshot().exists(),
        "without `set -e` a failed producer must reach the publish, or the test above proves nothing"
    );
    // The leftovers are published *and* recorded here: the tracked filter reads a
    // partial object as empty tables, so neither stage objects to it. What the
    // steps before them must do is never start them, and that is `set -e`.
    assert!(
        fixture.manifest().exists(),
        "the mutated step must reach the manifest record, or the publish above came from elsewhere"
    );
    let published = fs::read_to_string(fixture.snapshot()).unwrap();
    assert_ne!(
        published,
        EXPECTED,
        "the published snapshot must be the failed producer's leftovers, not a good dump"
    );
}
