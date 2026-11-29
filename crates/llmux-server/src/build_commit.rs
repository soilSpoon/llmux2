// Pure rules shared by `build.rs` (via `include!`) and the crate's unit
// tests, so the build script's decisions are tested without a nested build.

/// Parse an explicit `LLMUX_BUILD_SHA`. Blank means "not set". Anything else
/// must be a short token of `[0-9A-Za-z._+-]`: the value becomes an HTTP
/// header on `/healthz`, and an invalid header byte there would turn every
/// health check into a 500 and get a healthy gateway restarted.
pub fn explicit_commit(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let valid = value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if valid {
        Ok(Some(value.to_string()))
    } else {
        Err(format!(
            "LLMUX_BUILD_SHA must be at most 64 characters of [0-9A-Za-z._+-], got {value:?}"
        ))
    }
}

/// Read `LLMUX_BUILD_SHA` as the build script receives it: unset, or raw
/// bytes from the environment. A value that is not UTF-8 is an explicit,
/// invalid override and fails the build; it never reads as "not set".
pub fn explicit_commit_env(raw: Option<&std::ffi::OsStr>) -> Result<Option<String>, String> {
    match raw.map(|value| value.to_str().ok_or(value)) {
        None => Ok(None),
        Some(Ok(value)) => explicit_commit(Some(value)),
        Some(Err(value)) => Err(format!(
            "LLMUX_BUILD_SHA must be UTF-8 (at most 64 characters of [0-9A-Za-z._+-]), got {value:?}"
        )),
    }
}

/// The path Cargo should watch for a git ref: the ref file itself, or, when
/// the ref is only packed, the nearest existing ancestor directory, whose
/// contents change when the next commit writes the loose ref. `None` when
/// nothing exists, because a missing watched path reruns the script on
/// every build.
pub fn watch_target(path: &std::path::Path) -> Option<std::path::PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    path.ancestors()
        .skip(1)
        .find(|dir| !dir.as_os_str().is_empty() && dir.is_dir())
        .map(std::path::Path::to_path_buf)
}
