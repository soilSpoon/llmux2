//! Runtime free-model catalog discovery. Each `[[free_catalogs]]` entry
//! names a provider catalog whose own metadata marks free models; this loop
//! polls it, keeps only entries whose free signal is explicit (fail closed:
//! a missing or ambiguous price or flag never registers), persists the
//! result as the last-known-good cache the config loader reads, and rebuilds
//! the active routing state when the set changes. A fetch or parse failure
//! changes nothing: the cache stays and traffic is never disrupted.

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

/// The zero-price test of one OpenCode Zen catalog entry. Free means chat
/// typed with an explicit zero input and output price; any cache price the
/// entry states must be zero too. Missing fields are never free.
fn zen_entry_free(entry: &Value) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("chat") {
        return false;
    }
    let zero = |value: Option<&Value>| value.and_then(Value::as_f64) == Some(0.0);
    let text = entry.get("cost").and_then(|cost| cost.get("text"));
    let input = text.and_then(|text| text.get("input"));
    let output = text.and_then(|text| text.get("output"));
    fn price_of(side: Option<&Value>) -> Option<&Value> {
        side.and_then(|side| side.get("price"))
    }
    if !zero(price_of(input)) || !zero(price_of(output)) {
        return false;
    }
    // A cache price the entry carries must be zero as well; an absent cache
    // object or field is the provider omitting a zero value, as its free
    // lanes today show.
    if let Some(cache) = input.and_then(|input| input.get("cache")) {
        // A cache value that is not an object (and not an explicit null)
        // is malformed metadata: it can never read as absent.
        if !cache.is_null() && !cache.is_object() {
            return false;
        }
        for field in ["read", "write"] {
            // A stated price must be a readable zero: a nonzero price is
            // not free, and a present value that does not parse is
            // ambiguous metadata, which never registers.
            if let Some(price) = cache.get(field) {
                if price.as_f64() != Some(0.0) {
                    return false;
                }
            }
        }
    }
    true
}

/// One catalog entry to a cached free model, fail closed: nothing without
/// an explicit free signal and a usable id is ever returned.
fn zen_models(body: &Value) -> Vec<CachedFreeModel> {
    entries(body)
        .filter(|entry| zen_entry_free(entry))
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_str)?;
            if id.is_empty() {
                return None;
            }
            let max_context = entry
                .get("limit")
                .and_then(|limit| limit.get("context"))
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            Some(CachedFreeModel {
                upstream_id: id.to_owned(),
                max_context,
                expires_at: None,
            })
        })
        .collect()
}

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

/// The anonymous package answer to its free aliases, fail closed. Unlike the
/// OpenCode and Kilo list shapes, `data` is an object: `success` must say the
/// answer is a success, `active` must be stated (an inactive package is a
/// well-formed empty set that drops lanes), and `models` must be a list.
/// Each alias registers once, under its trimmed name. The payload states no
/// context or end for these aliases, so none is invented: `max_context` and
/// `expires_at` stay absent.
fn orca_models(body: &Value) -> Result<Vec<CachedFreeModel>, String> {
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
    let mut seen = std::collections::HashSet::new();
    Ok(models
        .iter()
        .filter_map(orca_free_alias)
        .filter(|alias| seen.insert(*alias))
        .map(|alias| CachedFreeModel {
            upstream_id: alias.to_owned(),
            max_context: None,
            expires_at: None,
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
            require_data_array(&body)?;
            zen_models(&body)
        }
        FreeCatalogKind::Kilo => {
            require_data_array(&body)?;
            kilo_models(&body, now)
        }
        FreeCatalogKind::OrcaRouterFree => orca_models(&body)?,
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
                    active.config.free_catalogs.to_vec(),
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

    fn spec(url: &str) -> FreeCatalogSpec {
        FreeCatalogSpec {
            id: "zen".into(),
            kind: FreeCatalogKind::OpenCodeZen,
            catalog_url: url.into(),
            prefix: "opencode-".into(),
            provider: llmux_types::ProviderKind("opencode".into()),
            base_url: None,
            credential: None,
            shared_quota: None,
            priority: 0,
            timeout_ms: None,
            poll_interval: Duration::from_secs(3600),
        }
    }

    #[test]
    fn a_reordered_catalog_parses_to_the_same_vector() {
        let now = OffsetDateTime::now_utc();
        let entry = |id: &str| {
            serde_json::json!({"id": id, "type": "chat", "cost": {"text": {
                "input": {"price": 0.0}, "output": {"price": 0.0}}}})
        };
        let forward =
            serde_json::json!({"data": [entry("a-model"), entry("b-model"), entry("c-model")]});
        let reversed =
            serde_json::json!({"data": [entry("c-model"), entry("b-model"), entry("a-model")]});
        let forward = parse_catalog(
            FreeCatalogKind::OpenCodeZen,
            serde_json::to_string(&forward).unwrap().as_bytes(),
            now,
        )
        .unwrap();
        let reversed = parse_catalog(
            FreeCatalogKind::OpenCodeZen,
            serde_json::to_string(&reversed).unwrap().as_bytes(),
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
