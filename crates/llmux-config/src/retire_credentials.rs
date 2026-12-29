//! Retired credentials: the supplies a site retires as a whole, one reviewed
//! entry per credential.
//!
//! The list is reviewed data, not code. A credential whose whole supply leaves
//! the site is retired by adding an entry here: the import reads it as
//! `--retire-credentials`, the trusted-config regeneration guard leaves the
//! free routes and the credential row the input no longer carries under it
//! alone instead of restoring them, and the deploy inventory guard accepts the
//! removal of every leg that draws on it, the models that lose their last leg
//! with it, and its own row, because this same file names the credential.
//! One entry therefore explains a supply that may carry hundreds of legs
//! without one line per name.
//!
//! A declaration explains only a removal. Once the retirement is done the
//! active slot no longer serves the credential, so the entry explains nothing:
//! it is inert and reported, and it never blocks a later deploy, a rollback
//! that re-adds the credential, or a release that clears it. A typo names a
//! credential the slot does not serve, so the removal it meant to explain
//! stays refused, exactly as an absent declaration would leave it.
//!
//! The reason and evidence date make each entry explain itself to a reader who
//! finds it months later, without the pull request that added it. A malformed
//! file is refused rather than read as an empty list: a typo must not silently
//! un-retire a supply and let the guard refuse every removal next to it.

use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path};
use time::{Date, Month};

/// The only list format this build reads. A newer site file is refused here
/// instead of being read as if it had the fields this build knows.
const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiredCredential {
    /// The credential whose whole supply leaves the site. Unique across the
    /// file, so an entry can be named in a report.
    pub credential: String,
    /// Why the credential is retired, in words a reader can act on later.
    pub reason: String,
    /// The day the decision was taken (`YYYY-MM-DD`).
    pub evidence_date: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u64,
    #[serde(default)]
    retire: Vec<RetiredCredential>,
}

/// The retired credentials, keyed by credential id so a repeated entry is
/// caught at load time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetireCredentials {
    entries: BTreeMap<String, RetiredCredential>,
}

impl RetireCredentials {
    /// Reads and validates a list. A file that is not this build's schema,
    /// repeats a credential, or leaves a required field empty is an error.
    pub fn parse(text: &str, label: &str) -> Result<Self, String> {
        let document: Document = toml::from_str(text).map_err(|error| {
            format!("{label} is not a retire-credentials TOML document: {error}")
        })?;
        if document.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "{label} declares schema_version {}, but this build reads {SCHEMA_VERSION}",
                document.schema_version
            ));
        }
        let mut entries: BTreeMap<String, RetiredCredential> = BTreeMap::new();
        for entry in document.retire {
            validate(&entry, label)?;
            if entries.contains_key(&entry.credential) {
                return Err(format!(
                    "{label} retires credential {} twice; one entry must own each credential",
                    entry.credential
                ));
            }
            entries.insert(entry.credential.clone(), entry);
        }
        Ok(Self { entries })
    }

    /// Reads a list from disk. The caller decides whether a missing file is
    /// an empty list or a failed run; this only reads.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|error| {
            format!("cannot read retire credentials {}: {error}", path.display())
        })?;
        Self::parse(&text, &format!("retire credentials {}", path.display()))
    }

    /// Whether the site retired `credential`.
    pub fn contains(&self, credential: &str) -> bool {
        self.entries.contains_key(credential)
    }

    /// The retired credential ids.
    pub fn credentials(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.keys().map(String::as_str)
    }

    /// The entries as `(credential, entry)`, in credential order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &RetiredCredential)> + '_ {
        self.entries
            .iter()
            .map(|(credential, entry)| (credential.as_str(), entry))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn validate(entry: &RetiredCredential, label: &str) -> Result<(), String> {
    let name = if entry.credential.trim().is_empty() {
        "(no credential)".to_owned()
    } else {
        entry.credential.clone()
    };
    for (field, value) in [
        ("credential", &entry.credential),
        ("reason", &entry.reason),
        ("evidence_date", &entry.evidence_date),
    ] {
        if value.trim().is_empty() {
            return Err(format!(
                "{label}: retired entry {name} has an empty `{field}`; an entry must name the credential it retires and why"
            ));
        }
    }
    if entry.credential.contains('*') {
        return Err(format!(
            "{label}: retired entry {name} carries a wildcard in `credential`; a retired credential is one id, not a pattern"
        ));
    }
    if calendar_day(&entry.evidence_date).is_none() {
        return Err(format!(
            "{label}: retired entry {name} records evidence_date {}, which is not a YYYY-MM-DD date",
            entry.evidence_date
        ));
    }
    Ok(())
}

fn calendar_day(text: &str) -> Option<Date> {
    let mut parts = text.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    Date::from_calendar_date(
        year.parse().ok()?,
        Month::try_from(month.parse::<u8>().ok()?).ok()?,
        day.parse().ok()?,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = r#"schema_version = 1
[[retire]]
credential = "omniroute-fallback"
reason = "omniroute_removal_2026_12_29"
evidence_date = "2026-12-29"
"#;

    #[test]
    fn an_entry_retires_the_credential_it_names() {
        let retired = RetireCredentials::parse(ONE, "test").unwrap();
        assert!(retired.contains("omniroute-fallback"));
        assert!(!retired.contains("other-credential"));
        assert_eq!(retired.len(), 1);
        assert_eq!(retired.credentials().count(), 1);
        assert_eq!(retired.entries().count(), 1);
        assert!(!retired.is_empty());
    }

    #[test]
    fn an_entry_without_a_reason_is_refused() {
        let text = ONE.replace("reason = \"omniroute_removal_2026_12_29\"", "reason = \"\"");
        let error = RetireCredentials::parse(&text, "test").unwrap_err();
        assert!(error.contains("empty `reason`"), "{error}");
    }

    #[test]
    fn a_wildcard_is_not_a_retired_credential() {
        let text = ONE.replace("credential = \"omniroute-fallback\"", "credential = \"*\"");
        let error = RetireCredentials::parse(&text, "test").unwrap_err();
        assert!(error.contains("wildcard"), "{error}");
    }

    #[test]
    fn the_same_credential_twice_is_refused() {
        let text = format!("{ONE}{}", &ONE[ONE.find("[[retire]]").unwrap()..]);
        let error = RetireCredentials::parse(&text, "test").unwrap_err();
        assert!(error.contains("retires credential"), "{error}");
    }

    #[test]
    fn an_evidence_date_outside_the_calendar_is_refused() {
        let text = ONE.replace("2026-12-29", "2026-02-31");
        let error = RetireCredentials::parse(&text, "test").unwrap_err();
        assert!(error.contains("YYYY-MM-DD"), "{error}");
    }

    #[test]
    fn an_unknown_field_is_refused_instead_of_ignored() {
        let text = format!("{ONE}owner = \"ops\"\n");
        let error = RetireCredentials::parse(&text, "test").unwrap_err();
        assert!(
            error.contains("unknown field") || error.contains("retire-credentials TOML"),
            "{error}"
        );
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let error = RetireCredentials::parse(
            &ONE.replace("schema_version = 1", "schema_version = 2"),
            "test",
        )
        .unwrap_err();
        assert!(error.contains("schema_version"), "{error}");
    }

    #[test]
    fn an_empty_list_is_a_valid_no_op() {
        let retired = RetireCredentials::parse("schema_version = 1\n", "test").unwrap();
        assert!(retired.is_empty());
        assert_eq!(retired.credentials().count(), 0);
    }
}
