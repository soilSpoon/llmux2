//! Embed the commit this binary was built from as `LLMUX_BUILD_SHA`, and
//! where it came from (`git`, `env` or `unknown`) as `LLMUX_BUILD_SHA_SOURCE`.
//!
//! An explicit `LLMUX_BUILD_SHA` wins (source tarballs have no `.git`) and
//! must be a header-safe token; otherwise `git rev-parse HEAD`; otherwise
//! `unknown`. Only paths that exist are watched: a missing
//! `rerun-if-changed` path makes Cargo rerun the script on every build. No
//! dirty flag, so editing the working tree does not rebuild the crate.

use std::{path::Path, process::Command};

include!("src/build_commit.rs");

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn watch(git_path: &str) {
    if let Some(path) = git(&["rev-parse", "--git-path", git_path]) {
        if let Some(target) = watch_target(Path::new(&path)) {
            println!("cargo:rerun-if-changed={}", target.display());
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=LLMUX_BUILD_SHA");
    let explicit = explicit_commit_env(std::env::var_os("LLMUX_BUILD_SHA").as_deref())
        .unwrap_or_else(|error| panic!("{error}"));
    let (sha, source) = match explicit {
        Some(sha) => (sha, "env"),
        None => match git(&["rev-parse", "HEAD"]) {
            Some(head) => {
                // HEAD moves when a branch is switched; the branch ref moves
                // on every commit. A packed-only ref is watched through its
                // nearest existing directory, which the next commit's loose
                // ref lands in.
                watch("HEAD");
                if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
                    watch(&branch);
                    watch("packed-refs");
                }
                (head, "git")
            }
            None => ("unknown".into(), "unknown"),
        },
    };
    println!("cargo:rustc-env=LLMUX_BUILD_SHA={sha}");
    println!("cargo:rustc-env=LLMUX_BUILD_SHA_SOURCE={source}");
}
