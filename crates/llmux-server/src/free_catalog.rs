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
    match entry.get("expiration_date").and_then(Value::as_str) {
        None => true,
        Some(stamp) => match parse_expiry(stamp) {
            Some(end) => end > now,
            None => false,
        },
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
            let expires_at = entry
                .get("expiration_date")
                .and_then(Value::as_str)
                .and_then(|stamp| parse_expiry(stamp).and_then(|end| end.format(&Rfc3339).ok()));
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
    if !body.get("data").is_some_and(Value::is_array) {
        return Err("catalog answer has no data array".to_owned());
    }
    Ok(match kind {
        FreeCatalogKind::OpenCodeZen => zen_models(&body),
        FreeCatalogKind::Kilo => kilo_models(&body, now),
    })
}

/// GET one catalog. No credential: the free catalogs are the providers'
/// public metadata, and a key here could only leak one.
async fn fetch(spec: &FreeCatalogSpec) -> Result<Vec<CachedFreeModel>, String> {
    let uri: http::Uri = spec
        .catalog_url
        .parse()
        .map_err(|_| "catalog_url does not parse".to_owned())?;
    let request = http::Request::get(uri)
        .body(Full::new(axum::body::Bytes::new()))
        .map_err(|err| err.to_string())?;
    // The timeout spans the body too: headers that arrive fast and a body
    // that stalls must not block every later catalog and poll forever.
    let answer = tokio::time::timeout(FETCH_TIMEOUT, async move {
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
