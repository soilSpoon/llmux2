//! Per-provider discovery adapters: one fixture per provider, the free set
//! each provider's own signal yields, and `unknown` wherever the signal is
//! missing or the response is not the shape the adapter knows.

use llmux_import::discovery::{self, AdapterKind, CatalogVerdict, ProviderAdapter};
use serde_json::{json, Value};

const PROVIDERS: [&str; 11] = [
    "openrouter",
    "kilo",
    "apinex",
    "respan",
    "orcarouter",
    "iteracompute",
    "cantrust",
    "runcrate",
    "numes",
    "kenari",
    "100milionseek",
];

fn catalog(provider: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/discovery/{provider}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
        .unwrap_or_else(|e| panic!("{path}: not JSON: {e}"))
}

fn adapter(provider: &str) -> discovery::ProviderAdapter {
    discovery::provider_table()
        .get(provider)
        .cloned()
        .unwrap_or_else(|| panic!("no adapter for {provider}"))
}

fn rows(provider: &str) -> Vec<discovery::CatalogRow> {
    discovery::classify_catalog(&catalog(provider), &adapter(provider))
}

fn free_ids(provider: &str) -> Vec<String> {
    rows(provider)
        .into_iter()
        .filter(|row| row.verdict == CatalogVerdict::Free)
        .map(|row| row.id)
        .collect()
}

fn id_list(ids: &[String]) -> Vec<&str> {
    ids.iter().map(String::as_str).collect()
}

fn row<'a>(rows: &'a [discovery::CatalogRow], id: &str) -> &'a discovery::CatalogRow {
    rows.iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("no row for {id}: {rows:?}"))
}

/// Classify one Kenari row without serializing its pricing through
/// `serde_json::json!`: the raw decimal exponent spelling is the behavior
/// under test.
fn kenari_verdict_for_raw_pricing(pricing: &str) -> CatalogVerdict {
    let body = format!(r#"{{"data":[{{"id":"scalar-price-model","pricing":{pricing}}}]}}"#);
    let body: Value = serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("raw catalog must be valid JSON: {error}\n{body}"));
    let rows = discovery::classify_catalog(&body, &adapter("kenari"));
    assert_eq!(rows.len(), 1, "{body}");
    rows[0].verdict
}

fn runcrate_1017_row() -> Value {
    catalog("runcrate-1017-20261212")["data"][0].clone()
}

fn runcrate_zero_price_row() -> Value {
    let mut row = runcrate_1017_row();
    let pricing = row["pricing"].as_object_mut().unwrap();
    pricing.insert("prompt".into(), json!("0"));
    pricing.insert("completion".into(), json!("0"));
    pricing.insert("input".into(), json!(0));
    pricing.insert("output".into(), json!(0));
    row
}

fn runcrate_row_without_price(field: &str) -> Value {
    let mut row = runcrate_zero_price_row();
    row["pricing"].as_object_mut().unwrap().remove(field);
    row
}

fn runcrate_row_with_price(field: &str, value: Value) -> Value {
    let mut row = runcrate_zero_price_row();
    row["pricing"]
        .as_object_mut()
        .unwrap()
        .insert(field.into(), value);
    row
}

/// Classify one markerless 1017 row without serializing its pricing through
/// `serde_json::json!`: the raw decimal exponent spelling is the behavior
/// under test.
fn runcrate_verdict_for_raw_pricing(pricing: &str) -> CatalogVerdict {
    let body = format!(
        r#"{{"data":[{{"id":"deepseek-ai/DeepSeek-V4.1-Flash-1017","pricing":{pricing}}}]}}"#
    );
    let body: Value = serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("raw catalog must be valid JSON: {error}\n{body}"));
    let rows = discovery::classify_catalog(&body, &adapter("runcrate"));
    assert_eq!(rows.len(), 1, "{body}");
    rows[0].verdict
}

#[test]
fn provider_table_covers_every_connected_provider() {
    for provider in PROVIDERS {
        adapter(provider);
    }
    // The quota multiplier discounts the free daily quota; it is not a
    // per-model free signal, so metadata alone can never say `free`.
    assert_eq!(
        adapter("100milionseek").kind,
        AdapterKind::AccountDailyQuota
    );
}

#[test]
fn openrouter_free_ids_come_from_the_free_suffix_not_from_price() {
    // `openrouter/free` is priced 0 but is not a `:free` model. The 12
    // `:free` ids are the catalog of 2026-12-04 (WO-SUPPLY-REPAIR): every
    // one rises as a free candidate from the suffix alone.
    assert_eq!(
        id_list(&free_ids("openrouter")),
        [
            "google/gemma-4-31b-it:free",
            "nvidia/nemotron-3.5-super-vl:free",
            "google/gemma-4-26b-a4b-it:free",
            "nvidia/nemotron-3.5-lightning:free",
            "nvidia/nemotron-3-ultra-550b-a55b:free",
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free",
            "baidu/ernie-5.5-flash-preview:free",
            "liquid/lfm-3-1.7b:free",
            "particle-ai/particle-1:free",
            "recursive/flint-v1.1:free",
            "~recursive/flint-latest:free",
            "scaledown/toolcall:free",
        ]
    );
}

#[test]
fn orcarouter_free_ids_require_the_free_suffix() {
    // An embedding model and a zero-priced non-free row are not free chat.
    assert_eq!(
        id_list(&free_ids("orcarouter")),
        [
            "deepseek/deepseek-v4-flash-free",
            "deepseek/deepseek-v4.1-flash-free",
            "tencent/hy3-free"
        ]
    );
}

#[test]
fn numes_uses_the_shared_openrouter_compatible_adapter() {
    assert_eq!(id_list(&free_ids("numes")), ["ergo-1.0:free"]);
}

#[test]
fn kilo_is_free_flag_yields_free_ids_and_keeps_expiry() {
    assert_eq!(
        id_list(&free_ids("kilo")),
        [
            "recursive/flint-v1.1:free",
            "nvidia/nemotron-3.5-lightning:free",
            "kilo-auto/free"
        ]
    );
    let kilo_rows = rows("kilo");
    let glm = row(&kilo_rows, "z-ai/glm-4.5");
    assert_eq!(glm.verdict, CatalogVerdict::Billed);
}

/// The adapter path reads the free end date through the one parser, so a
/// catalog date becomes the same instant and source field the Experlabs
/// path reports, and a bare day means 00:00 UTC that day.
#[test]
fn adapter_rows_read_free_until_through_the_one_parser() {
    let kilo_rows = rows("kilo");
    let glm = row(&kilo_rows, "z-ai/glm-4.5");
    let expected = discovery::free_until_from_metadata(&json!({
        "id": "z-ai/glm-4.5",
        "expiration_date": "2026-12-31",
    }))
    .expect("the fixture date parses");
    assert_eq!(glm.free_until, Some(expected.free_until));
    assert_eq!(glm.free_until_source, Some("expiration_date"));
    assert_eq!(
        glm.free_until,
        Some(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_798_675_200))
    );
    // A billed row keeps its date too: the offer's end is metadata, not a
    // free verdict.
    let no_date = row(&kilo_rows, "recursive/flint-v1.1:free");
    assert_eq!(
        (no_date.free_until, no_date.free_until_source),
        (None, None)
    );
    // A promo end under `pricing` is read on this path as well.
    let promo = discovery::classify_catalog(
        &json!({"data": [{"id": "m", "isFree": true, "pricing": {"promo_ends_at": "2026-12-11"}}]}),
        &adapter("kilo"),
    );
    assert_eq!(promo[0].free_until_source, Some("pricing.promo_ends_at"));
}

#[test]
fn runcrate_free_tier_yields_free_ids_and_a_paused_allowance_does_not() {
    assert_eq!(
        id_list(&free_ids("runcrate")),
        [
            "zai-org/GLM-5.3",
            "openai/gpt-oss-120b",
            "deepseek-ai/DeepSeek-V4.1-Flash-1017"
        ]
    );
    assert_eq!(
        row(&rows("runcrate"), "zai-org/paused-example").verdict,
        CatalogVerdict::Billed
    );
}

/// The 2026-12-12 Runcrate catalog dropped the `free_tier` marker and kept
/// a positive price on the same 1017 id. A free leg on that id must read
/// `billed` so the overlay parks it; `unknown` would leave it serving.
#[test]
fn runcrate_absent_free_tier_marker_is_billed_at_a_positive_price() {
    let rows = discovery::classify_catalog(
        &json!({"data": [runcrate_1017_row()]}),
        &adapter("runcrate"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Billed);
}

/// Both price pairs at zero without the marker is the free offer returning:
/// the same fact the overlay revives a `paid_now` park on.
#[test]
fn runcrate_absent_free_tier_marker_is_free_at_a_zero_price() {
    let rows = discovery::classify_catalog(
        &json!({"data": [runcrate_zero_price_row()]}),
        &adapter("runcrate"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Free);
}

/// An incomplete catalog is not price evidence: the leg keeps its state.
#[test]
fn runcrate_absent_free_tier_marker_is_unknown_without_both_prices() {
    for row in [
        json!({"id": "deepseek-ai/DeepSeek-V4.1-Flash-1017"}),
        json!({"id": "deepseek-ai/DeepSeek-V4.1-Flash-1017", "pricing": {}}),
        runcrate_row_without_price("input"),
        runcrate_row_without_price("output"),
        runcrate_row_without_price("prompt"),
        runcrate_row_without_price("completion"),
    ] {
        let rows = discovery::classify_catalog(&json!({"data": [row]}), &adapter("runcrate"));
        assert_eq!(rows.len(), 1, "{row}");
        assert_eq!(rows[0].verdict, CatalogVerdict::Unknown, "{row}");
    }
}

/// Invalid prices are not evidence of a free recovery or of billing: the leg
/// keeps its state until the catalog carries a finite nonnegative pair.
#[test]
fn runcrate_bad_price_evidence_is_unknown_not_free_recovery() {
    for (case, row) in [
        ("missing numeric input", runcrate_row_without_price("input")),
        (
            "missing token completion",
            runcrate_row_without_price("completion"),
        ),
        (
            "unparseable numeric input",
            runcrate_row_with_price("input", json!("abc")),
        ),
        (
            "unparseable token prompt",
            runcrate_row_with_price("prompt", json!("abc")),
        ),
        (
            "negative numeric output",
            runcrate_row_with_price("output", json!(-0.1)),
        ),
        (
            "negative token completion",
            runcrate_row_with_price("completion", json!("-0.0000001")),
        ),
        (
            "NaN token prompt",
            runcrate_row_with_price("prompt", json!("NaN")),
        ),
        (
            "non-finite numeric input",
            runcrate_row_with_price("input", json!("1e999")),
        ),
    ] {
        let rows = discovery::classify_catalog(&json!({"data": [row]}), &adapter("runcrate"));
        assert_eq!(rows.len(), 1, "{case}: {row}");
        assert_eq!(rows[0].verdict, CatalogVerdict::Unknown, "{case}: {row}");
    }
}

/// A decimal exponent too small for binary `f64` is still the nonzero price
/// the catalog published. These rows exercise the string fields, whose spelling
/// survives JSON parsing; the loopback scan test covers numeric fields at the
/// catalog boundary. Positive tiny values are billing evidence, negative tiny
/// values are invalid, and only a mantissa of zero is free-price evidence.
#[test]
fn runcrate_tiny_decimal_exponent_prices_keep_their_sign() {
    let cases = [
        (
            "tiny positive string prompt",
            r#"{"input":0,"output":0,"prompt":"1e-999","completion":"0"}"#,
            CatalogVerdict::Billed,
        ),
        (
            "tiny positive string completion",
            r#"{"input":0,"output":0,"prompt":"0","completion":"1e-324"}"#,
            CatalogVerdict::Billed,
        ),
        (
            "tiny negative string prompt",
            r#"{"input":0,"output":0,"prompt":"-1e-999","completion":"0"}"#,
            CatalogVerdict::Unknown,
        ),
        (
            "tiny negative string completion",
            r#"{"input":0,"output":0,"prompt":"0","completion":"-1e-324"}"#,
            CatalogVerdict::Unknown,
        ),
        (
            "true decimal zero control",
            r#"{"input":0,"output":-0,"prompt":"0e999","completion":"-0.0"}"#,
            CatalogVerdict::Free,
        ),
        (
            "overflowing string control",
            r#"{"input":0,"output":0,"prompt":"1e999","completion":"0"}"#,
            CatalogVerdict::Unknown,
        ),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(name, pricing, expected)| {
            let actual = runcrate_verdict_for_raw_pricing(pricing);
            (actual != *expected)
                .then(|| format!("{name}: verdict={actual:?} expected={expected:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The shared permissive zero reader uses the same decimal-sign rule for a
/// quoted price. Numeric catalog spellings are covered at the scan boundary.
#[test]
fn shared_zero_reader_treats_tiny_decimal_exponents_as_nonzero() {
    let body: Value = serde_json::from_str(
        r#"{"data":[{"id":"tiny","pricing":{"input_cost":"1e-999","output_cost":0}}]}"#,
    )
    .unwrap();
    let rows = discovery::classify_catalog(&body, &adapter("respan"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Billed);
}

/// The provider publishes per-million prices as JSON numbers and per-token
/// prices as JSON strings. A field of the other JSON type is not the price
/// the provider meant, so the markerless row carries no evidence: `unknown`,
/// never `free` or `billed`, and the leg keeps its state.
#[test]
fn runcrate_markerless_wrong_price_type_is_unknown() {
    for (case, row) in [
        (
            "review example: numeric per-token prompt",
            json!({"id": "deepseek-ai/DeepSeek-V4.1-Flash-1017", "pricing": {"input": 0, "output": 0, "prompt": 0, "completion": "0"}}),
        ),
        (
            "quoted per-million input",
            runcrate_row_with_price("input", json!("0")),
        ),
        (
            "quoted positive per-million input",
            runcrate_row_with_price("input", json!("0.1029")),
        ),
        (
            "quoted per-million output",
            runcrate_row_with_price("output", json!("0")),
        ),
        (
            "quoted positive per-million output",
            runcrate_row_with_price("output", json!("0.3087")),
        ),
        (
            "numeric per-token prompt",
            runcrate_row_with_price("prompt", json!(0)),
        ),
        (
            "numeric positive per-token prompt",
            runcrate_row_with_price("prompt", json!(0.0000001029)),
        ),
        (
            "numeric per-token completion",
            runcrate_row_with_price("completion", json!(0)),
        ),
        (
            "numeric positive per-token completion",
            runcrate_row_with_price("completion", json!(0.0000003087)),
        ),
    ] {
        let rows = discovery::classify_catalog(&json!({"data": [row]}), &adapter("runcrate"));
        assert_eq!(rows.len(), 1, "{case}");
        assert_eq!(rows[0].verdict, CatalogVerdict::Unknown, "{case}");
    }
}

/// The real 1017 row keeps the provider's JSON types: numbers per million,
/// strings per token. A test that built its row from another type would stay
/// green while the live shape changed under it.
#[test]
fn runcrate_1017_fixture_keeps_the_provider_json_types() {
    let row = runcrate_1017_row();
    let pricing = &row["pricing"];
    assert!(pricing["input"].is_number(), "{pricing}");
    assert!(pricing["output"].is_number(), "{pricing}");
    assert!(pricing["prompt"].is_string(), "{pricing}");
    assert!(pricing["completion"].is_string(), "{pricing}");
    assert_eq!(pricing["input"], json!(0.1029));
    assert_eq!(pricing["output"], json!(0.3087));
    assert_eq!(pricing["prompt"], json!("0.0000001029"));
    assert_eq!(pricing["completion"], json!("0.0000003087"));
}

/// A present marker decides before the price spellings are read, so a
/// wrong-typed price does not erase the provider's own free marker.
#[test]
fn runcrate_free_tier_marker_wins_over_wrong_typed_prices() {
    let mut row = runcrate_1017_row();
    row.as_object_mut()
        .unwrap()
        .insert("free_tier".into(), json!(true));
    row.as_object_mut()
        .unwrap()
        .insert("free_allowance".into(), json!({"paused": false}));
    row["pricing"]
        .as_object_mut()
        .unwrap()
        .insert("input".into(), json!("0"));
    let rows = discovery::classify_catalog(&json!({"data": [row]}), &adapter("runcrate"));
    assert_eq!(rows[0].verdict, CatalogVerdict::Free);
}

/// The shared zero reader stays permissive for every other adapter: their
/// catalogs publish the same value as a number or a string.
#[test]
fn shared_zero_reader_accepts_a_quoted_zero_for_other_adapters() {
    let rows = discovery::classify_catalog(
        &json!({"data": [{"id": "quoted-zero", "pricing": {"input_cost": "0", "output_cost": "0"}}]}),
        &adapter("respan"),
    );
    assert_eq!(rows[0].verdict, CatalogVerdict::Free);
}

/// A marker of the wrong type stays `unknown` even when pricing exists:
/// only a boolean marker is `free_tier` evidence.
#[test]
fn runcrate_malformed_free_tier_is_unknown_even_with_prices() {
    let mut row = runcrate_zero_price_row();
    row.as_object_mut()
        .unwrap()
        .insert("free_tier".into(), json!("true"));
    let rows = discovery::classify_catalog(&json!({"data": [row]}), &adapter("runcrate"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Unknown);
}

#[test]
fn respan_free_requires_both_costs_zero() {
    assert_eq!(
        id_list(&free_ids("respan")),
        ["glm-4.7-flash", "gemma-4-31b-it", "span-01-free"]
    );
    // output_cost 0 with a positive input_cost is not free.
    assert_eq!(
        row(&rows("respan"), "gpt-6-luna-decisions").verdict,
        CatalogVerdict::Billed
    );
}

#[test]
fn cantrust_tier_free_yields_free_ids_and_marks_paid_billed() {
    let rows = rows("cantrust");
    let free: Vec<&str> = rows
        .iter()
        .filter(|row| row.verdict == CatalogVerdict::Free)
        .map(|row| row.id.as_str())
        .collect();
    // The provider's signal is `tier` alone; image models are free too.
    // Whether a free id is a chat model is an adoption decision, not a
    // free-signal one.
    assert_eq!(
        free,
        [
            "deepseek/deepseek-v4.1-flash",
            "tencent/hy3",
            "bytedance-seed/seedream-5-0-flash",
            "anthropic/claude-haiku-5.5"
        ]
    );
    assert_eq!(
        row(&rows, "anthropic/claude-haiku-4.5").verdict,
        CatalogVerdict::Billed
    );
}

/// WO-SUPPLY-REPAIR (CanTrust claude-haiku-5.5): the model is on the
/// provider's free tier and not yet wired. Discovery must offer it as a
/// free adoption candidate (red: no free leg; green: the candidate row),
/// so the import can raise it without a code change. The known-tier table
/// pins only fable-5.1 and haiku-4.5 as billed; this id is not pinned.
#[test]
fn cantrust_claude_haiku_5_5_is_a_free_adoption_candidate() {
    let unwired = discovery::with_adoption_state(rows("cantrust"), &[]);
    let candidate = row(&unwired, "anthropic/claude-haiku-5.5");
    assert_eq!(candidate.verdict, CatalogVerdict::Free);
    assert!(
        candidate.adoption_candidate,
        "not wired yet: offered for adoption"
    );
    // Once wired, the same row is free and no longer a candidate.
    let wired = ["anthropic/claude-haiku-5.5".to_string()];
    let adopted = discovery::with_adoption_state(rows("cantrust"), &wired);
    assert!(!row(&adopted, "anthropic/claude-haiku-5.5").adoption_candidate);
}

/// WO-SUPPLY-REPAIR (Iteracompute general rule): the provider is off now
/// because no model is free. Discovery keeps reading the list whatever the
/// credential's state, so a model that turns `is_free = true` is a free
/// candidate on the next run and the import can raise it without a code
/// change; the real catalog (every `is_free` false) yields none.
#[test]
fn iteracompute_is_free_true_is_a_free_candidate_and_the_real_catalog_yields_none() {
    let mut body = catalog("iteracompute");
    let free_id = {
        let entries = body["data"].as_array_mut().unwrap();
        entries[0]["is_free"] = json!(true);
        entries[0]["id"].as_str().unwrap().to_string()
    };
    let rows = discovery::classify_catalog(&body, &adapter("iteracompute"));
    let free: Vec<&str> = rows
        .iter()
        .filter(|row| row.verdict == CatalogVerdict::Free)
        .map(|row| row.id.as_str())
        .collect();
    assert_eq!(free, vec![free_id.as_str()]);
    let candidates = discovery::with_adoption_state(rows, &[]);
    assert!(candidates
        .iter()
        .any(|row| row.id == free_id && row.adoption_candidate));
}

#[test]
fn apinex_free_excludes_subscription_only_and_non_chat_rows() {
    let free = free_ids("apinex");
    assert_eq!(
        id_list(&free),
        [
            "free/glm-5.3-flash",
            "free/glm-5.3",
            "free/deepseek-v4.1-flash",
            "free/deepseek-v4-flash-0731",
            "free/deepseek-v4-pro-0813",
            "free/glm-5.3-flashx",
            "free/gemini-4-hydrogen",
            "free/qwen-3.8-max",
            "free/minimax-m3.1-flash",
            "free/gpt-6-luna",
        ]
    );
    // `free/hy4-flash` is subscription-only (allowFree=false) and
    // `free/drex-v2.0` is a Decision model that chat completions reject.
    for not_free in ["free/hy4-flash", "free/drex-v2.0", "gemini-4-hydrogen"] {
        assert!(
            !free.iter().any(|id| id == not_free),
            "{not_free} in {free:?}"
        );
    }
}

#[test]
fn iteracompute_null_is_free_is_unknown_not_free() {
    assert!(free_ids("iteracompute").is_empty());
    assert_eq!(
        row(&rows("iteracompute"), "minimax/MiniMax-H3-Max").verdict,
        CatalogVerdict::Unknown
    );
}

#[test]
fn kenari_catalog_url_is_the_v1_models_endpoint() {
    assert_eq!(adapter("kenari").url, "https://kenari.id/v1/models");
}

#[test]
fn kenari_real_catalog_yields_rows_and_free_ids() {
    let rows = rows("kenari");
    assert_eq!(rows.len(), 4, "got {rows:?}");
    assert_eq!(id_list(&free_ids("kenari")), ["beam-1-0-contributor:free"]);
    for paid in ["claude-fable-5", "claude-haiku-5-5", "claude-opus-4-7"] {
        assert_eq!(row(&rows, paid).verdict, CatalogVerdict::Billed);
    }
}

#[test]
fn kenari_price_fields_can_veto_free_but_never_create_free() {
    let cases = [
        (
            "positive-input",
            json!({"data": [{"id": "positive-input", "pricing": {"free": true, "input": 1, "output": 0}}]}),
            CatalogVerdict::Billed,
        ),
        (
            "positive-string-output",
            json!({"data": [{"id": "positive-string-output", "pricing": {"free": true, "input": 0, "output": "0.1"}}]}),
            CatalogVerdict::Billed,
        ),
        (
            "positive-without-free-marker",
            json!({"data": [{"id": "positive-without-free-marker", "pricing": {"input": 1, "output": 1}}]}),
            CatalogVerdict::Billed,
        ),
        (
            "negative-input",
            json!({"data": [{"id": "negative-input", "pricing": {"free": true, "input": -1, "output": 0}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "malformed-input",
            json!({"data": [{"id": "malformed-input", "pricing": {"free": true, "input": "sometimes", "output": 0}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "nonfinite-input",
            json!({"data": [{"id": "nonfinite-input", "pricing": {"free": true, "input": "NaN", "output": 0}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "boolean-input",
            json!({"data": [{"id": "boolean-input", "pricing": {"free": true, "input": true, "output": 0}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "zero-prices-without-free-marker",
            json!({"data": [{"id": "zero-prices-without-free-marker", "pricing": {"input": 0, "output": 0}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "null-prices-without-free-marker",
            json!({"data": [{"id": "null-prices-without-free-marker", "pricing": {"input": null, "output": null}}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "missing-pricing",
            json!({"data": [{"id": "missing-pricing"}]}),
            CatalogVerdict::Unknown,
        ),
        (
            "explicit-free-null-prices",
            json!({"data": [{"id": "explicit-free-null-prices", "pricing": {"free": true, "input": null, "output": null}}]}),
            CatalogVerdict::Free,
        ),
    ];
    for (name, body, expected) in cases {
        let rows = discovery::classify_catalog(&body, &adapter("kenari"));
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(rows[0].verdict, expected, "{name}: {rows:?}");
    }
}

/// A decimal exponent too small for binary `f64` is still the nonzero price
/// the catalog published. These rows exercise quoted prices, whose spelling
/// survives JSON parsing; the loopback scan test covers numeric prices at the
/// catalog boundary. Positive tiny values veto `free`, negative tiny values
/// are invalid, and a mantissa of zero remains valid zero evidence.
#[test]
fn kenari_tiny_decimal_scalar_prices_keep_their_sign() {
    let keys = [
        "input",
        "output",
        "prompt",
        "completion",
        "cache_read",
        "cache_write",
    ];
    let mut failures = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        let magnitude = if index % 2 == 0 { "1e-999" } else { "1e-324" };
        let cases = [
            (
                "string positive",
                format!(r#""{magnitude}""#),
                CatalogVerdict::Billed,
            ),
            (
                "string negative",
                format!(r#""-{magnitude}""#),
                CatalogVerdict::Unknown,
            ),
        ];
        for (shape, value, expected) in cases {
            let pricing = format!(r#"{{"free":true,"{key}":{value}}}"#);
            let actual = kenari_verdict_for_raw_pricing(&pricing);
            if actual != expected {
                failures.push(format!(
                    "{key} {shape}: verdict={actual:?} expected={expected:?}"
                ));
            }
        }
    }
    for (name, pricing, expected) in [
        (
            "true decimal zero control",
            r#"{"free":true,"input":0,"output":-0,"prompt":"0e999","completion":"-0.0","cache_read":0,"cache_write":"0"}"#,
            CatalogVerdict::Free,
        ),
        (
            "overflowing string control",
            r#"{"free":true,"input":"1e999"}"#,
            CatalogVerdict::Unknown,
        ),
    ] {
        let actual = kenari_verdict_for_raw_pricing(pricing);
        if actual != expected {
            failures.push(format!("{name}: verdict={actual:?} expected={expected:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Correction (Chief of Staff 00507f7c): 100milionseek is an account-level
/// daily free quota (100,000,000 tokens per account per day, 00:00 UTC
/// reset, 5 concurrent). `quota_multiplier` is the rate at which a model
/// draws that quota down, never a paid marker, so every catalog row is a
/// free leg and the multiplier is recorded as a deduction rate.
#[test]
fn account_daily_quota_rows_are_free_and_keep_the_deduction_multiplier() {
    let rows = rows("100milionseek");
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    assert_eq!(
        id_list(&ids),
        ["some-model", "jev-1.13-free"],
        "got {rows:?}"
    );
    assert!(
        rows.iter().all(|row| row.verdict == CatalogVerdict::Free),
        "got {rows:?}"
    );
    assert_eq!(
        row(&rows, "jev-1.13-free").quota_multiplier_milli,
        Some(200)
    );
    assert_eq!(row(&rows, "some-model").quota_multiplier_milli, Some(1000));
}

/// A positive multiplier too small to round to one thousandth states no
/// usable rate (`None`, never `Some(0)`); the row stays free.
#[test]
fn account_daily_quota_tiny_multiplier_states_no_rate() {
    let rows = discovery::classify_catalog(
        &json!({"data": [{"id": "tiny", "quota_multiplier": 0.0004}]}),
        &adapter("100milionseek"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Free);
    assert_eq!(rows[0].quota_multiplier_milli, None);
}

/// The free id suffix and `quota_multiplier` are separate signals: a
/// `NoSignal` adapter stays unknown whatever either says.
#[test]
fn no_signal_provider_is_unknown_even_when_the_body_says_free() {
    let no_signal = ProviderAdapter {
        kind: AdapterKind::NoSignal,
        url: "https://no-signal.invalid/v1/models",
        ..adapter("100milionseek")
    };
    let rows = discovery::classify_catalog(
        &json!({"data": [{"id": "x", "isFree": true, "pricing": {"prompt": "0"}}]}),
        &no_signal,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Unknown);
}

#[test]
fn malformed_bodies_are_unknown_and_never_free() {
    // Not a model catalog: no rows at all.
    for body in [
        json!({"data": "not-a-list"}),
        json!({"models": {"id": "x"}}),
        json!({}),
        json!({"unexpected": {"secret": "x"}}),
        json!("scalar"),
        json!(null),
    ] {
        assert!(
            !discovery::is_catalog_shape(&body),
            "{body} must not read as a catalog"
        );
        for provider in PROVIDERS {
            let rows = discovery::classify_catalog(&body, &adapter(provider));
            assert!(rows.is_empty(), "{provider}: {body} gave {rows:?}");
        }
    }
    // A known envelope whose signal is absent or of the wrong type is
    // neither free nor billed, and a row without a string id is skipped.
    // (An id without the free suffix is a genuine `billed` for a suffix
    // adapter, so those adapters are not part of this table.)
    let signalless: [(&[&str], Value); 8] = [
        (&["kilo", "iteracompute"], json!({"data": [{"id": "a"}]})),
        (&["kilo"], json!({"data": [{"id": "a", "isFree": "true"}]})),
        (&["cantrust"], json!({"data": [{"id": "a"}]})),
        (
            &["cantrust"],
            json!({"models": [{"id": "a", "tier": true}]}),
        ),
        (
            &["respan"],
            json!({"data": [{"id": "a", "pricing": {"input_cost": 0}}]}),
        ),
        (
            &["apinex"],
            json!({"data": [{"id": "a", "allowFree": true}]}),
        ),
        (
            &["runcrate"],
            json!({"data": [{"id": "a", "free_tier": "true"}]}),
        ),
        (
            &["kenari"],
            json!({"data": [{"id": "a", "pricing": {"free": "yes"}}]}),
        ),
    ];
    for (providers, body) in signalless {
        for provider in providers {
            let rows = discovery::classify_catalog(&body, &adapter(provider));
            assert_eq!(rows.len(), 1, "{provider}: {body} gave {rows:?}");
            assert_eq!(
                rows[0].verdict,
                CatalogVerdict::Unknown,
                "{provider}: {body} must be unknown"
            );
        }
    }
    // Rows without a string id never become candidates.
    for provider in PROVIDERS {
        let rows = discovery::classify_catalog(
            &json!({"models": [{"no_id": 1}, {"id": 7}]}),
            &adapter(provider),
        );
        assert!(rows.is_empty(), "{provider}: {rows:?}");
    }
}

#[test]
fn an_empty_catalog_is_a_known_shape_with_no_rows() {
    for body in [json!([]), json!({"data": []}), json!({"models": []})] {
        assert!(discovery::is_catalog_shape(&body), "{body}");
        for provider in PROVIDERS {
            assert!(discovery::classify_catalog(&body, &adapter(provider)).is_empty());
        }
    }
}

#[test]
fn an_empty_string_id_is_not_a_usable_catalog_row() {
    let body = json!({"data": [{"id": ""}]});
    assert!(discovery::is_catalog_shape(&body));
    for provider in PROVIDERS {
        assert!(
            discovery::classify_catalog(&body, &adapter(provider)).is_empty(),
            "{provider}: empty id gave usable rows"
        );
    }
}

#[test]
fn a_whitespace_only_id_is_not_a_usable_catalog_row() {
    let body = json!({"data": [{"id": " \t\n"}]});
    assert!(discovery::is_catalog_shape(&body));
    for provider in PROVIDERS {
        assert!(
            discovery::classify_catalog(&body, &adapter(provider)).is_empty(),
            "{provider}: whitespace-only id gave usable rows"
        );
    }
}

#[test]
fn an_id_with_non_whitespace_is_preserved_exactly() {
    let body = json!({"data": [{"id": "  exact/id  ", "pricing": {"free": true}}]});
    let rows = discovery::classify_catalog(&body, &adapter("kenari"));
    assert_eq!(rows.len(), 1, "got {rows:?}");
    assert_eq!(rows[0].id, "  exact/id  ");
}

#[test]
fn unknown_shape_log_line_names_provider_host_and_keys_but_not_the_body() {
    let line = discovery::unknown_shape_note(
        "kenari",
        "https://kenari.example/v1/models",
        &json!({
            "unexpected": {"key": "value-that-must-not-appear"},
            "second": 1
        }),
    );
    assert!(line.contains("kenari"));
    assert!(line.contains("kenari.example"));
    assert!(line.contains("unexpected"));
    assert!(line.contains("second"));
    assert!(!line.contains("value-that-must-not-appear"));
}

#[test]
fn unknown_shape_log_line_never_echoes_a_key_in_the_url() {
    let line = discovery::unknown_shape_note(
        "numes",
        "https://api.numes.ai/api/v1/models?api_key=sk-secret-value",
        &json!({"data": []}),
    );
    assert!(!line.contains("sk-secret-value"), "key leaked: {line}");
}

#[test]
fn provider_error_lists_supported_providers() {
    let error = discovery::unsupported_provider_error("packetrouter");
    for provider in PROVIDERS {
        assert!(error.contains(provider), "missing {provider} in: {error}");
    }
    assert!(error.contains("packetrouter"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_scan_reads_metadata_makes_no_chat_call_and_sends_no_key_to_public_hosts() {
    use axum::{http::StatusCode, response::Json, routing::post, Router};
    use llmux_testkit::TestServer;

    let chats = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_chats = chats.clone();
    let auth_header = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_auth = auth_header.clone();
    let router = Router::new()
        .route(
            "/api/v1/models",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let seen_auth = seen_auth.clone();
                async move {
                    *seen_auth.lock().unwrap() = headers
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string());
                    Json(json!({"object": "list", "data": [
                        {"id": "vendor/alpha:free", "pricing": {"prompt": "0"}},
                        {"id": "vendor/beta", "pricing": {"prompt": "0.5"}}
                    ]}))
                }
            }),
        )
        .route(
            "/api/v1/chat/completions",
            post(move |body: Json<Value>| {
                let seen_chats = seen_chats.clone();
                async move {
                    seen_chats
                        .lock()
                        .unwrap()
                        .push(body["model"].as_str().unwrap().into());
                    (StatusCode::OK, Json(json!({"usage": {"cost": 0.0}})))
                }
            }),
        );
    let server = TestServer::start(router).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "synthetic-key").unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("candidate vendor/alpha:free\tlisted=false\tverdict=free"));
    assert!(stdout.contains("candidate vendor/beta\tlisted=false\tverdict=billed"));
    assert!(
        chats.lock().unwrap().is_empty(),
        "a catalog scan must never call chat/completions, got {:?}",
        chats.lock().unwrap()
    );
    assert_eq!(
        auth_header.lock().unwrap().as_deref(),
        None,
        "a public catalog must not receive the key"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_scan_sends_the_key_only_to_key_only_catalogs() {
    use axum::{http::HeaderMap, response::Json, Router};
    use llmux_testkit::TestServer;

    let auth_header = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_auth = auth_header.clone();
    let router = Router::new().route(
        "/api/v1/models",
        axum::routing::get(move |headers: HeaderMap| {
            let seen_auth = seen_auth.clone();
            async move {
                *seen_auth.lock().unwrap() = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                Json(json!({"object": "list", "data": [{"id": "vendor/alpha:free"}]}))
            }
        }),
    );
    let server = TestServer::start(router).await.unwrap();

    // Keyless: refused before any request, instead of an anonymous 401.
    let refused = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "numes"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("needs --scan-key-file"),
        "expected a key requirement, got {stderr}"
    );
    assert!(auth_header.lock().unwrap().is_none(), "no keyless request");

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "synthetic-key").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "numes"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        auth_header.lock().unwrap().as_deref(),
        Some("Bearer synthetic-key")
    );
}

/// Kenari's catalog is public (`fixtures/discovery/README.md`: an anonymous
/// GET of `https://kenari.id/v1/models` was recorded), so `--scan-free
/// kenari` reads it with no key at all, and a key the operator does supply
/// never reaches the request. The `numes` test above is the key-only
/// contrast in the same file: refused keyless, `Bearer` when keyed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kenari_public_catalog_scans_keyless_and_never_sends_a_key() {
    use axum::{http::HeaderMap, response::Json, Router};
    use llmux_testkit::TestServer;

    let auth_header = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_auth = auth_header.clone();
    let kenari = catalog("kenari");
    let router = Router::new().route(
        "/v1/models",
        axum::routing::get(move |headers: HeaderMap| {
            let seen_auth = seen_auth.clone();
            let kenari = kenari.clone();
            async move {
                *seen_auth.lock().unwrap() = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                Json(kenari)
            }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let page = format!("{}/v1/models", server.url());

    // (a) No key at all: the public catalog is still read and judged.
    let keyless = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "kenari"])
        .arg("--scan-page-url")
        .arg(&page)
        .output()
        .unwrap();
    assert!(
        keyless.status.success(),
        "a public catalog must scan without a key: {}",
        String::from_utf8_lossy(&keyless.stderr)
    );
    let stdout = String::from_utf8(keyless.stdout).unwrap();
    let free_line = stdout
        .lines()
        .find(|line| line.contains("beam-1-0-contributor:free"))
        .unwrap_or_else(|| panic!("no candidate line for the free row: {stdout}"));
    assert!(free_line.contains("verdict=free"), "{free_line}");
    assert_eq!(
        auth_header.lock().unwrap().as_deref(),
        None,
        "a public catalog must not receive a key"
    );

    // (b) A key was supplied: the public catalog still gets no header. The
    // capture is reset first so this asserts on this request's header only.
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "synthetic-key").unwrap();
    *auth_header.lock().unwrap() = Some("capture-not-reset".into());
    let with_key = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "kenari"])
        .arg("--scan-page-url")
        .arg(&page)
        .arg("--scan-key-file")
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        with_key.status.success(),
        "an explicit key must not change a public read: {}",
        String::from_utf8_lossy(&with_key.stderr)
    );
    let stdout = String::from_utf8(with_key.stdout).unwrap();
    assert!(stdout.contains("verdict=free"), "{stdout}");
    assert_eq!(
        auth_header.lock().unwrap().as_deref(),
        None,
        "an explicitly supplied key must not reach a public catalog"
    );
}

#[test]
fn scan_free_cli_without_an_adapter_fails_and_lists_supported_providers() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "packetrouter"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("packetrouter"), "{stderr}");
    for provider in PROVIDERS {
        assert!(stderr.contains(provider), "missing {provider} in: {stderr}");
    }
}

#[test]
fn catalog_scan_refuses_to_send_the_key_over_plaintext_http() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "synthetic-key").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "numes"])
        .arg("--scan-page-url")
        .arg("http://203.0.113.10/api/v1/models")
        .arg("--scan-key-file")
        .arg(&key)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("https or loopback"),
        "plaintext catalog with a key must be refused, got {stderr}"
    );
    assert!(!stderr.contains("synthetic-key"), "key leaked: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_scan_of_an_unknown_shape_logs_keys_not_the_body() {
    use axum::{response::Json, Router};
    use llmux_testkit::TestServer;

    let router = Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async {
            Json(json!({"unexpected": {"secret": "must-not-be-logged"}}))
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .output()
        .unwrap();
    // A scan that only lists candidates has nothing to write: the read
    // failed, and the run says so without failing.
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown shape"), "{stderr}");
    assert!(stderr.contains("unexpected"), "{stderr}");
    assert!(!stderr.contains("must-not-be-logged"), "{stderr}");
    assert!(out.stdout.is_empty(), "unknown shape yields no candidates");
}

fn probe_fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/discovery/probe/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn a_402_that_mentions_a_subscription_is_subscription_only() {
    let reason = discovery::park_reason_for(
        axum::http::StatusCode::PAYMENT_REQUIRED,
        &probe_fixture("apinex-402-subscription"),
    );
    assert_eq!(reason, Some(discovery::ParkReason::SubscriptionOnly));
}

#[test]
fn a_402_without_the_word_subscription_is_a_balance_402() {
    let reason = discovery::park_reason_for(
        axum::http::StatusCode::PAYMENT_REQUIRED,
        &probe_fixture("apinex-402-balance"),
    );
    assert_eq!(reason, Some(discovery::ParkReason::Balance402));
}

#[test]
fn the_subscription_match_ignores_case_and_no_other_status_parks_for_billing() {
    for body in [
        json!({"error": {"message": "available with a SUBSCRIPTION only"}}),
        json!({"error": {"message": "Subscription required"}}),
        json!({"message": "needs an active subscription"}),
        json!({"error": {"type": "subscription_required"}}),
    ] {
        assert_eq!(
            discovery::park_reason_for(
                axum::http::StatusCode::PAYMENT_REQUIRED,
                body.to_string().as_bytes()
            ),
            Some(discovery::ParkReason::SubscriptionOnly),
            "{body}"
        );
    }
    for status in [
        axum::http::StatusCode::OK,
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        axum::http::StatusCode::FORBIDDEN,
        axum::http::StatusCode::NOT_FOUND,
    ] {
        assert_eq!(
            discovery::park_reason_for(status, probe_fixture("apinex-402-subscription").as_slice()),
            None,
            "{status} is not a billing park"
        );
    }
}

#[tokio::test]
async fn probe_reports_the_park_reason_without_changing_the_billed_outcome() {
    use axum::{http::StatusCode, response::Json, routing::post, Router};
    use llmux_testkit::TestServer;

    let router = Router::new().route(
        "/v1/chat/completions",
        post(|body: Json<Value>| async move {
            match body["model"].as_str().unwrap() {
                "sub-only" => (
                    StatusCode::PAYMENT_REQUIRED,
                    Json(json!({"error": {"message": "This model is currently available only with a subscription"}})),
                ),
                _ => (
                    StatusCode::PAYMENT_REQUIRED,
                    Json(json!({"error": {"message": "insufficient credits"}})),
                ),
            }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let client = discovery::client().unwrap();
    let base = format!("{}/v1", server.url());

    let subscription = discovery::probe_model_detailed(
        &client,
        &base,
        Some("synthetic-key"),
        "sub-only",
        &http::HeaderMap::new(),
    )
    .await;
    assert_eq!(subscription.outcome, discovery::ProbeOutcome::Billed);
    assert_eq!(
        subscription.park_reason,
        Some(discovery::ParkReason::SubscriptionOnly)
    );

    let balance = discovery::probe_model_detailed(
        &client,
        &base,
        Some("synthetic-key"),
        "other",
        &http::HeaderMap::new(),
    )
    .await;
    assert_eq!(balance.outcome, discovery::ProbeOutcome::Billed);
    assert_eq!(balance.park_reason, Some(discovery::ParkReason::Balance402));
}

#[test]
fn a_free_id_the_operator_has_not_configured_is_an_adoption_candidate() {
    use llmux_import::discovery::CatalogVerdict;

    let adapter = adapter("apinex");
    let configured = ["free/glm-5.3"].map(str::to_string);
    let rows = discovery::classify_catalog(&catalog("apinex"), &adapter);
    let rows = discovery::with_adoption_state(rows, &configured);
    let candidate = rows.iter().find(|row| row.id == "free/gpt-6-luna").unwrap();
    assert_eq!(candidate.verdict, CatalogVerdict::Free);
    assert!(candidate.adoption_candidate, "unconfigured free id");
    assert_eq!(candidate.evidence(), "adoption candidate");
    let listed = rows.iter().find(|row| row.id == "free/glm-5.3").unwrap();
    assert!(!listed.adoption_candidate, "configured free id");

    // Only a free verdict can be a candidate.
    let billed = rows.iter().find(|row| row.id == "free/hy4-flash").unwrap();
    assert!(!billed.adoption_candidate && !billed.id.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_output_names_an_unconfigured_free_id_an_adoption_candidate() {
    use axum::{response::Json, Router};
    use llmux_testkit::TestServer;

    let router = Router::new().route(
        "/api/v1/models",
        axum::routing::get(|| async {
            Json(json!({"object": "list", "data": [
                {"id": "vendor/configured:free"},
                {"id": "vendor/new-free:free"},
                {"id": "vendor/paid"}
            ]}))
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let configured = dir.path().join("configured.txt");
    std::fs::write(&configured, "# already routed\nvendor/configured:free\n").unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "openrouter"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--scan-configured")
        .arg(&configured)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = |id: &str| {
        stdout
            .lines()
            .find(|line| line.contains(&format!("candidate {id}\t")))
            .unwrap_or_else(|| panic!("no line for {id} in:\n{stdout}"))
            .to_string()
    };
    let new_free = line("vendor/new-free:free");
    assert!(new_free.contains("verdict=free"), "{new_free}");
    assert!(new_free.contains("adoption candidate"), "{new_free}");
    assert!(new_free.contains("listed=false"), "{new_free}");
    let configured_line = line("vendor/configured:free");
    assert!(configured_line.contains("listed=true"), "{configured_line}");
    assert!(
        !configured_line.contains("adoption candidate"),
        "{configured_line}"
    );
    let paid = line("vendor/paid");
    assert!(paid.contains("verdict=billed"), "{paid}");
    assert!(!paid.contains("adoption candidate"), "{paid}");
    // The scan proposes; it never says a model was adopted.
    assert!(!stdout.contains("adopted"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_output_reports_the_402_park_reason_on_the_candidate_line() {
    use axum::{http::StatusCode, response::Json, routing::post, Router};
    use llmux_testkit::TestServer;

    // Two promotion markers whose probes both answer 402: one because the
    // model needs a subscription, one because the balance is empty.
    let router = Router::new()
        .route(
            "/models",
            axum::routing::get(|| async {
                r#"{"promotion":"Free as sub-plan:free"} Free as balance-empty:free"#
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |body: Json<Value>| async move {
                match body["model"].as_str().unwrap() {
                    "sub-plan:free" => (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"error": {"message": "This model is currently available only with a subscription"}})),
                    ),
                    _ => (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"error": {"message": "Insufficient credits: top up to continue"}})),
                    ),
                }
            }),
        );
    let server = TestServer::start(router).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "synthetic-key").unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"))
        .args(["--scan-free", "experlabs"])
        .arg("--scan-page-url")
        .arg(format!("{}/models", server.url()))
        .arg("--scan-probe-base")
        .arg(format!("{}/v1", server.url()))
        .arg("--scan-key-file")
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = |id: &str| {
        stdout
            .lines()
            .find(|line| line.starts_with(&format!("candidate {id}\t")))
            .unwrap_or_else(|| panic!("no line for {id} in:\n{stdout}"))
            .to_string()
    };
    let subscription = line("sub-plan:free");
    assert!(subscription.contains("verdict=billed"), "{subscription}");
    assert!(
        subscription.contains("park=subscription_only"),
        "the operator must see why the leg parks: {subscription}"
    );
    let balance = line("balance-empty:free");
    assert!(balance.contains("verdict=billed"), "{balance}");
    assert!(
        balance.contains("park=balance_402"),
        "the operator must see why the leg parks: {balance}"
    );
    // Each line names exactly its own reason.
    assert!(!subscription.contains("balance_402"), "{subscription}");
    assert!(!balance.contains("subscription_only"), "{balance}");
}
fn cantrust_402(id: &str) -> discovery::Balance402Answer {
    discovery::Balance402Answer {
        id: id.to_string(),
        status: axum::http::StatusCode::PAYMENT_REQUIRED,
        body: probe_fixture("cantrust-402-insufficient-balance"),
    }
}

#[test]
fn cantrust_402_fixture_is_the_work_order_answer() {
    let body: Value =
        serde_json::from_slice(&probe_fixture("cantrust-402-insufficient-balance")).unwrap();
    assert_eq!(
        (
            body["error"]["code"].as_str(),
            body["error"]["message"].as_str()
        ),
        (Some("insufficient_balance"), Some("need 921.87, have 0"))
    );
    assert_eq!(
        discovery::park_reason_for(
            axum::http::StatusCode::PAYMENT_REQUIRED,
            &probe_fixture("cantrust-402-insufficient-balance")
        ),
        Some(discovery::ParkReason::Balance402)
    );
}

#[test]
fn a_free_row_with_a_402_balance_answer_for_its_id_is_billed() {
    // The provider marks `tencent/hy3` free; this account's answer on that
    // id is the work order's 402 `insufficient_balance`.
    let free = rows("cantrust");
    assert_eq!(row(&free, "tencent/hy3").verdict, CatalogVerdict::Free);
    let applied = discovery::with_balance_402(free, &[cantrust_402("tencent/hy3")]);
    assert_eq!(
        row(&applied, "tencent/hy3").verdict,
        CatalogVerdict::Billed,
        "a free row whose own answer is 402 insufficient_balance must not be reported free"
    );
}

#[test]
fn a_402_answer_applies_to_its_id_only_and_leaves_other_free_rows_free() {
    let applied = discovery::with_balance_402(rows("cantrust"), &[cantrust_402("tencent/hy3")]);
    // The other free rows have no 402 answer: `tier: "free"` still means free.
    assert_eq!(
        row(&applied, "deepseek/deepseek-v4.1-flash").verdict,
        CatalogVerdict::Free
    );
    assert_eq!(
        row(&applied, "bytedance-seed/seedream-5-0-flash").verdict,
        CatalogVerdict::Free
    );
    // A row that was never free is not made free, and stays billed.
    assert_eq!(
        row(&applied, "anthropic/claude-fable-5.1").verdict,
        CatalogVerdict::Billed
    );
}

#[test]
fn a_402_subscription_answer_is_not_balance_evidence() {
    // A subscription-only 402 is a different park reason; it is not balance
    // evidence and this function must leave the verdict alone.
    let applied = discovery::with_balance_402(
        rows("cantrust"),
        &[discovery::Balance402Answer {
            id: "tencent/hy3".to_string(),
            status: axum::http::StatusCode::PAYMENT_REQUIRED,
            body: probe_fixture("apinex-402-subscription"),
        }],
    );
    assert_eq!(row(&applied, "tencent/hy3").verdict, CatalogVerdict::Free);
}

#[test]
fn a_non_402_answer_demotes_nothing() {
    let applied = discovery::with_balance_402(
        rows("cantrust"),
        &[discovery::Balance402Answer {
            status: axum::http::StatusCode::TOO_MANY_REQUESTS,
            ..cantrust_402("tencent/hy3")
        }],
    );
    assert_eq!(row(&applied, "tencent/hy3").verdict, CatalogVerdict::Free);
}

fn leg_state_fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/discovery/leg-state/{name}.toml",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Run a catalog scan of one provider's fixture through a local catalog
/// server, with the given leg state text (`None`: no `--leg-state`).
async fn scan_with_leg_state(
    provider: &'static str,
    leg_state: Option<&str>,
) -> Vec<discovery::ScanRow> {
    use axum::{response::Json, Router};
    use llmux_testkit::TestServer;
    let body = catalog(provider);
    let router = Router::new().route(
        "/api/v1/models",
        axum::routing::get(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let mut plan = discovery::ScanPlan::Catalog {
        provider,
        adapter: adapter(provider),
        url: format!("{}/api/v1/models", server.url()),
        leg_state: None,
    };
    if let Some(text) = leg_state {
        plan.with_leg_state(text);
    }
    plan.run(&discovery::client().unwrap(), None, &[])
        .await
        .unwrap()
}

fn verdict(row: &discovery::ScanRow) -> String {
    row.verdict.as_ref().map(|v| v.to_string()).unwrap()
}

fn balance_answers(text: &str) -> Vec<discovery::Balance402Answer> {
    let (file, _) = llmux_types::LegStateFile::parse(text).unwrap();
    discovery::balance_402_answers(&file, std::time::SystemTime::now())
}

#[test]
fn a_parked_balance_402_leg_row_is_a_402_answer_for_its_id() {
    let answers = balance_answers(&leg_state_fixture("cantrust-balance-402"));
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].id, "tencent/hy3");
    assert_eq!(
        discovery::park_reason_for(answers[0].status, &answers[0].body),
        Some(discovery::ParkReason::Balance402)
    );
}

#[test]
fn only_a_parked_balance_402_row_is_balance_evidence() {
    let answers = balance_answers(&leg_state_fixture("cantrust-mixed"));
    let ids: Vec<&str> = answers.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(
        ids,
        ["tencent/hy3"],
        "subscription_only, manual, active and candidate rows are not balance evidence"
    );
}

#[test]
fn a_leg_state_file_with_no_parked_row_changes_no_catalog_row() {
    let text = r#"
[[leg]]
id = "tencent/hy3"
state = "active"
observed_at = 2026-12-05T00:00:00Z
"#;
    let before = rows("cantrust");
    let after = discovery::with_balance_402(before.clone(), &balance_answers(text));
    assert_eq!(after, before);
}

#[test]
fn an_empty_leg_state_file_changes_no_catalog_row() {
    let before = rows("cantrust");
    let after = discovery::with_balance_402(before.clone(), &balance_answers(""));
    assert_eq!(after, before);
}

#[tokio::test]
async fn catalog_scan_with_a_balance_402_leg_state_row_reports_billed_with_the_park_reason() {
    let out =
        scan_with_leg_state("cantrust", Some(&leg_state_fixture("cantrust-balance-402"))).await;
    let hy3 = out.iter().find(|r| r.id == "tencent/hy3").unwrap();
    assert_eq!(verdict(hy3), "billed");
    assert_eq!(hy3.park_reason, Some(discovery::ParkReason::Balance402));
    assert!(
        hy3.evidence.contains("leg state: parked balance_402"),
        "{}",
        hy3.evidence
    );
    // A free row with no balance evidence for its id stays free and says so.
    let flash = out
        .iter()
        .find(|r| r.id == "deepseek/deepseek-v4.1-flash")
        .unwrap();
    assert_eq!(verdict(flash), "free");
    assert!(
        flash.evidence.contains("no-402-evidence"),
        "{}",
        flash.evidence
    );
}

#[tokio::test]
async fn catalog_scan_with_a_subscription_only_leg_state_row_keeps_the_free_row_free() {
    let out = scan_with_leg_state("cantrust", Some(&leg_state_fixture("cantrust-mixed"))).await;
    let sub = out
        .iter()
        .find(|r| r.id == "deepseek/deepseek-v4.1-flash")
        .unwrap();
    assert_eq!(verdict(sub), "free");
    assert_eq!(sub.park_reason, None);
    assert!(
        !sub.evidence.contains("leg state: parked"),
        "{}",
        sub.evidence
    );
    let hy3 = out.iter().find(|r| r.id == "tencent/hy3").unwrap();
    assert_eq!(verdict(hy3), "billed");
}

#[tokio::test]
async fn catalog_scan_without_leg_state_keeps_free_rows_and_marks_them_no_402_evidence() {
    let out = scan_with_leg_state("cantrust", None).await;
    let hy3 = out.iter().find(|r| r.id == "tencent/hy3").unwrap();
    assert_eq!(verdict(hy3), "free");
    assert_eq!(hy3.park_reason, None);
    assert!(hy3.evidence.contains("no-402-evidence"), "{}", hy3.evidence);
}

/// Start a local catalog server for one provider's fixture and run the
/// `--scan-free` CLI against it with the given extra arguments.
async fn scan_cli(provider: &str, extra: &[(&str, std::path::PathBuf)]) -> std::process::Output {
    use llmux_testkit::TestServer;
    let body = catalog(provider);
    let router = axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(move || {
            let body = body.clone();
            async move { axum::Json(body) }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .args(["--scan-free", provider])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()));
    for (flag, value) in extra {
        command.arg(flag).arg(value);
    }
    // The server lives on this runtime's worker threads; a blocking wait
    // here would starve a current-thread runtime.
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_cli_with_leg_state_prints_billed_and_park_for_a_balance_402_row() {
    let dir = tempfile::tempdir().unwrap();
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, leg_state_fixture("cantrust-balance-402")).unwrap();
    let out = scan_cli("cantrust", &[("--leg-state", leg_state)]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hy3 = stdout
        .lines()
        .find(|l| l.starts_with("candidate tencent/hy3\t"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(hy3.contains("verdict=billed"), "{hy3}");
    assert!(hy3.contains("park=balance_402"), "{hy3}");
    assert!(hy3.contains("leg state: parked balance_402"), "{hy3}");
    let flash = stdout
        .lines()
        .find(|l| l.starts_with("candidate deepseek/deepseek-v4.1-flash\t"))
        .unwrap();
    assert!(flash.contains("verdict=free"), "{flash}");
    assert!(flash.contains("no-402-evidence"), "{flash}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_cli_without_leg_state_keeps_free_and_marks_no_402_evidence() {
    let out = scan_cli("cantrust", &[]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hy3 = stdout
        .lines()
        .find(|l| l.starts_with("candidate tencent/hy3\t"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(hy3.contains("verdict=free"), "{hy3}");
    assert!(hy3.contains("no-402-evidence"), "{hy3}");
    assert!(!hy3.contains("park="), "{hy3}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_cli_with_a_missing_leg_state_file_warns_and_scans_on() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-leg-state.toml");
    let out = scan_cli("cantrust", &[("--leg-state", missing.clone())]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("--leg-state"), "{stderr}");
    assert!(stderr.contains("scanning without 402 evidence"), "{stderr}");
    assert!(
        stderr.contains(missing.display().to_string().as_str()),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hy3 = stdout
        .lines()
        .find(|l| l.starts_with("candidate tencent/hy3\t"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(hy3.contains("verdict=free"), "{hy3}");
    assert!(hy3.contains("no-402-evidence"), "{hy3}");
}

fn leg_state_with_parked_until(parked_until: &str) -> String {
    format!(
        "[[leg]]\nid = \"tencent/hy3\"\nstate = \"parked\"\nreason = \"balance_402\"\nparked_until = {parked_until}\nobserved_at = 2026-12-05T00:00:00Z\n"
    )
}

#[test]
fn a_balance_402_row_whose_park_has_expired_is_not_evidence() {
    let past = "2020-01-01T00:00:00Z";
    let answers = balance_answers(&leg_state_with_parked_until(past));
    assert!(
        answers.is_empty(),
        "a park whose parked_until has passed is over: {answers:?}"
    );
    let applied = discovery::with_balance_402(rows("cantrust"), &answers);
    assert_eq!(row(&applied, "tencent/hy3").verdict, CatalogVerdict::Free);
}

#[test]
fn a_balance_402_row_with_a_future_or_open_ended_park_is_evidence() {
    let future = "2999-01-01T00:00:00Z";
    let answers = balance_answers(&leg_state_with_parked_until(future));
    assert_eq!(answers.len(), 1);
    let open = "[[leg]]\nid = \"tencent/hy3\"\nstate = \"parked\"\nreason = \"balance_402\"\nobserved_at = 2026-12-05T00:00:00Z\n";
    assert_eq!(balance_answers(open).len(), 1);
}

#[test]
fn a_free_row_demoted_by_balance_evidence_is_no_adoption_candidate() {
    // `tencent/hy3` is free and not configured: an adoption candidate until
    // its own 402 answer turns it billed. A billed row is never a candidate.
    let before = discovery::with_adoption_state(rows("cantrust"), &[]);
    assert!(row(&before, "tencent/hy3").adoption_candidate);
    let applied = discovery::with_balance_402(before, &[cantrust_402("tencent/hy3")]);
    let hy3 = row(&applied, "tencent/hy3");
    assert_eq!(hy3.verdict, CatalogVerdict::Billed);
    assert!(
        !hy3.adoption_candidate,
        "a billed row must not stay an adoption candidate"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_balance_402_row_matching_no_catalog_id_is_reported_on_stderr() {
    use llmux_testkit::TestServer;
    let body = catalog("cantrust");
    let router = axum::Router::new().route(
        "/api/v1/models",
        axum::routing::get(move || {
            let body = body.clone();
            async move { axum::Json(body) }
        }),
    );
    let server = TestServer::start(router).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    // The park row is keyed by a deployment id, not a catalog id.
    let leg_state = dir.path().join("llmux-leg-state.toml");
    std::fs::write(&leg_state, leg_state_fixture("cantrust-deployment-id")).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_llmux-import"));
    command
        .args(["--scan-free", "cantrust"])
        .arg("--scan-page-url")
        .arg(format!("{}/api/v1/models", server.url()))
        .arg("--leg-state")
        .arg(&leg_state);
    let out = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.contains("balance_402 row cantrust-hy3 matches no catalog model id"),
        "{stderr}"
    );
    assert!(
        stderr.contains("park rows are keyed by deployment id"),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hy3 = stdout
        .lines()
        .find(|l| l.starts_with("candidate tencent/hy3\t"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(hy3.contains("verdict=free"), "{hy3}");
}

#[tokio::test]
async fn a_leg_state_file_without_balance_rows_still_marks_free_rows() {
    // A leg state file with an `active` row and no `balance_402` park: the
    // free rows still carry no 402 evidence, and their lines say so.
    let active_only =
        "[[leg]]\nid = \"tencent/hy3\"\nstate = \"active\"\nobserved_at = 2026-12-05T00:00:00Z\n";
    let out = scan_with_leg_state("cantrust", Some(active_only)).await;
    let hy3 = out.iter().find(|r| r.id == "tencent/hy3").unwrap();
    assert_eq!(verdict(hy3), "free");
    assert!(
        hy3.evidence.ends_with("no-402-evidence"),
        "{}",
        hy3.evidence
    );
    let flash = out
        .iter()
        .find(|r| r.id == "deepseek/deepseek-v4.1-flash")
        .unwrap();
    assert!(
        flash.evidence.ends_with("no-402-evidence"),
        "{}",
        flash.evidence
    );
}

#[tokio::test]
async fn a_catalog_billed_row_with_a_balance_402_park_row_gets_no_balance_marker() {
    // `anthropic/claude-haiku-4.5` is billed by the catalog itself. A park
    // row for its id does not make it "demoted by a 402": the marker and
    // the park reason belong to free rows the 402 turned billed only.
    let leg_state = "[[leg]]\nid = \"anthropic/claude-haiku-4.5\"\nstate = \"parked\"\nreason = \"balance_402\"\nobserved_at = 2026-12-05T00:00:00Z\n";
    let out = scan_with_leg_state("cantrust", Some(leg_state)).await;
    let haiku = out
        .iter()
        .find(|r| r.id == "anthropic/claude-haiku-4.5")
        .unwrap();
    assert_eq!(verdict(haiku), "billed");
    assert_eq!(haiku.park_reason, None, "{}", haiku.evidence);
    assert!(
        !haiku.evidence.contains("leg state: parked balance_402"),
        "{}",
        haiku.evidence
    );
}

#[tokio::test]
async fn a_free_row_demoted_by_a_402_answer_carries_the_marker() {
    let out =
        scan_with_leg_state("cantrust", Some(&leg_state_fixture("cantrust-balance-402"))).await;
    let hy3 = out.iter().find(|r| r.id == "tencent/hy3").unwrap();
    assert_eq!(verdict(hy3), "billed");
    assert_eq!(hy3.park_reason, Some(discovery::ParkReason::Balance402));
    assert!(
        hy3.evidence.ends_with("leg state: parked balance_402"),
        "{}",
        hy3.evidence
    );
    assert!(
        !hy3.evidence.contains("no-402-evidence"),
        "{}",
        hy3.evidence
    );
}

// ---- WO-SUPPLY-REPAIR follow-up (Chief of Staff db97cfa6): provider
// metadata decides the model's class where it is known. The catalog signal
// alone mis-advertises a model whose price or plan changed under it.

/// CanTrust: `claude-fable-5.1` is a paid model the provider still lists
/// as free; wiring it as free answered 402 (86 failures). The known table
/// bills it whatever the catalog row says.
#[test]
fn cantrust_fable_5_1_is_never_advertised_free() {
    let mut body = catalog("cantrust");
    // The public catalog's shape: `{"models": [...]}`.
    for entry in body["models"].as_array_mut().unwrap() {
        if entry["id"] == "anthropic/claude-fable-5.1" {
            entry["tier"] = json!("free");
        }
    }
    let rows = discovery::classify_catalog(&body, &adapter("cantrust"));
    assert_eq!(
        row(&rows, "anthropic/claude-fable-5.1").verdict,
        CatalogVerdict::Billed
    );
    assert!(!row(&rows, "anthropic/claude-fable-5.1").adoption_candidate);
}

/// Apinex: the ten `allowFree=false` rows the operator wired as free are
/// subscription-only. They leave the free advertisement (402, 135
/// failures) but are not parked: a key with a subscription can use them.
#[test]
fn apinex_subscription_only_models_leave_the_free_advertisement() {
    let rows = rows("apinex");
    let subscription_only = [
        "free/hy4-flash",
        "free/mimo-v2.6-pro",
        "free/hy4",
        "free/claude-sonnet-4.6",
        "free/claude-opus-4.6",
        "free/gemini-3.1-pro",
        "free/kimi-k2.8",
        "free/mimo-v2.6-flash",
        "free/minimax-m3",
        "free/muse-spark-1.3",
    ];
    for id in subscription_only {
        assert_eq!(
            row(&rows, id).verdict,
            CatalogVerdict::SubscriptionOnly,
            "{id}"
        );
        assert!(!row(&rows, id).adoption_candidate, "{id}");
    }
    assert!(!free_ids("apinex").iter().any(|id| id == "free/hy4-flash"));
}

/// CanTrust: the free models not yet wired are adoption candidates, and
/// `claude-haiku-5.5` is the first one (the only free haiku while DeepAI is
/// blocked).
#[test]
fn cantrust_unwired_free_models_are_adoption_candidates_haiku_5_5_first() {
    let body = json!({"models": [
        {"id": "anthropic/claude-haiku-5.5", "tier": "free", "pricing": {"inputPerMToken": 0.3, "outputPerMToken": 1.5}},
        {"id": "deepseek/deepseek-v4.1-flash", "tier": "free"},
        {"id": "z-ai/glm-5.3-flash", "tier": "free"},
        {"id": "openai/gpt-6-luna", "tier": "free"},
        {"id": "xiaomi/mimo-v2.6-flash", "tier": "free"},
        {"id": "tencent/hy3", "tier": "free"},
        {"id": "anthropic/claude-fable-5.1", "tier": "free"},
    ]});
    let rows = discovery::with_adoption_state(
        discovery::classify_catalog(&body, &adapter("cantrust")),
        &["deepseek/deepseek-v4.1-flash".to_string()],
    );
    let candidates: Vec<&str> = rows
        .iter()
        .filter(|row| row.adoption_candidate)
        .map(|row| row.id.as_str())
        .collect();
    assert_eq!(
        candidates,
        [
            "anthropic/claude-haiku-5.5",
            "z-ai/glm-5.3-flash",
            "openai/gpt-6-luna",
            "xiaomi/mimo-v2.6-flash",
            "tencent/hy3"
        ]
    );
    assert!(!candidates.contains(&"anthropic/claude-fable-5.1"));
}

/// Kenari: the provider's own metadata settles `hy4-flash` as billed even
/// when a catalog row advertises it free. The 2026-12-12 capture no longer
/// lists the id, so the row here is synthetic; the capture's own free and
/// paid rows are pinned by `kenari_real_catalog_yields_rows_and_free_ids`.
#[test]
fn kenari_hy4_flash_is_billed() {
    let rows = discovery::classify_catalog(
        &json!({"data": [{"id": "hy4-flash", "pricing": {"free": true}}]}),
        &adapter("kenari"),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, CatalogVerdict::Billed);
}

/// The known table is provider-scoped: an id another provider lists is
/// judged by that provider's own signal.
#[test]
fn known_model_classes_are_provider_scoped() {
    let body = json!({"data": [{"id": "hy4-flash", "pricing": {"free": true}}]});
    let other = ProviderAdapter {
        provider: "",
        url: "https://example.test/api/v1/models",
        kind: AdapterKind::PricingFree,
        free_suffix: "",
        flag: "",
        public: true,
    };
    let rows = discovery::classify_catalog(&body, &other);
    assert_eq!(row(&rows, "hy4-flash").verdict, CatalogVerdict::Free);
}

/// numes: the `:free` set is compared with the previous observation. An id
/// that disappeared is a `gone` park (no announcement, no other signal);
/// the same id back is a recovery (the row is dropped). Model calls: none.
#[test]
fn numes_free_ids_that_disappeared_park_and_returning_ones_recover() {
    let previous: Vec<String> = ["a:free", "b:free", "c:free"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let observed: Vec<String> = ["b:free", "c:free", "d:free"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let changes = discovery::diff_free_ids(&previous, &observed);
    assert_eq!(
        changes,
        vec![
            discovery::FreeIdsChange::Added("d:free".into()),
            discovery::FreeIdsChange::Removed("a:free".into())
        ]
    );
    // Unchanged: nothing.
    assert!(discovery::diff_free_ids(&previous, &previous).is_empty());

    // The removed id becomes a `gone` park row; when it is back, the row
    // is dropped and the leg is active again.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_796_342_400);
    let removed: Vec<llmux_types::LegRow> = changes
        .iter()
        .filter_map(|change| match change {
            discovery::FreeIdsChange::Removed(id) => Some(llmux_types::LegRow::parked(
                id.clone(),
                llmux_types::ParkReason::Gone,
                None,
                now,
            )),
            _ => None,
        })
        .collect();
    llmux_types::LegStateFile::extend_park_all(&path, removed).unwrap();
    let (file, _) = llmux_types::LegStateFile::read_strict(&path).unwrap();
    assert_eq!(file.leg[0].id, "a:free");
    assert_eq!(file.leg[0].reason, Some(llmux_types::ParkReason::Gone));
    let back: Vec<String> = ["a:free", "b:free", "c:free", "d:free"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let recovered: Vec<String> = discovery::diff_free_ids(&observed, &back)
        .into_iter()
        .filter_map(|change| match change {
            discovery::FreeIdsChange::Added(id) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(recovered, ["a:free"]);
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &recovered).unwrap(),
        1
    );
    let (file, _) = llmux_types::LegStateFile::read_strict(&path).unwrap();
    assert!(file.leg.is_empty());
}
