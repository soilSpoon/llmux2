//! Parked legs: the supplies an operator keeps in the served catalog but takes
//! out of regeneration, one reviewed entry per supply.
//!
//! The list is reviewed data, not code. A leg whose supply now announces a
//! different billing class, or one that stopped answering, is parked by adding
//! an entry here: the next regeneration leaves it out of the candidate, the
//! importer refuses to restore it from the trusted configuration, and the
//! deploy inventory guard accepts the removal because this same file names the
//! supply. Because the candidate no longer carries the supply, the billing
//! gate has no class to compare for it and demands no acknowledgement.
//! Rollback is deleting the entry: the next regeneration carries the leg again
//! at whatever class the supply then announces.
//!
//! An entry is keyed by the supply, not by the deployment id: the importer
//! assigns `{model}-{position}` ids to the legs of each run, so an id can name
//! another leg once a supply disappears from the export. The key is the model
//! the leg is filed under plus the credential it draws on, and optionally the
//! upstream model that credential serves under it. `deployment` is recorded so
//! a reader can find the run the decision came from; `base_url` is an optional
//! record and a list may omit it. Neither is what a match uses. Two entries
//! that would cover the same supply are
//! refused at load time, and a supply covered by two entries is refused at
//! match time: an entry that cannot say which supply it parks must not drop
//! two of them.
//!
//! The reason and evidence date make each entry explain itself to a reader who
//! finds it months later, without the pull request that added it. A malformed
//! file is refused rather than read as an empty list: a typo must not silently
//! un-park a supply the billing gate would then stop the run over.

use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path};
use time::{format_description::well_known::Rfc3339, Date, Month, OffsetDateTime};

/// The only list format this build reads. A newer site file is refused here
/// instead of being read as if it had the fields this build knows.
const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParkedLeg {
    /// The deployment id the entry was written from. A record, not the match
    /// key: ids are per-run positions and can name another leg later. Unique
    /// across the file, so an entry can be named in a report.
    pub deployment: String,
    /// The model the leg is filed under. Part of the match key.
    pub model: String,
    /// The credential the leg draws on. Part of the match key.
    pub credential: String,
    /// The upstream model this credential serves under that model, when one
    /// credential serves two supplies under one model. Part of the match key
    /// when present.
    #[serde(default)]
    pub upstream_model: Option<String>,
    /// The upstream base URL the entry was written from. A record for the
    /// reader; the credential already names the account it reaches.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Why the leg is parked, in words a reader can act on later.
    pub reason: String,
    /// The day the decision was taken (`YYYY-MM-DD`).
    pub evidence_date: String,
    /// The billing class the served catalog carries, when known.
    #[serde(default)]
    pub billing_served: Option<String>,
    /// The billing class the refused candidate claimed, when known.
    #[serde(default)]
    pub billing_candidate: Option<String>,
    /// The last successful request this file's evidence rests on.
    #[serde(default)]
    pub last_success_utc: Option<String>,
}

impl ParkedLeg {
    /// Whether this entry parks the leg filed under `model` on `credential`
    /// serving `upstream_model`. An entry without `upstream_model` covers
    /// whatever that connection serves under that model.
    pub fn covers(&self, model: &str, credential: Option<&str>, upstream_model: &str) -> bool {
        self.model == model
            && Some(self.credential.as_str()) == credential
            && self
                .upstream_model
                .as_deref()
                .is_none_or(|upstream| upstream == upstream_model)
    }

    /// The supply this entry parks, for messages.
    fn supply(&self) -> String {
        format!("model {} on credential {}", self.model, self.credential)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u64,
    #[serde(default)]
    parked: Vec<ParkedLeg>,
}

/// The parked list, keyed by the deployment id each entry was written from so
/// a repeated entry is caught. Matching uses [`ParkedLegs::resolve`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParkedLegs {
    entries: BTreeMap<String, ParkedLeg>,
}

impl ParkedLegs {
    /// Reads and validates a list. A file that is not this build's schema,
    /// repeats an entry or a supply, or leaves a required field empty is an
    /// error.
    pub fn parse(text: &str, label: &str) -> Result<Self, String> {
        let document: Document = toml::from_str(text)
            .map_err(|error| format!("{label} is not a parked-legs TOML document: {error}"))?;
        if document.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "{label} declares schema_version {}, but this build reads {SCHEMA_VERSION}",
                document.schema_version
            ));
        }
        let mut entries: BTreeMap<String, ParkedLeg> = BTreeMap::new();
        for entry in document.parked {
            validate(&entry, label)?;
            if entries.contains_key(&entry.deployment) {
                return Err(format!(
                    "{label} parks deployment {} twice; one entry must own each leg",
                    entry.deployment
                ));
            }
            if let Some(previous) = entries
                .values()
                .find(|previous| supplies_overlap(previous, &entry))
            {
                return Err(format!(
                    "{label} parks {} twice (once as deployment {}, once as {}); one entry must own each supply",
                    entry.supply(),
                    previous.deployment,
                    entry.deployment
                ));
            }
            entries.insert(entry.deployment.clone(), entry);
        }
        Ok(Self { entries })
    }

    /// Reads a list from disk. The caller decides whether a missing file is
    /// an empty list or a failed run; this only reads.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("cannot read parked legs {}: {error}", path.display()))?;
        Self::parse(&text, &format!("parked legs {}", path.display()))
    }

    /// The entry that parks the leg filed under `model` on `credential`
    /// serving `upstream_model`, or two entries that both claim it.
    ///
    /// `siblings` is how many legs the configuration being examined carries
    /// under that model and credential. An entry without `upstream_model`
    /// parks whatever that credential serves under that model, so it is
    /// refused when that is more than this one leg: the entry cannot say which
    /// supply it parks, and must not take the others with it.
    pub fn resolve(
        &self,
        model: &str,
        credential: Option<&str>,
        upstream_model: &str,
        siblings: usize,
    ) -> Result<Option<&ParkedLeg>, String> {
        let mut covering = self
            .entries
            .values()
            .filter(|entry| entry.covers(model, credential, upstream_model));
        let first = covering.next();
        if let Some(second) = covering.next() {
            let entry = first.map_or(second, |entry| entry);
            return Err(format!(
                "parked legs {} and {} both cover {} serving {upstream_model}; add upstream_model to the entry that parks one of them",
                entry.deployment,
                second.deployment,
                entry.supply()
            ));
        }
        if let Some(entry) = first {
            if entry.upstream_model.is_none() && siblings > 1 {
                return Err(format!(
                    "parked legs {} parks {} for every upstream model that credential serves, but this configuration carries {siblings} legs there; add `upstream_model` to the entry so it parks one supply",
                    entry.deployment,
                    entry.supply()
                ));
            }
        }
        Ok(first)
    }

    /// The entries as `(deployment label, entry)`, in label order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &ParkedLeg)> + '_ {
        self.entries
            .iter()
            .map(|(label, entry)| (label.as_str(), entry))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Two entries park one supply when one of them names the other's supply
/// without the narrower upstream model: whichever is loaded second would
/// silently take the first one's leg.
fn supplies_overlap(left: &ParkedLeg, right: &ParkedLeg) -> bool {
    left.model == right.model
        && left.credential == right.credential
        && match (&left.upstream_model, &right.upstream_model) {
            (Some(left), Some(right)) => left == right,
            _ => true,
        }
}

fn validate(entry: &ParkedLeg, label: &str) -> Result<(), String> {
    let name = if entry.deployment.trim().is_empty() {
        "(no deployment id)".to_owned()
    } else {
        entry.deployment.clone()
    };
    for (field, value) in [
        ("deployment", &entry.deployment),
        ("model", &entry.model),
        ("credential", &entry.credential),
        ("reason", &entry.reason),
    ] {
        if value.trim().is_empty() {
            return Err(format!(
                "{label}: parked entry {name} has an empty `{field}`; an entry must name what it parks and why"
            ));
        }
        if value.contains('*') {
            return Err(format!(
                "{label}: parked entry {name} carries a wildcard in `{field}`; a parked entry names one supply, not a pattern"
            ));
        }
    }
    for (field, value) in [
        ("upstream_model", &entry.upstream_model),
        ("base_url", &entry.base_url),
    ] {
        if value
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(format!(
                "{label}: parked entry {name} has an empty `{field}`; leave the field out instead"
            ));
        }
    }
    if calendar_day(&entry.evidence_date).is_none() {
        return Err(format!(
            "{label}: parked entry {name} records evidence_date {}, which is not a YYYY-MM-DD date",
            entry.evidence_date
        ));
    }
    if let Some(stamp) = &entry.last_success_utc {
        if OffsetDateTime::parse(stamp, &Rfc3339).is_err() {
            return Err(format!(
                "{label}: parked entry {name} records last_success_utc {stamp}, which is not an RFC 3339 timestamp"
            ));
        }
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
[[parked]]
deployment = "deepseek-v4.1-flash-1017-1"
model = "deepseek-v4.1-flash-1017"
credential = "upstream-eb94287c"
base_url = "https://api.mistral.ai/v1"
reason = "regeneration_flips_billing_free_to_billed"
evidence_date = "2026-12-28"
last_success_utc = "2026-11-28T05:34:59Z"
"#;

    #[test]
    fn an_entry_parks_the_supply_it_names() {
        let legs = ParkedLegs::parse(ONE, "test").unwrap();
        let entry = legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "mistral/deepseek-v4.1-flash-1017",
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(entry.evidence_date, "2026-12-28");
        assert!(!legs.is_empty());
        assert_eq!(legs.len(), 1);
        assert_eq!(legs.entries().count(), 1);
    }

    #[test]
    fn a_renumbered_deployment_id_still_matches_the_supply() {
        let legs = ParkedLegs::parse(ONE, "test").unwrap();
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "other-upstream",
                1,
            )
            .unwrap()
            .is_some());
    }

    #[test]
    fn another_model_or_credential_is_not_parked() {
        let legs = ParkedLegs::parse(ONE, "test").unwrap();
        assert!(legs
            .resolve("another-model", Some("upstream-eb94287c"), "x", 1)
            .unwrap()
            .is_none());
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("another-credential"),
                "x",
                1
            )
            .unwrap()
            .is_none());
        assert!(legs
            .resolve("deepseek-v4.1-flash-1017", None, "x", 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn an_upstream_model_narrows_the_match_to_that_supply() {
        let text = ONE.replace(
            "base_url =",
            "upstream_model = \"mistral/deepseek\"\nbase_url =",
        );
        let legs = ParkedLegs::parse(&text, "test").unwrap();
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "mistral/deepseek",
                2,
            )
            .unwrap()
            .is_some());
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "mistral/other",
                2,
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_parked_entry_without_a_reason_is_refused() {
        let text = ONE.replace(
            "reason = \"regeneration_flips_billing_free_to_billed\"",
            "reason = \"\"",
        );
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("empty `reason`"), "{error}");
    }

    #[test]
    fn a_wildcard_is_not_a_parked_entry() {
        let text = ONE.replace("model = \"deepseek-v4.1-flash-1017\"", "model = \"*\"");
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("wildcard"), "{error}");
    }

    #[test]
    fn the_same_entry_twice_is_refused() {
        let text = format!("{ONE}{}", &ONE[ONE.find("[[parked]]").unwrap()..]);
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("parks deployment"), "{error}");
    }

    #[test]
    fn two_entries_for_one_supply_are_refused() {
        let mut text = ONE.to_owned();
        text.push_str(
            "[[parked]]\ndeployment = \"other-id\"\nmodel = \"deepseek-v4.1-flash-1017\"\ncredential = \"upstream-eb94287c\"\nreason = \"no_success_in_seven_days\"\nevidence_date = \"2026-12-28\"\n",
        );
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("own each supply"), "{error}");
    }

    #[test]
    fn a_narrowed_entry_beside_a_wide_one_is_refused() {
        let text = format!(
            "{ONE}{}",
            "[[parked]]\ndeployment = \"other-id\"\nmodel = \"deepseek-v4.1-flash-1017\"\ncredential = \"upstream-eb94287c\"\nupstream_model = \"x\"\nreason = \"no_success_in_seven_days\"\nevidence_date = \"2026-12-28\"\n"
        );
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("own each supply"), "{error}");
    }

    #[test]
    fn two_narrowed_entries_for_different_upstreams_are_kept() {
        let text = format!(
            "{ONE}{}",
            "[[parked]]\ndeployment = \"other-id\"\nmodel = \"deepseek-v4.1-flash-1017\"\ncredential = \"upstream-eb94287c\"\nupstream_model = \"x\"\nreason = \"no_success_in_seven_days\"\nevidence_date = \"2026-12-28\"\n"
        )
        .replace(
            "deployment = \"deepseek-v4.1-flash-1017-1\"\nmodel = \"deepseek-v4.1-flash-1017\"\ncredential = \"upstream-eb94287c\"\nbase_url",
            "deployment = \"deepseek-v4.1-flash-1017-1\"\nmodel = \"deepseek-v4.1-flash-1017\"\ncredential = \"upstream-eb94287c\"\nupstream_model = \"y\"\nbase_url",
        );
        let legs = ParkedLegs::parse(&text, "test").unwrap();
        assert_eq!(legs.len(), 2);
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "y",
                2
            )
            .unwrap()
            .is_some());
        assert!(legs
            .resolve(
                "deepseek-v4.1-flash-1017",
                Some("upstream-eb94287c"),
                "x",
                2
            )
            .unwrap()
            .is_some());
    }

    #[test]
    fn an_evidence_date_outside_the_calendar_is_refused() {
        let text = ONE.replace("2026-12-28", "2026-02-31");
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(error.contains("YYYY-MM-DD"), "{error}");
    }

    #[test]
    fn an_unknown_field_is_refused_instead_of_ignored() {
        let text = format!("{ONE}note = \"typo\"\n");
        let error = ParkedLegs::parse(&text, "test").unwrap_err();
        assert!(
            error.contains("unknown field") || error.contains("parked-legs TOML"),
            "{error}"
        );
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let error = ParkedLegs::parse(
            &ONE.replace("schema_version = 1", "schema_version = 2"),
            "test",
        )
        .unwrap_err();
        assert!(error.contains("schema_version"), "{error}");
    }

    #[test]
    fn an_empty_list_is_a_valid_no_op() {
        let legs = ParkedLegs::parse("schema_version = 1\n", "test").unwrap();
        assert!(legs.is_empty());
        assert_eq!(legs.entries().count(), 0);
    }
}
