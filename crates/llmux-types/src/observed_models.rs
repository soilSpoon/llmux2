//! The upstream model name each discovered free leg's own answers report.
//!
//! A leg the free-catalog overlay registers carries the catalog's `free_alias`
//! as its `upstream_model`, but the provider answers under a name of its own
//! choosing (an aggregator may serve `deepseek-v4-1-flash-261214` behind the
//! alias `deepseek/deepseek-v4.1-flash-1214-free`). The discovery overlay
//! cannot know that name: no catalog publishes it, and a probe would be a
//! real call. It is evidence only after the leg's first successful answer,
//! which is why the gateway pins it then and treats a later change as the
//! drift the alias-vs-answer rule is for.
//!
//! The pin outlives the process so a restart does not silently adopt a name
//! the file already rejected: it lives in a file beside the leg state file,
//! never in it. A `[[leg]]` row with `state = "active"` means "no park" to a
//! reader (`install_file_parks` clears the file park of every row it names),
//! so writing one to remember a name would clear a park a reviewer has not
//! released yet. A separate file keeps the leg state file's meaning intact,
//! and a build that does not know it simply never reads it.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// The file beside the leg state file at `leg_state` that remembers the
/// names: `llmux-leg-state.toml` → `llmux-leg-state.observed-models.toml`.
pub fn path_for(leg_state: &Path) -> PathBuf {
    leg_state.with_extension("observed-models.toml")
}

/// The file's shape. An array of tables, not a map: a leg id may contain
/// dots, which a table key would read as nesting.
#[derive(Default, Deserialize, Serialize)]
struct File {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    leg: Vec<Row>,
}

/// One leg's remembered name.
#[derive(Deserialize, Serialize)]
struct Row {
    id: String,
    model: String,
}

fn load(path: &Path) -> io::Result<File> {
    let text = fs::read_to_string(path)?;
    toml::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Every name the file at `path` remembers, by deployment id. A missing
/// file remembers nothing; so does one that does not parse, with one
/// warning line, because the next successful answer pins its leg again.
/// Unknown keys are ignored so a newer file still reads here.
pub fn read(path: &Path) -> BTreeMap<String, String> {
    match load(path) {
        Ok(file) => file
            .leg
            .into_iter()
            .map(|row| (row.id, row.model))
            .collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(err) => {
            eprintln!(
                "llmux: {} is unreadable ({err}); a discovered leg pins its name again",
                path.display()
            );
            BTreeMap::new()
        }
    }
}

/// Remember `model` as the name the leg `id` reported, and answer with the
/// name the file now holds for it. The first name sticks: a file that
/// already names another model for `id` keeps that one, so a second gateway
/// on the same file cannot re-pin a leg the first one already judged, and
/// an answer that merely repeats the remembered name writes nothing.
///
/// Written under the writers' lock the leg state file uses (`<path>.lock`,
/// bounded wait) and atomically. A file that does not parse is an error,
/// never overwritten: forgetting a pin would let a changed name through.
pub fn remember(path: &Path, id: &str, model: &str) -> io::Result<String> {
    // The lock lives as long as this binding, through the write.
    let _lock = crate::leg_state::park_lock(path)?;
    let mut file = match load(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => File::default(),
        Err(err) => return Err(err),
    };
    if let Some(row) = file.leg.iter().find(|row| row.id == id) {
        return Ok(row.model.clone());
    }
    file.leg.push(Row {
        id: id.to_owned(),
        model: model.to_owned(),
    });
    let text =
        toml::to_string(&file).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    crate::persist::atomic_write(path, text.as_bytes())?;
    Ok(model.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_lives_beside_the_leg_state_file() {
        for (leg_state, expected) in [
            (
                "llmux-leg-state.toml",
                "llmux-leg-state.observed-models.toml",
            ),
            (
                "/etc/llmux/state.toml",
                "/etc/llmux/state.observed-models.toml",
            ),
            ("leg-state", "leg-state.observed-models.toml"),
        ] {
            assert_eq!(path_for(Path::new(leg_state)), Path::new(expected));
        }
    }

    #[test]
    fn a_missing_file_remembers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("absent.toml")).is_empty());
    }

    #[test]
    fn the_first_name_sticks_and_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_for(&dir.path().join("llmux-leg-state.toml"));
        assert_eq!(
            remember(&path, "dep0", "deepseek-v4-1-flash-261214").unwrap(),
            "deepseek-v4-1-flash-261214"
        );
        // A later answer that a pin would have to overwrite keeps the
        // remembered name: the drift is judged against it, not replaced.
        assert_eq!(
            remember(&path, "dep0", "another-model").unwrap(),
            "deepseek-v4-1-flash-261214"
        );
        let remembered = read(&path);
        assert_eq!(
            remembered.get("dep0").map(String::as_str),
            Some("deepseek-v4-1-flash-261214")
        );
        assert_eq!(remembered.len(), 1);
    }

    #[test]
    fn two_legs_are_remembered_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_for(&dir.path().join("state.toml"));
        remember(&path, "dep0", "one").unwrap();
        remember(&path, "dep1", "two").unwrap();
        remember(&path, "dep0", "one").unwrap();
        let remembered = read(&path);
        assert_eq!(remembered.get("dep0").map(String::as_str), Some("one"));
        assert_eq!(remembered.get("dep1").map(String::as_str), Some("two"));
    }

    #[test]
    fn a_file_that_does_not_parse_remembers_nothing_and_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, b"leg = [").unwrap();
        assert!(read(&path).is_empty());
        let err = remember(&path, "dep0", "one").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "leg = [",
            "a corrupt file must never be overwritten"
        );
    }
}
