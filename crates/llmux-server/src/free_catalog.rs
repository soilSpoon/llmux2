//! Runtime free-model catalog discovery. Each eligible `[[free_catalogs]]`
//! entry names a provider catalog whose terms permit external free usage;
//! the loop polls it, persists explicit free signals as a last-known-good
//! cache, and rebuilds routing when the set changes. Ineligible kinds are
//! skipped at both poll and cache-overlay boundaries.

use crate::AppState;
use http_body_util::{BodyExt, Full, Limited};
use llmux_config::{CachedFreeModel, FreeCatalogCache, FreeCatalogKind, FreeCatalogSpec};
use llmux_types::http_client;
use serde_json::Value;
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CATALOG_BODY: usize = 1024 * 1024;

/// The free test of one Kilo catalog entry: an explicit boolean `isFree`
/// true, and no `expiration_date` at or before now. An expiration that does
/// not parse is ambiguous metadata and excludes the entry.
fn kilo_entry_free(entry: &Value, now: OffsetDateTime) -> bool {
    if entry.get("isFree").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    match kilo_expiry(entry) {
        None => false,
        Some(None) => true,
        Some(Some(end)) => end > now,
    }
}

/// The offer's end, fail closed: an absent field is no expiry, a string or
/// numeric expiry that parses is its instant, and anything else — a date
/// shape we do not know, a type we do not expect — is ambiguous metadata
/// that excludes the entry rather than a free pass.
fn kilo_expiry(entry: &Value) -> Option<Option<OffsetDateTime>> {
    match entry.get("expiration_date") {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(stamp)) => parse_expiry(stamp).map(Some),
        Some(Value::Number(number)) => number
            .as_i64()
            .and_then(|epoch| OffsetDateTime::from_unix_timestamp(epoch).ok())
            .map(Some),
        Some(_) => None,
    }
}

fn kilo_models(body: &Value, now: OffsetDateTime) -> Vec<CachedFreeModel> {
    entries(body)
        .filter(|entry| kilo_entry_free(entry, now))
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_str)?;
            if id.is_empty() {
                return None;
            }
            let max_context = entry
                .get("context_length")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            let expires_at = kilo_expiry(entry)
                .flatten()
                .and_then(|end| end.format(&Rfc3339).ok());
            Some(CachedFreeModel {
                upstream_id: id.to_owned(),
                max_context,
                expires_at,
                minute_limit: None,
                daily_limit: None,
            })
        })
        .collect()
}

/// An expiry stamp as an instant: RFC 3339, or the catalog's plain date
/// read as the start of that UTC day. Anything else is unparseable.
fn parse_expiry(stamp: &str) -> Option<OffsetDateTime> {
    if let Ok(end) = OffsetDateTime::parse(stamp, &Rfc3339) {
        return Some(end);
    }
    static DATE: &[time::format_description::FormatItem<'static>] =
        time::macros::format_description!("[year]-[month]-[day]");
    time::Date::parse(stamp, DATE)
        .ok()
        .and_then(|date| date.with_hms(0, 0, 0).ok())
        .map(|midnight| midnight.assume_utc())
}

fn entries(body: &Value) -> impl Iterator<Item = &Value> {
    body.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The OpenCode and Kilo list shape: a top-level `data` array. Anything
/// else is not that catalog's documented answer.
fn require_data_array(body: &Value) -> Result<(), String> {
    if body.get("data").is_some_and(Value::is_array) {
        Ok(())
    } else {
        Err("catalog answer has no data array".to_owned())
    }
}

/// The one usable free alias of an entry: `free_alias` trimmed, so a name
/// padded with spaces registers under the name it actually dials. Free needs
/// an explicit `is_free_tier == true`; the package's own rotating
/// `orcarouter/free` alias is never registered, it points back at the
/// gateway's rotating pool, not at a pinned free model.
fn orca_free_alias(entry: &Value) -> Option<&str> {
    if entry.get("is_free_tier").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let alias = entry.get("free_alias").and_then(Value::as_str)?.trim();
    (!alias.is_empty() && alias != "orcarouter/free").then_some(alias)
}

/// A counter the package states for one lane, fail closed: absent and an
/// explicit null are "unstated", 0 is "unstated" too (the live 2026-12-17
/// answer states 0 for both caps), a positive integer is the stated value, and
/// any other shape — negative, fractional, string, bool, object, a value
/// outside `u32` — is unreadable, so the caller drops that entry rather than
/// inventing a cap.
fn orca_stated_cap(value: Option<&Value>) -> Option<Option<u32>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) => Some(None),
            Some(count) => u32::try_from(count).ok().map(Some),
            None => None,
        },
        Some(_) => None,
    }
}

/// One alias's merged statement of both counters. `None` means at least one
/// row of that alias stated a cap the parser could not read.
type AliasCaps = Option<(Option<u32>, Option<u32>)>;

/// The tighter of two rows' statements of one counter: 0 states no cap and
/// never narrows a sibling, otherwise the smaller positive count is the
/// allowance the package can actually promise.
fn narrower(one: Option<u32>, other: Option<u32>) -> Option<u32> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    }
}

/// The package's `claim_end` as the instant the offer ends, fail closed:
/// absent, null and 0 state no end (the live answer says 0 today), a positive
/// epoch second is that instant, and a past, negative, fractional or wrongly
/// typed value is unreadable — the package then registers nothing, so an
/// expired or ambiguous offer never keeps serving. `None` means unreadable.
fn orca_claim_end(data: &Value, now: OffsetDateTime) -> Option<Option<OffsetDateTime>> {
    match data.get("claim_end") {
        None | Some(Value::Null) => Some(None),
        Some(Value::Number(number)) => {
            let epoch = number.as_i64()?;
            if epoch == 0 {
                return Some(None);
            }
            let end = OffsetDateTime::from_unix_timestamp(epoch).ok()?;
            (end > now).then_some(Some(end))
        }
        Some(_) => None,
    }
}

/// The anonymous package answer to its free aliases, fail closed. Unlike the
/// OpenCode and Kilo list shapes, `data` is an object: `success` must say the
/// answer is a success, `active` must be stated (an inactive package is a
/// well-formed empty set that drops lanes), and `models` must be a list.
/// Each alias registers once, under its trimmed name, carrying what the
/// package states for it: the package's `claim_end` as the lane's end and
/// each lane's own `daily_limit`/`minute_limit` as its caps. The payload
/// states no context for these aliases, so `max_context` stays absent.
fn orca_models(body: &Value, now: OffsetDateTime) -> Result<Vec<CachedFreeModel>, String> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err("free package answer is not a success".to_owned());
    }
    let data = body
        .get("data")
        .filter(|data| data.is_object())
        .ok_or_else(|| "free package answer has no data object".to_owned())?;
    match data.get("active").and_then(Value::as_bool) {
        Some(true) => {}
        // A package that states it is closed offers nothing.
        Some(false) => return Ok(Vec::new()),
        None => return Err("free package answer states no active flag".to_owned()),
    }
    let models = data
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "free package answer has no models list".to_owned())?;
    let Some(claim_end) = orca_claim_end(data, now) else {
        // An end that cannot be read, or one already passed, leaves nothing
        // the package still backs: registering nothing drops those lanes.
        return Ok(Vec::new());
    };
    let expires_at = claim_end.and_then(|end| end.format(&Rfc3339).ok());
    // A package may name one alias on more than one row. The package cannot
    // promise more than its tightest row states, so the smallest stated
    // positive cap wins per counter, and a row stating 0 states no cap and
    // never narrows a sibling. A row whose cap cannot be read makes the
    // alias ambiguous: registering it would trade a cap the parser cannot
    // read for an unlimited lane, so nothing registers for that alias.
    // Every answer is independent of the order the rows arrive in.
    let mut lanes: Vec<(&str, AliasCaps)> = Vec::new();
    for entry in models {
        let Some(alias) = orca_free_alias(entry) else {
            continue;
        };
        let stated = match (
            orca_stated_cap(entry.get("minute_limit")),
            orca_stated_cap(entry.get("daily_limit")),
        ) {
            (Some(minute), Some(daily)) => Some((minute, daily)),
            _ => None,
        };
        match lanes.iter().position(|(seen, _)| *seen == alias) {
            Some(index) => {
                // `None` means some row of this alias was unreadable; a
                // readable sibling never launders it back in.
                lanes[index].1 = match (lanes[index].1, stated) {
                    (Some((minute, daily)), Some((row_minute, row_daily))) => {
                        Some((narrower(minute, row_minute), narrower(daily, row_daily)))
                    }
                    _ => None,
                };
            }
            None => lanes.push((alias, stated)),
        }
    }
    Ok(lanes
        .into_iter()
        .filter_map(|(alias, stated)| {
            let (minute_limit, daily_limit) = stated?;
            Some(CachedFreeModel {
                upstream_id: alias.to_owned(),
                max_context: None,
                expires_at: expires_at.clone(),
                minute_limit,
                daily_limit,
            })
        })
        .collect())
}

/// Parse a catalog answer into the free models it explicitly marks. The
/// whole answer is rejected (the last known good set stays) when it is not
/// the documented shape at all; within a shaped answer each entry fails
/// closed on its own.
pub(crate) fn parse_catalog(
    kind: FreeCatalogKind,
    bytes: &[u8],
    now: OffsetDateTime,
) -> Result<Vec<CachedFreeModel>, String> {
    let body: Value = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
    // Canonical order, so a catalog that reorders its entries answers the
    // same vector and never diffs as a change.
    let mut models = match kind {
        FreeCatalogKind::OpenCodeZen => {
            return Err("opencode_zen catalog discovery is disabled".to_owned())
        }
        FreeCatalogKind::Kilo => {
            require_data_array(&body)?;
            kilo_models(&body, now)
        }
        FreeCatalogKind::OrcaRouterFree => orca_models(&body, now)?,
    };
    models.sort_by(|a, b| a.upstream_id.cmp(&b.upstream_id));
    Ok(models)
}

/// GET one catalog. No credential: the free catalogs are the providers'
/// public metadata, and a key here could only leak one.
async fn fetch(spec: &FreeCatalogSpec) -> Result<Vec<CachedFreeModel>, String> {
    fetch_with_timeout(spec, FETCH_TIMEOUT).await
}

async fn fetch_with_timeout(
    spec: &FreeCatalogSpec,
    timeout: Duration,
) -> Result<Vec<CachedFreeModel>, String> {
    let uri: http::Uri = spec
        .catalog_url
        .parse()
        .map_err(|_| "catalog_url does not parse".to_owned())?;
    let request = http::Request::get(uri)
        .body(Full::new(axum::body::Bytes::new()))
        .map_err(|err| err.to_string())?;
    // The timeout spans the body too: headers that arrive fast and a body
    // that stalls must not block every later catalog and poll forever.
    let answer = tokio::time::timeout(timeout, async move {
        let response = http_client()
            .request(request)
            .await
            .map_err(|err| err.to_string())?;
        if response.status() != http::StatusCode::OK {
            return Err(format!("catalog answered {}", response.status()));
        }
        Limited::new(response.into_body(), MAX_CATALOG_BODY)
            .collect()
            .await
            .map_err(|err| err.to_string())
            .map(|collected| collected.to_bytes())
    })
    .await;
    let body = match answer {
        Ok(Ok(body)) => body,
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err("catalog fetch timed out".to_owned()),
    };
    parse_catalog(spec.kind, &body, OffsetDateTime::now_utc())
}

/// One poll of every configured catalog. Returns whether the cache changed.
/// A catalog that fails keeps its cached entry: the last known good set is
/// never disturbed by a fetch problem.
pub(crate) async fn poll_once(
    specs: &[FreeCatalogSpec],
    cache_path: &std::path::Path,
) -> Result<bool, String> {
    let mut cache = FreeCatalogCache::read(cache_path);
    let mut changed = false;
    for spec in specs {
        if spec.kind == FreeCatalogKind::OpenCodeZen {
            continue;
        }
        match fetch(spec).await {
            Ok(models) => {
                let source = format!("{}:{}", spec.kind.as_str(), spec.catalog_url);
                let entry = cache
                    .catalogs
                    .entry(spec.id.to_string())
                    .or_insert_with(|| llmux_config::CachedCatalog {
                        fetched_at: String::new(),
                        source: None,
                        models: Vec::new(),
                    });
                // A repoint to a source serving identical models is still a
                // change: the cache must follow the source the loader checks,
                // or the overlay rejects this catalog until the models move.
                if entry.source.as_deref() != Some(source.as_str()) {
                    entry.source = Some(source);
                    changed = true;
                }
                if entry.models != models {
                    entry.models = models;
                    changed = true;
                }
                if changed || entry.fetched_at.is_empty() {
                    entry.fetched_at = OffsetDateTime::now_utc()
                        .format(&Rfc3339)
                        .unwrap_or_default();
                }
            }
            Err(err) => {
                eprintln!(
                    "llmux-server: free catalog {} fetch failed, keeping the last known good set: {err}",
                    spec.id
                );
            }
        }
    }
    if changed {
        cache
            .write(cache_path)
            .map_err(|err| format!("free catalog cache write: {err}"))?;
    }
    Ok(changed)
}

/// Runs the discovery loop until the app state is dropped. The first tick
/// is immediate so a boot picks up the live catalog within seconds; each
/// later tick waits the shortest configured interval. A changed cache
/// rebuilds routing through the same path `/admin/reload` uses, so a model
/// the catalog adds or drops appears or disappears with no config edit.
pub(crate) fn spawn(state: Weak<AppState>) {
    tokio::spawn(async move {
        // A rebuild the active state rejected stays pending: the next poll
        // retries it even when the catalog itself no longer changes, so a
        // fixed cause (a malformed leg-state file, say) is all recovery
        // takes.
        let mut rebuild_pending = false;
        loop {
            let Some(app) = state.upgrade() else { return };
            let (specs, config_path) = {
                let active = app.active.load();
                (
                    active
                        .config
                        .free_catalogs
                        .iter()
                        .filter(|spec| spec.kind != FreeCatalogKind::OpenCodeZen)
                        .cloned()
                        .collect::<Vec<_>>(),
                    app.config_path.clone(),
                )
            };
            if specs.is_empty() {
                // Nothing configured: idle until a reload possibly adds a
                // catalog, which the reload wake-up reports.
                let wake = Arc::clone(&app.free_catalog_wake);
                drop(app);
                wake.notified().await;
                continue;
            }
            if let Some(path) = config_path.as_deref() {
                let cache_path = FreeCatalogCache::path_for(path);
                match poll_once(&specs, &cache_path).await {
                    Ok(true) => {
                        eprintln!("llmux-server: free catalog set changed; rebuilding routing");
                        rebuild_pending = true;
                    }
                    Ok(false) => {}
                    Err(err) => eprintln!("llmux-server: free catalog poll: {err}"),
                }
                if rebuild_pending {
                    match crate::admin::perform_reload(&app).await {
                        Ok(_) => rebuild_pending = false,
                        Err((_, err)) => {
                            eprintln!("llmux-server: free catalog rebuild rejected: {err}")
                        }
                    }
                }
            } else {
                // An embedded app without a config file cannot rebuild;
                // its startup cache overlay is all it gets.
                return;
            }
            let interval = specs
                .iter()
                .map(|spec| spec.poll_interval)
                .min()
                .unwrap_or(Duration::from_secs(3600));
            let wake = Arc::clone(&app.free_catalog_wake);
            drop(app);
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = wake.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(url: &str) -> FreeCatalogSpec {
        FreeCatalogSpec {
            id: "kilo".into(),
            kind: FreeCatalogKind::Kilo,
            catalog_url: url.into(),
            prefix: "kilo-".into(),
            provider: llmux_types::ProviderKind("kilo".into()),
            base_url: None,
            credential: None,
            shared_quota: None,
            priority: 0,
            timeout_ms: None,
            poll_interval: Duration::from_secs(3600),
        }
    }

    #[test]
    fn a_reordered_kilo_catalog_parses_to_the_same_vector() {
        let now = OffsetDateTime::now_utc();
        let entry = |id: &str| serde_json::json!({"id": id, "isFree": true});
        let forward = serde_json::json!({"data": [
            entry("a-model"), entry("b-model"), entry("c-model")
        ]});
        let reversed = serde_json::json!({"data": [
            entry("c-model"), entry("b-model"), entry("a-model")
        ]});
        let forward = parse_catalog(
            FreeCatalogKind::Kilo,
            &serde_json::to_vec(&forward).unwrap(),
            now,
        )
        .unwrap();
        let reversed = parse_catalog(
            FreeCatalogKind::Kilo,
            &serde_json::to_vec(&reversed).unwrap(),
            now,
        )
        .unwrap();
        assert_eq!(
            forward, reversed,
            "entry order in the catalog must never diff as a change"
        );
    }

    #[test]
    fn kilo_numeric_and_malformed_expiry_fail_closed() {
        let now = OffsetDateTime::now_utc();
        let entry = |expiry: Value| serde_json::json!({"id": "some-model", "isFree": true, "expiration_date": expiry});
        // A past unix epoch is expired, not absent.
        assert!(!kilo_entry_free(&entry(serde_json::json!(1_000_000)), now));
        // A future unix epoch honors the offer.
        assert!(kilo_entry_free(
            &entry(serde_json::json!(4_000_000_000i64)),
            now
        ));
        // A malformed string is ambiguous metadata, never a free pass.
        assert!(!kilo_entry_free(
            &entry(serde_json::json!("not-a-date")),
            now
        ));
        // As is a type the catalog contract does not carry.
        assert!(!kilo_entry_free(&entry(serde_json::json!([1])), now));
        // Absent and null mean no expiry.
        assert!(kilo_entry_free(&entry(Value::Null), now));
        let absent = serde_json::json!({"id": "some-model", "isFree": true});
        assert!(kilo_entry_free(&absent, now));
    }

    #[tokio::test]
    async fn a_stalled_body_times_out_the_fetch() {
        // Answers headers at once, then holds the body open forever.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n")
                        .await;
                    // Never another byte: the body stalls.
                    let _pending: Vec<u8> = Vec::new();
                    tokio::time::sleep(Duration::from_secs(600)).await;
                });
            }
        });
        let start = std::time::Instant::now();
        let result = fetch_with_timeout(
            &spec(&format!("http://127.0.0.1:{port}/models")),
            Duration::from_millis(200),
        )
        .await;
        let err = result
            .err()
            .unwrap_or_else(|| panic!("a stalled body must fail"));
        assert!(
            err.contains("timed out"),
            "the timeout must span the body: {err}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the stall must not outlive the timeout"
        );
    }

    /// The live public-package answer recorded on 2026-12-17, byte for byte.
    const ORCA_PUBLIC: &str = include_str!("../tests/fixtures/orcarouter-free-package-public.json");

    #[test]
    fn orcarouter_public_package_parses_only_flagged_free_aliases() {
        let models = parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            ORCA_PUBLIC.as_bytes(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        let ids: Vec<&str> = models
            .iter()
            .map(|model| model.upstream_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "deepseek/deepseek-v4.1-flash-1214-free",
                "z-ai/glm-5.3-flash-free"
            ],
            "only the explicit free aliases register, in canonical order"
        );
        assert!(
            models
                .iter()
                .all(|model| model.max_context.is_none() && model.expires_at.is_none()),
            "the payload states no context or end, so none is invented"
        );
    }

    #[test]
    fn orcarouter_entries_fail_closed_on_their_own() {
        let body = serde_json::json!({"success": true, "data": {"active": true, "models": [
            {"free_alias": "free/one", "is_free_tier": true},
            {"free_alias": "metered/one", "is_free_tier": false},
            {"free_alias": "unmarked/one"},
            {"free_alias": "", "is_free_tier": true},
            {"free_alias": "orcarouter/free", "is_free_tier": true},
            {"free_alias": 7, "is_free_tier": true},
        ]}});
        let models = parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            &serde_json::to_vec(&body).unwrap(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        let ids: Vec<&str> = models
            .iter()
            .map(|model| model.upstream_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["free/one"],
            "a non-free, unmarked, blank, rotating or non-string alias never registers"
        );
    }

    #[test]
    fn an_unreadable_orcarouter_answer_is_an_error() {
        for body in [
            serde_json::json!({"success": false, "data": {"active": true, "models": []}}),
            serde_json::json!({"data": {"active": true, "models": []}}),
            serde_json::json!({"success": true, "data": {"models": []}}),
            serde_json::json!({"success": true, "data": []}),
            serde_json::json!({"success": true}),
            serde_json::json!({"success": true, "data": {"active": true}}),
        ] {
            let err = parse_catalog(
                FreeCatalogKind::OrcaRouterFree,
                &serde_json::to_vec(&body).unwrap(),
                OffsetDateTime::now_utc(),
            )
            .err()
            .unwrap_or_else(|| panic!("unreadable answer must fail closed: {body}"));
            assert!(!err.is_empty());
        }
    }

    #[test]
    fn orcarouter_aliases_are_trimmed_and_deduplicated() {
        // A padded alias would register as an unusable lane: the generated
        // name keeps the padding, and the request model becomes that padded
        // string. A repeated alias is the same lane twice.
        let body = serde_json::json!({"success": true, "data": {"active": true, "models": [
            {"free_alias": "  free/one  ", "is_free_tier": true},
            {"free_alias": "   ", "is_free_tier": true},
            {"free_alias": "free/two", "is_free_tier": true},
            {"free_alias": "free/two", "is_free_tier": true},
        ]}});
        let models = parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            &serde_json::to_vec(&body).unwrap(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        let ids: Vec<&str> = models
            .iter()
            .map(|model| model.upstream_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["free/one", "free/two"],
            "a padded or repeated alias must register once, under its trimmed name"
        );
    }

    /// One entry that satisfies every free signal, so a test varies only the
    /// field it inspects.
    fn orca_entry(alias: &str) -> Value {
        serde_json::json!({"free_alias": alias, "is_free_tier": true})
    }

    fn orca_body(claim_end: Value, entries: Value) -> Value {
        serde_json::json!({"success": true, "data": {
            "active": true, "claim_end": claim_end, "models": entries
        }})
    }

    fn orca_parsed(body: &Value, now: OffsetDateTime) -> Vec<CachedFreeModel> {
        parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            &serde_json::to_vec(body).unwrap(),
            now,
        )
        .unwrap()
    }

    #[test]
    fn orcarouter_claim_end_becomes_the_leg_expiry() {
        let now = OffsetDateTime::now_utc();
        // 1_900_000_000 is 2030-03-17T17:46:40Z: a stated end must become the
        // lane's own instant, not a date the parser rounds.
        let models = orca_parsed(
            &orca_body(json!(1_900_000_000i64), json!([orca_entry("free/one")])),
            now,
        );
        assert_eq!(models.len(), 1, "the package is open and the alias is free");
        assert_eq!(
            models[0].expires_at.as_deref(),
            Some("2030-03-17T17:46:40Z"),
            "the catalog's claim_end must ride on the discovered lane as RFC 3339"
        );
    }

    #[test]
    fn orcarouter_a_zero_null_or_absent_claim_end_states_no_end() {
        let now = OffsetDateTime::now_utc();
        // The live 2026-12-17 answer states claim_end 0, so zero means "no
        // end stated", never "expired at the epoch".
        for body in [
            orca_body(json!(0), json!([orca_entry("free/one")])),
            orca_body(Value::Null, json!([orca_entry("free/one")])),
            json!({"success": true, "data": {
                "active": true, "models": [orca_entry("free/one")]
            }}),
        ] {
            let models = orca_parsed(&body, now);
            assert_eq!(models.len(), 1, "no end stated registers the lane: {body}");
            assert!(
                models[0].expires_at.is_none(),
                "no end stated invents no expiry: {body}"
            );
        }
    }

    #[test]
    fn orcarouter_a_past_negative_or_unreadable_claim_end_registers_nothing() {
        let now = OffsetDateTime::now_utc();
        // The end is the package's, not an entry's: an expired or ambiguous
        // end leaves the whole package with nothing to offer, so lanes the
        // catalog no longer backs also leave routing.
        for claim_end in [
            json!(1_000_000i64),
            json!(-1),
            json!(-1_000_000_000i64),
            json!(1.5),
            json!("2030-01-01T00:00:00Z"),
            json!(true),
            json!({"epoch": 1_900_000_000i64}),
            json!([1_900_000_000i64]),
        ] {
            let models = orca_parsed(
                &orca_body(claim_end.clone(), json!([orca_entry("free/one")])),
                now,
            );
            assert!(
                models.is_empty(),
                "an expired, negative or unreadable claim_end must register nothing: {claim_end}"
            );
        }
    }

    #[test]
    fn orcarouter_caps_land_on_the_discovered_entry() {
        let now = OffsetDateTime::now_utc();
        let models = orca_parsed(
            &orca_body(
                json!(0),
                json!([{
                    "free_alias": "free/capped",
                    "is_free_tier": true,
                    "minute_limit": 10,
                    "daily_limit": 500
                }]),
            ),
            now,
        );
        assert_eq!(
            models[0].minute_limit,
            Some(10),
            "the catalog's minute cap must be carried, not dropped"
        );
        assert_eq!(
            models[0].daily_limit,
            Some(500),
            "the catalog's daily cap must be carried, not dropped"
        );
    }

    #[test]
    fn orcarouter_zero_caps_parse_as_unstated() {
        let models = parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            ORCA_PUBLIC.as_bytes(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert!(
            models
                .iter()
                .all(|model| model.minute_limit.is_none() && model.daily_limit.is_none()),
            "the live answer states 0 for both caps, which means no cap stated"
        );
    }

    #[test]
    fn orcarouter_an_unreadable_cap_skips_only_that_entry() {
        let now = OffsetDateTime::now_utc();
        let models = orca_parsed(
            &orca_body(
                json!(0),
                json!([
                    {"free_alias": "free/string-cap", "is_free_tier": true, "daily_limit": "500"},
                    {"free_alias": "free/negative-cap", "is_free_tier": true, "minute_limit": -1},
                    {"free_alias": "free/fraction-cap", "is_free_tier": true, "daily_limit": 1.5},
                    {"free_alias": "free/bool-cap", "is_free_tier": true, "minute_limit": true},
                    // An explicit null is the shape the cache itself uses for
                    // "no cap", so it reads as unstated, not unreadable.
                    {"free_alias": "free/null-cap", "is_free_tier": true, "daily_limit": null},
                    {"free_alias": "free/ok", "is_free_tier": true, "minute_limit": 10, "daily_limit": 0},
                ]),
            ),
            now,
        );
        let ids: Vec<&str> = models
            .iter()
            .map(|model| model.upstream_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["free/null-cap", "free/ok"],
            "an unreadable cap excludes its entry, never a fallback to unlimited"
        );
        assert_eq!(models[0].minute_limit, None, "a null cap states no cap");
        assert_eq!(models[1].minute_limit, Some(10));
        assert_eq!(
            models[1].daily_limit, None,
            "a sibling's stated zero is still no cap stated"
        );
    }

    #[test]
    fn orcarouter_duplicate_rows_state_the_smallest_cap_in_either_order() {
        // Two rows name the same trimmed alias with different caps. The package
        // cannot promise more than its tightest row states, so the smallest
        // stated positive count wins per counter; a row stating 0 states no
        // cap and never narrows a sibling. The answer must not depend on the
        // order the catalog lists the rows in.
        let wide = serde_json::json!({
            "free_alias": "free/dup",
            "is_free_tier": true,
            "minute_limit": 50,
            "daily_limit": 50
        });
        let narrow = serde_json::json!({
            "free_alias": "  free/dup  ",
            "is_free_tier": true,
            "minute_limit": 10,
            "daily_limit": 0
        });
        for rows in [
            [wide.clone(), narrow.clone()],
            [narrow.clone(), wide.clone()],
        ] {
            let models = orca_parsed(&orca_body(json!(0), json!(rows)), OffsetDateTime::now_utc());
            assert_eq!(
                models.len(),
                1,
                "a padded duplicate is the same lane, registered once"
            );
            assert_eq!(models[0].upstream_id, "free/dup");
            assert_eq!(
                models[0].minute_limit,
                Some(10),
                "50 and 10 state 10, whichever row comes first"
            );
            assert_eq!(
                models[0].daily_limit,
                Some(50),
                "0 and 50 state 50: a stated 0 never narrows a sibling"
            );
        }
        // Two rows that both state 0 state no cap at all, in either order.
        let zero = serde_json::json!({
            "free_alias": "free/zero",
            "is_free_tier": true,
            "minute_limit": 0,
            "daily_limit": 0
        });
        let models = orca_parsed(
            &orca_body(json!(0), json!([zero.clone(), zero])),
            OffsetDateTime::now_utc(),
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].minute_limit, None, "0 + 0 states no minute cap");
        assert_eq!(models[0].daily_limit, None, "0 + 0 states no daily cap");
    }

    #[test]
    fn orcarouter_an_unreadable_duplicate_cap_registers_nothing_for_that_alias() {
        // One readable row must not launder an unreadable duplicate: the alias
        // then states a cap the parser cannot read, so registering it would
        // trade an ambiguous cap for an unlimited lane. A sibling alias with
        // only readable rows still registers.
        let good = serde_json::json!({
            "free_alias": "free/dup",
            "is_free_tier": true,
            "daily_limit": 50
        });
        let sibling = serde_json::json!({
            "free_alias": "free/ok",
            "is_free_tier": true,
            "daily_limit": 7
        });
        for bad in [
            json!("50"),
            json!(-1),
            json!(-1_000_000_000i64),
            json!(1.5),
            json!(true),
            json!({"count": 50}),
            json!([50]),
        ] {
            for duplicate in [true, false] {
                let bad_row = serde_json::json!({
                    "free_alias": "free/dup",
                    "is_free_tier": true,
                    "daily_limit": bad.clone()
                });
                let rows = if duplicate {
                    json!([good.clone(), bad_row, sibling.clone()])
                } else {
                    json!([bad_row, good.clone(), sibling.clone()])
                };
                let models = orca_parsed(&orca_body(json!(0), rows), OffsetDateTime::now_utc());
                let ids: Vec<&str> = models
                    .iter()
                    .map(|model| model.upstream_id.as_str())
                    .collect();
                assert_eq!(
                    ids,
                    ["free/ok"],
                    "an unreadable cap on any row removes the alias, whatever the order: {bad} duplicate={duplicate}"
                );
            }
        }
    }

    #[test]
    fn a_closed_orcarouter_package_parses_to_no_models() {
        let body = serde_json::json!({"success": true, "data": {"active": false, "models": [
            {"free_alias": "free/one", "is_free_tier": true}
        ]}});
        let models = parse_catalog(
            FreeCatalogKind::OrcaRouterFree,
            &serde_json::to_vec(&body).unwrap(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert!(
            models.is_empty(),
            "a closed package offers nothing, so its lanes leave routing"
        );
    }
}
