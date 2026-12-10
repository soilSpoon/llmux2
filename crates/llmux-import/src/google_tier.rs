//! Google AI Studio free-tier verdicts, one per key and model.
//!
//! The model list says a model exists, not that the free tier may call it:
//! measured on 2026-12-05, `gemini-3.1-pro-preview` is listed on all five
//! free-tier keys and every call answers 429 with a `..._free_tier_input_token_count`
//! metric at `limit: 0`, while `gemma-4-26b-a4b-it` and `gemma-4-31b-it` answer
//! 200. So a Google leg is free only when a minimal probe of that key on that
//! model says so; the list alone never promotes one.
//!
//! The verdict comes from one minimal request (`maxOutputTokens` around 8):
//! a 200 is free, a 429 naming the free-tier metric at `limit: 0` is not
//! free, and anything else (503 high demand, 401, a network error) decides
//! nothing. The probe is run by the discovery tool on the app host, about
//! once a day per key and model, and written to a non-secret state file this
//! module reads; the verdict's age is kept so a stale row is not trusted for
//! ever.

use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// A verdict older than this is not applied: the free tier is re-judged
/// about once a day, so a row nobody refreshed is a row nobody re-probed.
pub const MAX_AGE: Duration = Duration::from_secs(36 * 3600);

/// Models the public Free Tier table marks "Not available" (ai.google.dev,
/// `/gemini-api/docs/pricing`, read 2026-12-04). A Google key on the free
/// tier cannot call them, whatever any model list says, so they seed the
/// verdict as not free on every key. A probe's own 200 still wins: the
/// seed is the starting value, the probe is the evidence.
pub const DOCUMENTED_UNAVAILABLE: &[&str] = &[
    "gemini-3.1-pro-preview",
    "gemini-4-argon",
    "gemini-4-carbon",
    "gemini-4-neon",
];

/// Whether `model` is in the documented "Not available" list. Suffixes a
/// request adds (`-fast`, `-no-think`) do not take a model off it.
pub fn documented_unavailable(model: &str) -> bool {
    DOCUMENTED_UNAVAILABLE
        .iter()
        .any(|listed| model == *listed || model.starts_with(&format!("{listed}-")))
}

/// What one minimal probe of a key on a model says about the free tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoogleTier {
    /// The probe answered 200: the free tier may call this model.
    Free,
    /// The probe answered 429 naming the free-tier metric at `limit: 0`:
    /// the free tier has no allowance for this model.
    NotFree,
}

/// The verdict of one probe response: `(status, body)`. The body is the
/// provider's error or success JSON; the key is never in it.
pub fn judge(status: u16, body: &str) -> Option<GoogleTier> {
    match status {
        200 => Some(GoogleTier::Free),
        429 => {
            let root: Value = serde_json::from_str(body).ok()?;
            let text = root.to_string();
            let names_metric = text.contains("_free_tier_input_token_count");
            // `limit: 0` as the metric's quota, as a JSON field or inside
            // the measured message text ("..._token_count, limit: 0,
            // model: ..."); a bare "limit" elsewhere in the body does not
            // count.
            // `limit: 0` as the metric's quota: a structured field
            // anywhere in the body, or inside the measured message
            // text. A nonzero limit never counts.
            fn zero_limit_field(value: &Value) -> bool {
                match value {
                    Value::Object(map) => map.iter().any(|(key, val)| {
                        (key == "limit"
                            && (matches!(val, Value::Number(n) if n.as_f64() == Some(0.0))
                                || matches!(val, Value::String(s) if s.trim() == "0")))
                            || zero_limit_field(val)
                    }),
                    Value::Array(items) => items.iter().any(zero_limit_field),
                    _ => false,
                }
            }
            let bare_zero = [
                " limit: 0,",
                " limit: 0\"",
                " limit:0,",
                " limit:0\"",
            ]
            .iter()
            .any(|shape| text.contains(shape));
            let zero_limit = zero_limit_field(&root) || bare_zero;
            (names_metric && zero_limit).then_some(GoogleTier::NotFree)
        }
        // 503 high demand, 401, 404, 400: the probe decided nothing.
        _ => None,
    }
}

/// Non-secret discovery output (`--google-tier-state`): per key (the export
/// connection id) the models judged free and the models judged not free,
/// with the time of the newest verdict in the file.
pub(crate) struct State {
    pub free: HashMap<String, Vec<String>>,
    pub not_free: HashMap<String, Vec<String>>,
    /// When the file's newest verdict was made; `pub(crate)` so the policy
    /// tests can age a state without a clock.
    pub(crate) judged_at: SystemTime,
}

impl State {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|_| "could not read google-tier state file".to_string())?;
        let root: Value = serde_json::from_str(&content)
            .map_err(|_| "invalid google-tier state JSON".to_string())?;
        let judged_at = root
            .get("judged_at")
            .and_then(Value::as_str)
            .ok_or("google-tier state judged_at must be an RFC 3339 string")?;
        let judged_at = OffsetDateTime::parse(judged_at, &Rfc3339)
            .map_err(|_| "google-tier state judged_at must be RFC 3339".to_string())?;
        let judged_at =
            SystemTime::UNIX_EPOCH + Duration::from_secs(judged_at.unix_timestamp().max(0) as u64);
        Ok(Self {
            free: lists(&root, "free")?,
            not_free: lists(&root, "not_free")?,
            judged_at,
        })
    }

    /// Whether `state`, read now, is fresh enough to apply.
    pub fn is_fresh(&self, now: SystemTime) -> bool {
        now.duration_since(self.judged_at)
            .is_ok_and(|age| age <= MAX_AGE)
    }

    /// The verdict in force for `key` on `model`, when the state is fresh.
    pub fn tier(&self, key: &str, model: &str) -> Option<GoogleTier> {
        if self
            .free
            .get(key)
            .is_some_and(|models| models.iter().any(|m| m == model))
        {
            return Some(GoogleTier::Free);
        }
        if self
            .not_free
            .get(key)
            .is_some_and(|models| models.iter().any(|m| m == model))
        {
            return Some(GoogleTier::NotFree);
        }
        None
    }
}

/// `{ "connection-id": ["model", ...] }`, the shape `free` and `not_free`
/// share. An empty list is allowed; a non-array is refused.
fn lists(root: &Value, field: &str) -> Result<HashMap<String, Vec<String>>, String> {
    let Some(value) = root.get(field) else {
        return Err(format!("google-tier state {field} must be an object"));
    };
    let Some(object) = value.as_object() else {
        return Err(format!("google-tier state {field} must be an object"));
    };
    let mut out = HashMap::new();
    for (key, models) in object {
        let Some(models) = models.as_array() else {
            return Err(format!("google-tier state {field}.{key} must be an array"));
        };
        let mut list = Vec::with_capacity(models.len());
        for model in models {
            let Some(model) = model.as_str().map(str::trim) else {
                return Err(format!(
                    "google-tier state {field}.{key} items must be strings"
                ));
            };
            if model.is_empty() {
                return Err(format!(
                    "google-tier state {field}.{key} has an empty model"
                ));
            }
            list.push(model.to_owned());
        }
        out.insert(key.clone(), list);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The measured 429 of 2026-12-05, five keys, `gemini-3.1-pro-preview`.
    const MEASURED_429: &str = r#"{"error":{"code":429,"message":"Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_input_token_count, limit: 0, model: gemini-3.1-pro-preview. Please try again later.","status":"RESOURCE_EXHAUSTED"}}"#;

    #[test]
    fn the_documented_unavailable_models_seed_as_not_free() {
        for model in DOCUMENTED_UNAVAILABLE {
            assert!(documented_unavailable(model), "{model}");
            assert!(documented_unavailable(&format!("{model}-fast")));
        }
        assert!(!documented_unavailable("gemini-4-hydrogen"));
        assert!(!documented_unavailable("gemini-3.8-flash"));
        assert!(!documented_unavailable("gemma-4-26b-a4b-it"));
    }

    #[test]
    fn a_200_is_free_and_the_measured_429_is_not() {
        assert_eq!(judge(200, "{}"), Some(GoogleTier::Free));
        assert_eq!(judge(429, MEASURED_429), Some(GoogleTier::NotFree));
    }

    #[test]
    fn a_429_without_the_free_tier_metric_decides_nothing() {
        // A paid-tier quota or a rate limit: not a statement about the
        // free tier's allowance for the model.
        let paid = r#"{"error":{"code":429,"message":"Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_paid_tier_input_token_count, limit: 0","status":"RESOURCE_EXHAUSTED"}}"#;
        assert_eq!(judge(429, paid), None);
        let rate = r#"{"error":{"code":429,"message":"Rate limit exceeded. Please try again later.","status":"RESOURCE_EXHAUSTED"}}"#;
        assert_eq!(judge(429, rate), None);
        assert_eq!(judge(429, "not json"), None);
    }

    #[test]
    fn a_compact_json_zero_limit_is_not_free() {
        // Compact JSON has no space after the colon; a nonzero limit
        // never counts, spaced or compact.
        let compact = r#"{"error":{"code":429,"message":"Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_input_token_count","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"metric":"generativelanguage.googleapis.com/generate_content_free_tier_input_token_count","limit":0}]}]}"#;
        assert_eq!(judge(429, compact), Some(GoogleTier::NotFree));
        let nonzero = compact.replace("\"limit\":0", "\"limit\":5");
        assert_eq!(judge(429, &nonzero), None);
        let spaced_nonzero = compact.replace("\"limit\":0", "\"limit\": 5");
        assert_eq!(judge(429, &spaced_nonzero), None);
    }

    #[test]
    fn a_503_high_demand_decides_nothing() {
        // Measured on the gemma legs: a transient overload, never a verdict.
        let body = r#"[{"error":{"code":503,"message":"The model is currently experiencing high demand. Please try again later.","status":"UNAVAILABLE"}}]"#;
        assert_eq!(judge(503, body), None);
        assert_eq!(judge(401, "{}"), None);
    }

    fn state() -> State {
        State {
            free: HashMap::from([("key-a".to_string(), vec!["gemma-4-26b-a4b-it".to_string()])]),
            not_free: HashMap::from([(
                "key-a".to_string(),
                vec!["gemini-3.1-pro-preview".to_string()],
            )]),
            judged_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    #[test]
    fn a_verdict_applies_to_its_key_and_model_only() {
        let state = state();
        assert_eq!(
            state.tier("key-a", "gemma-4-26b-a4b-it"),
            Some(GoogleTier::Free)
        );
        assert_eq!(
            state.tier("key-a", "gemini-3.1-pro-preview"),
            Some(GoogleTier::NotFree)
        );
        assert_eq!(state.tier("key-b", "gemma-4-26b-a4b-it"), None);
        assert_eq!(state.tier("key-a", "gemini-3.1-flash-lite"), None);
    }

    #[test]
    fn a_stale_state_is_not_applied() {
        let state = state();
        let fresh = state.judged_at + Duration::from_secs(3600);
        let stale = state.judged_at + MAX_AGE + Duration::from_secs(1);
        assert!(state.is_fresh(fresh));
        assert!(!state.is_fresh(stale));
    }

    #[test]
    fn a_state_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("google-tier-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(
            &path,
            r#"{"judged_at":"2027-01-15T00:00:00Z","free":{"key-a":["gemma-4-26b-a4b-it","gemma-4-31b-it"]},"not_free":{"key-a":["gemini-3.1-pro-preview"]}}"#,
        )
        .unwrap();
        let state = State::load(&path).unwrap();
        assert_eq!(
            state.tier("key-a", "gemma-4-31b-it"),
            Some(GoogleTier::Free)
        );
        assert_eq!(
            state.tier("key-a", "gemini-3.1-pro-preview"),
            Some(GoogleTier::NotFree)
        );
        std::fs::write(&path, r#"{"free":{}}"#).unwrap();
        assert!(State::load(&path).is_err(), "judged_at is required");
        std::fs::write(&path, r#"{"judged_at":"2027-01-15T00:00:00Z","free":[]}"#).unwrap();
        assert!(State::load(&path).is_err(), "free must be an object");
        std::fs::remove_dir_all(&dir).ok();
    }
}
