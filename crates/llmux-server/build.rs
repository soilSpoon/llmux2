//! Embed the commit this binary was built from as `LLMUX_BUILD_SHA`.
//!
//! An explicit `LLMUX_BUILD_SHA` wins (source tarballs have no `.git`);
//! otherwise `git rev-parse HEAD`; otherwise `unknown`. Only files that
//! exist are watched: a missing `rerun-if-changed` path makes Cargo rerun
//! the script on every build. No dirty flag, so editing the working tree
//! does not rebuild the crate.

use std::{path::Path, process::Command};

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
        if Path::new(&path).is_file() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=LLMUX_BUILD_SHA");
    let explicit = std::env::var("LLMUX_BUILD_SHA")
        .ok()
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty());
    let sha = match explicit {
        Some(sha) => sha,
        None => {
            let head = git(&["rev-parse", "HEAD"]);
            if head.is_some() {
                // HEAD moves when a branch is switched; the branch ref (loose
                // or packed) moves on every commit to the checked-out branch.
                watch("HEAD");
                if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
                    watch(&branch);
                    watch("packed-refs");
                }
            }
            head.unwrap_or_else(|| "unknown".into())
        }
    };
    println!("cargo:rustc-env=LLMUX_BUILD_SHA={sha}");
}
