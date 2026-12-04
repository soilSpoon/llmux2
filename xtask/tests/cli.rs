use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const PINNED: &str = r#"{"requiredPlugins":[{"source":"github","repo":"a/b","sha":"467f92cebc17f25735ba1e80bc86f38ccd1cf098"}]}"#;
const BODY: &str = "## Summary\nWorks\n## Verification\nTests\n## Reliability and compatibility\nUnchanged\n## Workflow and learning\nNative\nAuthor-Session: cli-author-01\n";
struct Repo(PathBuf);
impl Repo {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "llmux-xtask-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join(".github")).unwrap();
        fs::write(path.join(".github/coverage-floor"), "90.0\n").unwrap();
        fs::create_dir_all(path.join(".devin")).unwrap();
        fs::write(path.join(".devin/config.json"), PINNED).unwrap();
        let repo = Self(path);
        repo.git(&["init", "-q"]);
        repo.git(&["add", ".github/coverage-floor"]);
        repo.git(&["add", ".devin/config.json"]);
        repo.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ]);
        repo
    }
    fn git(&self, args: &[&str]) {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap()
            .status
            .success());
    }
    fn run(&self, args: &[&str], body: &str, base: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .current_dir(&self.0)
            .env("PR_BODY", body)
            .env("BASE_SHA", base)
            .env("HEAD_SHA", "HEAD")
            .output()
            .unwrap()
    }
}
impl Drop for Repo {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn pr_policy_exit_codes_and_git_errors() {
    let repo = Repo::new();
    let body = BODY;
    let valid = repo.run(&["pr-policy"], body, "HEAD");
    assert!(valid.status.success());
    assert_eq!(
        String::from_utf8(valid.stdout).unwrap(),
        "PR policy satisfied.\n"
    );
    let empty = repo.run(&["pr-policy"], "", "HEAD");
    assert_eq!(empty.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(empty.stdout)
            .unwrap()
            .matches("::error::")
            .count(),
        5
    );
    let two_authors = repo.run(
        &["pr-policy"],
        &format!("{BODY}Author-Session: b\n"),
        "HEAD",
    );
    assert_eq!(two_authors.status.code(), Some(1));
    assert!(String::from_utf8(two_authors.stdout)
        .unwrap()
        .contains("exactly one 'Author-Session: <id>' line"));
    let invalid = repo.run(&["pr-policy"], body, "missing-ref");
    assert_eq!(invalid.status.code(), Some(1));
    assert!(!invalid.stderr.is_empty());
}

#[test]
fn pr_policy_rejects_unpinned_devin_plugin() {
    let repo = Repo::new();
    for (config, expected) in [
        (
            r#"{"requiredPlugins":[{"source":"github","repo":"a/b","sha":"main"}]}"#,
            "not pinned to a 40-character commit SHA",
        ),
        (r#"{"requiredPlugins":[]}"#, "no requiredPlugins entries"),
        ("{bad", "not valid JSON"),
    ] {
        fs::write(repo.0.join(".devin/config.json"), config).unwrap();
        let output = repo.run(&["pr-policy"], BODY, "HEAD");
        assert_eq!(output.status.code(), Some(1), "{config}");
        assert!(
            String::from_utf8(output.stdout).unwrap().contains(expected),
            "{config}"
        );
    }
    fs::write(repo.0.join(".devin/config.json"), PINNED).unwrap();
    assert!(repo.run(&["pr-policy"], BODY, "HEAD").status.success());
}

#[test]
fn coverage_ratchet_base_floor_and_reports() {
    let repo = Repo::new();
    fs::write(
        repo.0.join("coverage.json"),
        r#"{"data":[{"totals":{"lines":{"percent":93.5}}}]}"#,
    )
    .unwrap();
    let valid = repo.run(&["coverage-ratchet", "coverage.json"], "", "HEAD");
    assert!(valid.status.success());
    assert_eq!(String::from_utf8(valid.stdout).unwrap(), "Line coverage 93.50% meets the 90.0% floor.\n::notice::Coverage is 3.50 points above the floor; raise .github/coverage-floor.\n");
    for base in ["", "missing-ref"] {
        assert!(repo
            .run(&["coverage-ratchet", "coverage.json"], "", base)
            .status
            .success());
    }
    fs::write(repo.0.join(".github/coverage-floor"), "89.0").unwrap();
    let lowered = repo.run(&["coverage-ratchet", "coverage.json"], "", "HEAD");
    assert_eq!(lowered.status.code(), Some(1));
    assert!(String::from_utf8(lowered.stdout)
        .unwrap()
        .contains("lowered from 90.0 to 89.0"));
    fs::write(repo.0.join(".github/coverage-floor"), "94.0").unwrap();
    assert_eq!(
        repo.run(&["coverage-ratchet", "coverage.json"], "", "HEAD")
            .status
            .code(),
        Some(1)
    );
    for report in ["", "{}", "{bad json}"] {
        fs::write(repo.0.join("coverage.json"), report).unwrap();
        assert_eq!(
            repo.run(&["coverage-ratchet", "coverage.json"], "", "HEAD")
                .status
                .code(),
            Some(1)
        );
    }
    assert_eq!(
        repo.run(&["coverage-ratchet", "absent.json"], "", "HEAD")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(repo.run(&[], "", "").status.code(), Some(1));
}
