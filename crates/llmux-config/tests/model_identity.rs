use llmux_config::{model_identity_conflict, snapshot_retarget, RuntimeConfig};

fn parse_pair(canonical: &str, upstream: &str) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "{canonical}"
[[models.deployments]]
id = "deployment"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{upstream}"
# Identity is judged for free-marked upstreams too (`:free`, `-free`); a
# free-marked leg registered as billed is a separate config error, so the
# pair is loaded as the free leg it names.
billing = "free"
"#
    );
    RuntimeConfig::parse(&input)
}

fn assert_allowed(canonical: &str, upstream: &str) {
    assert!(
        parse_pair(canonical, upstream).is_ok(),
        "{canonical} should allow {upstream}"
    );
}

fn assert_rejected(canonical: &str, upstream: &str) {
    let error = parse_pair(canonical, upstream)
        .err()
        .unwrap_or_else(|| panic!("{canonical} should reject {upstream}"));
    let message = error.to_string();
    assert!(
        message.contains("model identity mismatch"),
        "unexpected error for {canonical} -> {upstream}: {message}"
    );
    assert!(message.contains(canonical), "{message}");
    assert!(message.contains(upstream), "{message}");
}

#[test]
fn punctuation_case_and_namespace_spellings_are_the_same_version() {
    for upstream in [
        "deepseek-v4-1-flash",
        "DeepSeek/DeepSeek-V4.1-Flash",
        "deepseek-ai/deepseek-v4.1-flash:free",
        "deepseek-ai-v4-1-flash",
    ] {
        assert_allowed("deepseek-v4.1-flash", upstream);
    }
    assert_allowed("4-1-flash", "4.1-flash");
    assert_allowed("openrouter/mistralai/mistral-large-4-0", "mistral-large-4");
    assert_allowed("deepseek-r1-05-28", "deepseek/deepseek-r1-0528");
    assert_allowed("deepseek-r1-10-28", "deepseek/deepseek-r1-1028");
}

#[test]
fn numeric_version_mismatch_is_rejected() {
    for (canonical, upstream) in [
        ("4-5", "4.6"),
        ("deepseek-v4.5-flash", "deepseek-v4-6-flash"),
        ("deepseek-v4-1-flash", "deepseek/deepseek-v4.2-flash:free"),
        ("claude-sonnet-4.5", "anthropic/claude-sonnet-4-6"),
    ] {
        assert_rejected(canonical, upstream);
    }
}

#[test]
fn anthropic_family_mismatch_is_rejected() {
    for (canonical, upstream) in [
        ("claude-haiku-5.5", "anthropic/claude-sonnet-5-5"),
        ("claude-sonnet-5.5", "claude-opus-5-5"),
        ("claude-fable-5.1", "claude-opus-5-1-thinking"),
        ("claude-3-haiku", "claude-3-opus-20240229"),
    ] {
        assert_rejected(canonical, upstream);
    }
}

#[test]
fn same_version_serving_variants_are_allowed() {
    for (canonical, upstream) in [
        ("claude-sonnet-4.5", "anthropic/claude-sonnet-4-5-low"),
        ("claude-opus-5.5", "claude-opus-5-5-high"),
        ("claude-fable-5.1", "claude-fable-5-1-thinking"),
        ("claude-sonnet-4.5-low", "claude-sonnet-4-5-high"),
    ] {
        assert_allowed(canonical, upstream);
    }
}

#[test]
fn opaque_or_incomplete_names_are_not_judged() {
    for (canonical, upstream) in [
        ("deepseek-v4.1-flash", "morph-dsv41flash"),
        ("deepseek-v4.1-flash-1017", "morph-dsv41flash-1017"),
        ("big-pickle", "big-pickle"),
        ("claude-sonnet", "claude-sonnet-4-6"),
        ("swe-2", "swe-2-high"),
    ] {
        assert_allowed(canonical, upstream);
    }
}

// WO-306 B1: every numeric version component is identity evidence, not just
// the first two.
#[test]
fn every_numeric_version_component_is_compared() {
    for (canonical, upstream) in [
        ("deepseek-v4.1.1-flash", "deepseek-v4.1.2-flash"),
        ("mistral-4.1.0", "mistral-4.1.1"),
        ("qwen-2.5.1", "qwen/qwen-2-5-3:free"),
    ] {
        assert_rejected(canonical, upstream);
    }
    for (canonical, upstream) in [
        ("deepseek-v4.1.1-flash", "DeepSeek/DeepSeek-V4_1_1-Flash"),
        ("mistral-4.1.0", "mistral-4-1"),
    ] {
        assert_allowed(canonical, upstream);
    }
}

// WO-306 B2: family/SKU tokens after the version, and extra tokens on either
// side, are identity evidence.
#[test]
fn post_version_and_extra_sku_tokens_are_compared() {
    for (canonical, upstream) in [
        (
            "llama-4-scout-17b-16e-instruct",
            "@cf/meta/llama-4-maverick-17b-16e-instruct",
        ),
        ("deepseek-v4.1-flash", "deepseek-v4.1-pro"),
        ("deepseek-v4.1-flash", "deepseek-vision-v4.1-flash"),
        ("deepseek-vision-v4.1-flash", "deepseek-v4.1-flash"),
        ("gemini-3.1-flash", "google/gemini-3-1-pro"),
        ("claude-opus-5.5", "claude-fable-5-5"),
    ] {
        assert_rejected(canonical, upstream);
    }
}

// WO-306 B3: generic (non-Claude) family tokens before the version must be
// compared, so removing the family comparison fails this test.
#[test]
fn non_claude_pre_version_family_mismatch_is_rejected() {
    for (canonical, upstream) in [
        ("deepseek-v4.1-flash", "qwen-v4.1-flash"),
        ("mistral-large-4", "mistralai/mistral-small-4"),
    ] {
        assert_rejected(canonical, upstream);
    }
}

// Only -low/-high/-thinking may differ; any other trailing token is a SKU.
#[test]
fn serving_variant_allowlist_is_exact() {
    for (canonical, upstream) in [
        ("gpt-5.1-codex", "openai/gpt-5.1-codex-max"),
        ("gpt-5.1", "gpt-5-1-mini"),
        ("claude-sonnet-4.5", "claude-sonnet-4-5-medium"),
        ("gemini-3.1", "gemini-3-1-pro"),
    ] {
        assert_rejected(canonical, upstream);
    }
    for sku in llmux_config::SKU_TOKENS {
        assert_rejected("acme-4.1", &format!("acme-4.1-{sku}"));
        assert_rejected(&format!("acme-4.1-{sku}"), "acme-4-1");
    }
    for variant in ["low", "high", "thinking"] {
        assert_allowed("acme-4.1", &format!("acme-4.1-{variant}"));
    }
}

// Claude tier tokens conflict even when one name omits the version.
#[test]
fn claude_tier_mismatch_without_version_is_rejected() {
    assert_rejected("claude-sonnet", "claude-opus-4-6");
}

// Vendor prefixes and packaging words on one side only are not evidence of a
// different model; production canonical rows rely on this.
#[test]
fn one_sided_vendor_and_packaging_tokens_are_not_judged() {
    for (canonical, upstream) in [
        ("runcrate-glm-5.3-flash", "zai-org/GLM-5.3-Flash"),
        ("llama-3.3-70b", "llama-3.3-70b-versatile"),
        (
            "deepseek-v4.1-flash-1017",
            "deepseek/deepseek-v4.1-flash-1017-free",
        ),
        ("gemini-3-flash", "gemini-3-flash-preview"),
        (
            "morph-kimi-k3-abliterated",
            "uniboshi/kimi-k3-abliterated-v1",
        ),
        ("runcrate-deepseek-v4.1-flash", "deepseek-v4.1-flash-free"),
    ] {
        assert_allowed(canonical, upstream);
    }
}

// Review round on 41a50ce: date detection must not depend on trailing `.0`
// components, and `v<N>` before the version is identity evidence (only a
// revision tag after the version run is ignored).
#[test]
fn split_date_detection_ignores_trailing_zero_components() {
    assert_allowed("acme-4.1.10.12", "acme-4.1.10.12.0");
    assert_rejected("deepseek-r1-05-28", "deepseek-r1");
}

#[test]
fn revision_tags_are_ignored_only_after_the_version() {
    assert_allowed("acme-4.1", "acme-4.1-v2");
    assert_rejected("acme-v10-4.1", "acme-v11-4.1");
}

// 2026-11-30 user decision: fast/ultrafast are serving-speed grades of the
// same version. They may fall back to the base model or to each other only
// when every version and date-snapshot token still matches; they never
// substitute across numeric versions, snapshots, or families.
#[test]
fn speed_grade_fallback_requires_the_same_version_and_snapshot() {
    for (canonical, upstream) in [
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-1017"),
        (
            "deepseek-v4.1-flash-10-17-fast",
            "deepseek-v4.1-flash-10-17",
        ),
        (
            "deepseek-v4.1-flash-1017-ultrafast",
            "deepseek/deepseek-v4.1-flash-1017-free",
        ),
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1017-fast"),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4.1-flash-1017-ultrafast",
        ),
        (
            "deepseek-v4.1-flash-1017-ultrafast",
            "deepseek-v4.1-flash-1017-fast",
        ),
    ] {
        assert_allowed(canonical, upstream);
    }

    for (canonical, upstream) in [
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-1028"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-0731"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash-1017-ultrafast", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.2-flash-1017"),
        ("deepseek-v4.1-flash-1017-fast", "qwen-v4.1-flash-1017"),
    ] {
        assert_rejected(canonical, upstream);
    }
}

#[test]
fn date_snapshots_are_not_substituted() {
    for (canonical, upstream) in [
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1028"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-0731"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash-1017"),
        ("deepseek-r1-05-28", "deepseek-r1"),
    ] {
        assert_rejected(canonical, upstream);
    }

    for (canonical, upstream) in [
        ("deepseek-r1-05-28", "deepseek/deepseek-r1-0528"),
        ("deepseek-r1-10-28", "deepseek/deepseek-r1-1028"),
        // 8-digit upstream revision pins are release metadata, not the
        // MMDD snapshot selectors the user rule covers: an undated
        // canonical alias may map to its dated upstream revision.
        ("claude-haiku-4.5", "claude-haiku-4-5-20251001"),
        ("claude-3-haiku", "claude-3-haiku-20240307"),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-ai/DeepSeek-V4.1-Flash-1017",
        ),
    ] {
        assert_allowed(canonical, upstream);
    }
}

// Family identity lives before the version run. A vendor prefix on one side
// (`nvidia-`) and post-version packaging tokens on the other (`-1t-a52b`)
// are not evidence of different models when the shared family and version
// match. Pre-version family differences and post-version size differences
// still reject.
#[test]
fn vendor_prefix_and_packaging_across_positions_are_not_family_conflicts() {
    assert_allowed(
        "nvidia-mistral-large-4",
        "mistralai/mistral-large-4-1t-a52b",
    );
    assert_rejected("nvidia-mistral-large-4", "qwen-mistral-large-4-1t-a52b");
    assert_rejected(
        "llama-4-scout-17b-16e-instruct",
        "llama-4-scout-70b-16e-instruct",
    );
}

// The importer must place a dated upstream under its dated canonical. The
// retarget helper is the single place that decides the dated spelling, so it
// also has to refuse every mix the guard rejects for another reason.
#[test]
fn snapshot_retarget_names_the_dated_canonical() {
    use llmux_config::snapshot_retarget;
    assert_eq!(
        snapshot_retarget("deepseek-v4.1-flash", "deepseek-v4-1-flash-1017").as_deref(),
        Some("deepseek-v4.1-flash-1017")
    );
    assert_eq!(
        snapshot_retarget("deepseek-v4.1-flash-fast", "deepseek-v4-1-flash-1017").as_deref(),
        Some("deepseek-v4.1-flash-1017-fast")
    );
    assert_eq!(
        snapshot_retarget(
            "deepseek-v4.1-flash-ultrafast",
            "deepseek-v4-1-flash-1017-fast"
        )
        .as_deref(),
        Some("deepseek-v4.1-flash-1017-ultrafast")
    );
    assert_eq!(
        snapshot_retarget("deepseek-v4-flash", "deepseek-ai/DeepSeek-V4-Flash-0731").as_deref(),
        Some("deepseek-v4-flash-0731")
    );
    // An undated upstream inside a dated canonical keeps the undated supply on
    // its own canonical instead of claiming a snapshot it does not serve.
    assert_eq!(
        snapshot_retarget("deepseek-v4.1-flash-1017", "deepseek/deepseek-v4.1-flash").as_deref(),
        Some("deepseek-v4.1-flash")
    );
    assert_eq!(
        snapshot_retarget(
            "deepseek-v4.1-flash-1017-fast",
            "deepseek/deepseek-v4.1-flash"
        )
        .as_deref(),
        Some("deepseek-v4.1-flash-fast")
    );
    assert_eq!(
        snapshot_retarget(
            "deepseek-v4.1-flash-1017-ultrafast",
            "deepseek-ai/DeepSeek-V4.1-Flash:free"
        )
        .as_deref(),
        Some("deepseek-v4.1-flash-ultrafast")
    );
    for (canonical, upstream) in [
        // Two different snapshots never mix.
        ("deepseek-v4.1-flash-1017", "deepseek-v4-1-flash-1028"),
        // Different numeric version or family.
        ("deepseek-v4.1-flash", "deepseek-v4-flash-0731"),
        ("deepseek-v4.1-flash", "deepseek-v4-1-pro-1017"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4-flash"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4-1-pro"),
        // Nothing to retarget: no snapshot on either side.
        ("deepseek-v4.1-flash", "deepseek/deepseek-v4.1-flash"),
        // Eight-digit revision pins and opaque names stay release metadata.
        ("claude-haiku-4.5", "claude-haiku-4-5-20251001"),
        ("plain", "vendor/anything-1017"),
    ] {
        assert_eq!(
            snapshot_retarget(canonical, upstream),
            None,
            "{canonical} -> {upstream}"
        );
    }
}

// A `:tag` is stripped from identity, so a snapshot must land inside the name
// and outside the tag or the generated canonical still reads as undated.
#[test]
fn snapshot_retarget_keeps_the_pricing_tag_outside_the_snapshot() {
    use llmux_config::snapshot_retarget;
    assert_eq!(
        snapshot_retarget("deepseek-v4.1-flash:free", "deepseek-v4-1-flash-1017").as_deref(),
        Some("deepseek-v4.1-flash-1017:free")
    );
    assert_eq!(
        snapshot_retarget(
            "deepseek-v4.1-flash-1017:free",
            "deepseek/deepseek-v4.1-flash"
        )
        .as_deref(),
        Some("deepseek-v4.1-flash:free")
    );
    assert_eq!(
        snapshot_retarget(
            "deepseek-v4.1-flash-1017-fast:free",
            "deepseek/deepseek-v4.1-flash"
        )
        .as_deref(),
        Some("deepseek-v4.1-flash-fast:free")
    );
}

// The same release written `YYYYMMDD` and `YYYY-MM-DD` is one revision pin,
// not an `MM-DD` selector: the year group is consumed whole.
#[test]
fn full_split_dates_are_revision_pins_not_mmdd_selectors() {
    assert_allowed("gpt-4.1-mini-20250414", "gpt-4.1-mini-2025-04-14");
    assert_allowed("claude-3-haiku-20240307", "claude-3-haiku-2024-03-07");
    assert_rejected("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-2025-10-17");
}

// A retargeted leg must satisfy the same guard the importer validates the
// emitted canonical with; otherwise the import emits a config that cannot load.
#[test]
fn every_retarget_target_passes_the_identity_guard() {
    let pairs = [
        ("deepseek-v4.1-flash", "deepseek-v4-1-flash-1017"),
        ("deepseek-v4.1-flash-fast", "deepseek-v4-1-flash-1017"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4-1-flash"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4-1-flash"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4-1-flash-1017"),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4-1-flash-1017-ultrafast",
        ),
        ("deepseek-v4.1-flash:free", "deepseek-v4-1-flash-1017"),
        ("deepseek-v4.1-flash-1017:free", "deepseek-v4-1-flash"),
    ];
    for (canonical, upstream) in pairs {
        let Some(target) = snapshot_retarget(canonical, upstream) else {
            continue;
        };
        assert!(
            model_identity_conflict(&target, upstream).is_none(),
            "retarget {canonical} -> {target} is rejected by the guard for {upstream}"
        );
    }
}

// 2026-11-30 user decision: explicitly configured higher versions only.
#[test]
fn explicit_upgrade_substitution_is_validated_narrowly() {
    fn parse_upgrade(
        request: &str,
        supply: &str,
    ) -> Result<RuntimeConfig, llmux_config::ConfigError> {
        std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
        let input = format!(
            r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "{request}"
[[models]]
name = "{supply}"
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{supply}"
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
"#
        );
        RuntimeConfig::parse(&input)
    }
    assert!(
        parse_upgrade("muse-spark-1.2", "muse-spark-1.3").is_ok(),
        "muse-spark-1.2 -> muse-spark-1.3 must be accepted: {:?}",
        parse_upgrade("muse-spark-1.2", "muse-spark-1.3").err()
    );
    assert!(parse_upgrade("muse-spark-1.2", "meta/muse-spark-1.3").is_err());
    for (request, supply) in [
        ("muse-spark-1.3", "muse-spark-1.2"),
        ("muse-spark-1.2", "muse-spark-1.2"),
        ("muse-spark-1.2", "other-spark-1.3"),
        ("muse-spark-1.2", "muse-spark-pro-1.3"),
        ("claude-haiku-4.5", "claude-sonnet-4.5"),
        ("sonnet-4.5", "sonnet-4.6"),
        ("deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1028"),
        ("muse-spark-1.2-fast", "muse-spark-1.3-fast"),
        ("muse-spark-1.2", "muse-spark-1.3-preview"),
        ("muse-spark-1.2", "muse-spark-1.3.1"),
        ("muse-spark-1.2-8", "muse-spark-1.3-8"),
        ("muse-spark-1.2-128", "muse-spark-1.3-128"),
        ("muse-spark-1.2-12345", "muse-spark-1.3-12345"),
        ("muse-spark-1.2-preview", "muse-spark-1.3-preview"),
        ("muse-spark-1.2-instruct", "muse-spark-1.3-instruct"),
        ("muse-spark-v1.2", "muse-spark-k1.3"),
        ("muse-spark-1.2", "muse-spark-v1.3"),
        ("muse-spark-beta1.2", "muse-spark-beta1.3"),
        ("muse-spark-rc1.2", "muse-spark-rc1.3"),
    ] {
        let error = parse_upgrade(request, supply)
            .err()
            .unwrap_or_else(|| panic!("{request} -> {supply} must be rejected"));
        let message = error.to_string();
        assert!(
            message.contains("model upgrade") || message.contains("globally unique"),
            "{request} -> {supply}: {message}"
        );
    }
}

fn parse_upgrade_pair(
    request: &str,
    supply: &str,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "{request}"
[[models]]
name = "{supply}"
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "{supply}"
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
"#
    );
    RuntimeConfig::parse(&input)
}

fn parse_upgrade_with_keys(
    request_keys: Option<&[&str]>,
    supply_keys: Option<&[&str]>,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_UPGRADE_KEY_A", "key-a");
    std::env::set_var("LLMUX_UPGRADE_KEY_B", "key-b");
    let keys = |keys: Option<&[&str]>| match keys {
        Some(keys) => format!(
            "allowed_keys = [{}]\n",
            keys.iter()
                .map(|key| format!("\"env:LLMUX_UPGRADE_KEY_{key}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => String::new(),
    };
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_UPGRADE_KEY_A", "env:LLMUX_UPGRADE_KEY_B"]
[[models]]
name = "muse-spark-1.2"
{}[[models]]
name = "muse-spark-1.3"
{}[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.3"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#,
        keys(request_keys),
        keys(supply_keys)
    );
    RuntimeConfig::parse(&input)
}

// 2026-12-01 review: omission keeps the legacy all-supply-legs behavior for a
// standard pair, but an explicit empty selection must not silently reopen them.
#[test]
fn standard_upgrade_empty_selection_is_rejected_and_omission_uses_supply_legs() {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = |selection: &str| {
        format!(
            r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.3"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
{selection}"#
        )
    };
    let config = RuntimeConfig::parse(&input(""))
        .unwrap_or_else(|error| panic!("an omitted selection must keep legacy behavior: {error}"));
    let request = config.model_names["muse-spark-1.2"];
    assert_eq!(config.model_upgrade_deployments[&request].len(), 1);
    let error = RuntimeConfig::parse(&input("supply_deployments = []"))
        .err()
        .unwrap_or_else(|| panic!("an explicit empty selection must be rejected"));
    assert!(error.to_string().contains("supply_deployments"), "{error}");
}

// 2026-11-30 review blocker: an upgrade must not expose a restricted supply to
// keys that only the request model allows.
#[test]
fn explicit_upgrade_requires_the_supply_allowed_keys_to_cover_the_request() {
    assert!(parse_upgrade_with_keys(Some(&["A"]), Some(&["A", "B"])).is_ok());
    assert!(parse_upgrade_with_keys(Some(&["A"]), None).is_ok());
    for (request, supply) in [
        (Some(&["A"][..]), Some(&["B"][..])),
        (Some(&["A", "B"][..]), Some(&["A"][..])),
        (None, Some(&["A"][..])),
    ] {
        let error = parse_upgrade_with_keys(request, supply)
            .err()
            .unwrap_or_else(|| panic!("{request:?} -> {supply:?} must be rejected"));
        assert!(
            error.to_string().contains("allowed_keys"),
            "{request:?} -> {supply:?}: {error}"
        );
    }
}

// 2026-11-30 review: a two-part version with a prefixed major or a zero minor
// is still the same two-part shape the rule accepts.
#[test]
fn explicit_upgrade_accepts_two_part_versions_with_prefix_or_zero_minor() {
    for (request, supply) in [
        ("muse-spark-1.0", "muse-spark-1.1"),
        ("muse-spark-1.9", "muse-spark-2.0"),
        ("vendor-muse-spark-v1.0", "vendor-muse-spark-v1.1"),
        ("muse-spark-1.2", "muse-spark-1.10"),
    ] {
        assert!(
            parse_upgrade_pair(request, supply).is_ok(),
            "{request} -> {supply} must be accepted: {:?}",
            parse_upgrade_pair(request, supply).err()
        );
    }
}

fn parse_upgrade_stream(
    request_stream: bool,
    supply_stream: bool,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "muse-spark-1.2"
[models.capabilities]
stream = {request_stream}
[[models]]
name = "muse-spark-1.3"
[models.capabilities]
stream = {supply_stream}
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.3"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
"#
    );
    RuntimeConfig::parse(&input)
}

// 2026-11-30 review: a streaming request model may not be paired with a
// non-streaming supply; the reverse and both-non-streaming are fine.
#[test]
fn explicit_upgrade_rejects_a_non_streaming_supply_for_a_streaming_request() {
    let error = parse_upgrade_stream(true, false)
        .err()
        .unwrap_or_else(|| panic!("streaming -> non-streaming must be rejected"));
    assert!(error.to_string().contains("streaming"), "{error}");
    assert!(parse_upgrade_stream(true, true).is_ok());
    assert!(parse_upgrade_stream(false, true).is_ok());
    assert!(parse_upgrade_stream(false, false).is_ok());
}

// 2026-12-01 user decision: overlapping upgrade graphs are allowed, but a
// request evaluates only its direct pair. A supply that is itself upgrade-only
// does not forward the request to the next hop. The request model keeps its
// own direct deployment here so the graph itself is servable.
#[test]
fn overlapping_upgrade_graph_is_not_transitive() {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "muse-spark-1.2"
[[models.deployments]]
id = "exact"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models]]
name = "muse-spark-1.4"
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.4"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
[[model_upgrades]]
request = "muse-spark-1.3"
supply = "muse-spark-1.4"
"#;
    let config = RuntimeConfig::parse(input)
        .unwrap_or_else(|error| panic!("an overlapping one-hop graph must parse: {error}"));
    let request = config.model_names["muse-spark-1.2"];
    assert!(
        config.model_upgrade_deployments[&request].is_empty(),
        "muse-spark-1.2 must not inherit muse-spark-1.4 through muse-spark-1.3"
    );
}

// 2026-12-01 review: with the one-hop rule, a request whose only supply is
// itself upgrade-only resolves to zero candidates. The model can never serve,
// so validation must reject the configuration instead of accepting a
// statically unservable model.
#[test]
fn upgrade_only_request_with_empty_one_hop_supply_is_rejected() {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "muse-spark-1.2"
[[models]]
name = "muse-spark-1.3"
[[models]]
name = "muse-spark-1.4"
[[models.deployments]]
id = "supply"
auth = "none"
provider = "openai_compat"
base_url = "https://example.com/v1"
upstream_model = "muse-spark-1.4"
[[model_upgrades]]
request = "muse-spark-1.2"
supply = "muse-spark-1.3"
[[model_upgrades]]
request = "muse-spark-1.3"
supply = "muse-spark-1.4"
"#;
    let error = RuntimeConfig::parse(input).err().unwrap_or_else(|| {
        panic!("a model with no direct leg and zero one-hop suppliers must be rejected")
    });
    assert!(
        error.to_string().contains("at least one deployment"),
        "{error}"
    );
}

fn parse_deepseek_upgrades(input: &str) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    RuntimeConfig::parse(input)
}

fn deepseek_config(upgrades: &str) -> String {
    format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "deepseek-v4-flash"
[[models.deployments]]
id = "exact-free"
auth = "none"
provider = "openai_compat"
base_url = "https://exact.example/v1"
upstream_model = "deepseek-v4-flash"
billing = "free"
[[models]]
name = "deepseek-v4-flash-0731"
[[models.deployments]]
id = "dahl-0731-free"
auth = "none"
provider = "openai_compat"
base_url = "https://dahl.example/v1"
upstream_model = "deepseek-v4-flash-0731"
billing = "free"
[[models.deployments]]
id = "paid-0731"
auth = "none"
provider = "openai_compat"
base_url = "https://paid.example/v1"
upstream_model = "deepseek-v4-flash-0731"
billing = "billed"
[[models]]
name = "deepseek-v4.1-flash"
[[models.deployments]]
id = "apinex-41-free"
auth = "none"
provider = "openai_compat"
base_url = "https://apinex.example/v1"
upstream_model = "deepseek-v4.1-flash"
billing = "free"
[[models]]
name = "deepseek-v4.1-flash-1017"
[[models.deployments]]
id = "packet-1017-free"
auth = "none"
provider = "openai_compat"
base_url = "https://packet.example/v1"
upstream_model = "deepseek-v4.1-flash-1017"
billing = "free"
[[models]]
name = "deepseek-v4-flash-0813"
[[models.deployments]]
id = "snapshot-0813"
auth = "none"
provider = "openai_compat"
base_url = "https://snapshot.example/v1"
upstream_model = "deepseek-v4-flash-0813"
billing = "free"
[[models]]
name = "deepseek-v4.2-flash"
[[models.deployments]]
id = "v42-free"
auth = "none"
provider = "openai_compat"
base_url = "https://v42.example/v1"
upstream_model = "deepseek-v4.2-flash"
billing = "free"
{upgrades}"#
    )
}

fn upgrade_ids(config: &RuntimeConfig, request: &str) -> Vec<String> {
    let request_idx = config.model_names[request];
    config.model_upgrade_deployments[&request_idx]
        .iter()
        .map(|idx| config.deployments[idx.0 as usize].id.to_string())
        .collect()
}

// 2026-12-01 user decision: only these four DeepSeek pairs may cross the
// snapshot/two-part-version shape, and each must name the economically vetted
// supply deployments instead of opening every leg on the supply canonical.
#[test]
fn approved_deepseek_upgrades_accept_multiple_supplies_and_selected_legs() {
    let input = deepseek_config(
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = ["dahl-0731-free"]
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4.1-flash"
supply_deployments = ["apinex-41-free"]
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4.1-flash-1017"
supply_deployments = ["packet-1017-free"]
[[model_upgrades]]
request = "deepseek-v4.1-flash"
supply = "deepseek-v4.1-flash-1017"
supply_deployments = ["packet-1017-free"]
"#,
    );
    let config = parse_deepseek_upgrades(&input)
        .unwrap_or_else(|error| panic!("approved DeepSeek upgrades must parse: {error}"));
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4-flash"),
        ["dahl-0731-free", "apinex-41-free", "packet-1017-free"]
    );
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4.1-flash"),
        ["packet-1017-free"]
    );
}

#[test]
fn deepseek_upgrades_require_selected_supply_legs() {
    for upgrades in [
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
"#,
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = []
"#,
    ] {
        let error = parse_deepseek_upgrades(&deepseek_config(upgrades))
            .err()
            .unwrap_or_else(|| panic!("an unscoped DeepSeek upgrade must be rejected"));
        assert!(error.to_string().contains("supply_deployments"), "{error}");
    }
}

#[test]
fn deepseek_upgrade_supply_legs_must_belong_to_the_supply_model() {
    let error = parse_deepseek_upgrades(&deepseek_config(
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = ["packet-1017-free"]
"#,
    ))
    .err()
    .unwrap_or_else(|| panic!("a leg outside the supply canonical must be rejected"));
    assert!(error.to_string().contains("supply model"), "{error}");
}

#[test]
fn unapproved_deepseek_directions_and_snapshots_stay_rejected() {
    // A same-line higher version is the standard upgrade shape from #248, not
    // one of the four 12/01 exceptions. It stays a valid shape and is still
    // only enabled by an explicit `[[model_upgrades]]` entry, so the case that
    // pins the exception list here is the cross-line shape (v4 -> v4.2).
    for (request, supply, leg, reason) in [
        (
            "deepseek-v4-flash-0731",
            "deepseek-v4-flash",
            "exact-free",
            "date snapshot selectors are never substituted",
        ),
        (
            "deepseek-v4.1-flash-1017",
            "deepseek-v4.1-flash",
            "apinex-41-free",
            "date snapshot selectors are never substituted",
        ),
        (
            "deepseek-v4-flash",
            "deepseek-v4-flash-0813",
            "snapshot-0813",
            "date snapshot selectors are never substituted",
        ),
        (
            "deepseek-v4-flash",
            "deepseek-v4.2-flash",
            "v42-free",
            "model shape is not an exact same-line version upgrade",
        ),
    ] {
        let input = deepseek_config(&format!(
            r#"
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
supply_deployments = ["{leg}"]
"#
        ));
        let error = parse_deepseek_upgrades(&input)
            .err()
            .unwrap_or_else(|| panic!("{request} <- {supply} must stay rejected"));
        let message = error.to_string();
        assert!(
            message.contains(reason),
            "{request} <- {supply} must be rejected by that shape check: {message}"
        );
        assert!(
            !message.contains("must name deployments of the supply model"),
            "{request} <- {supply} must not fail only on leg ownership: {message}"
        );
    }
}

#[test]
fn deepseek_same_line_upgrade_beyond_the_four_pairs_is_shape_valid_when_configured() {
    // #248 keeps same-line higher versions a valid shape for any explicitly
    // configured pair. The 12/01 decision only widens the shape exceptions for
    // the four pairs, so this boundary is pinned separately: a later reading of
    // "only four pairs" would fail here instead of silently tightening #248.
    let config = parse_deepseek_upgrades(&deepseek_config(
        r#"
[[model_upgrades]]
request = "deepseek-v4.1-flash"
supply = "deepseek-v4.2-flash"
supply_deployments = ["v42-free"]
"#,
    ))
    .unwrap_or_else(|error| panic!("a same-line higher version is a valid shape: {error}"));
    assert_eq!(upgrade_ids(&config, "deepseek-v4.1-flash"), ["v42-free"]);
}

#[test]
fn deepseek_overlapping_graph_does_not_add_the_next_hop() {
    let input = deepseek_config(
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4.1-flash"
supply_deployments = ["apinex-41-free"]
[[model_upgrades]]
request = "deepseek-v4.1-flash"
supply = "deepseek-v4.1-flash-1017"
supply_deployments = ["packet-1017-free"]
"#,
    );
    let config = parse_deepseek_upgrades(&input).unwrap();
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4-flash"),
        ["apinex-41-free"]
    );
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4.1-flash"),
        ["packet-1017-free"]
    );
}

fn parse_variant_upgrade(
    request: &str,
    supply: &str,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    parse_variant_upgrade_selection(
        request,
        supply,
        r#"supply_deployments = ["variant-supply"]"#,
    )
}

fn parse_variant_upgrade_selection(
    request: &str,
    supply: &str,
    selection: &str,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "{request}"
[[models]]
name = "{supply}"
[[models.deployments]]
id = "variant-supply"
auth = "none"
provider = "openai_compat"
base_url = "https://variant.example/v1"
upstream_model = "{supply}"
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
{selection}
"#
    );
    RuntimeConfig::parse(&input)
}

// 2026-12-04 user decision ("속도+추론 변형 모두 허용"): speed and reasoning
// variants of the same numeric version and date snapshot may serve each
// other through an explicit `[[model_upgrades]]` pair.
#[test]
fn variant_substitution_within_one_version_and_snapshot_is_allowed() {
    for (request, supply) in [
        ("acme-4.1-fast", "acme-4.1"),
        ("acme-4.1-ultrafast", "acme-4.1"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-1017"),
        (
            "deepseek-v4.1-flash-1017-ultrafast",
            "deepseek-v4.1-flash-1017",
        ),
        ("deepseek-v4.1-flash-fast", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash-ultrafast", "deepseek-v4.1-flash"),
        ("acme-4.1-low", "acme-4.1-high"),
        ("acme-4.1-high", "acme-4.1-low"),
        ("acme-4.1-thinking", "acme-4.1"),
        (
            "deepseek-v4.1-flash-1017-thinking",
            "deepseek-v4.1-flash-1017",
        ),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4.1-flash-1017-ultrafast",
        ),
        (
            "deepseek-v4.1-flash-1017-ultrafast",
            "deepseek-v4.1-flash-1017-fast",
        ),
    ] {
        assert!(
            parse_variant_upgrade(request, supply).is_ok(),
            "{request} -> {supply} must be accepted: {:?}",
            parse_variant_upgrade(request, supply).err()
        );
    }
}

#[test]
fn variant_substitution_still_rejects_other_versions_snapshots_families_and_tiers() {
    for (request, supply) in [
        ("acme-4.1-fast", "acme-4.2"),
        ("acme-4.1-fast", "acme-4.2-fast"),
        ("acme-4.1-fast", "other-4.1-fast"),
        ("acme-4.1-fast", "other-4.1"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-1028"),
        (
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4.1-flash-1028-fast",
        ),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-0731"),
        ("deepseek-v4.1-flash-1017-fast", "qwen-v4.1-flash-1017"),
        ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-pro-1017"),
        ("claude-sonnet-4.5-fast", "claude-opus-4.5"),
        ("claude-sonnet-4.5-fast", "claude-haiku-4-5"),
        ("acme-4.1-low", "acme-4.2-high"),
        ("acme-4.1-thinking", "other-4.1"),
    ] {
        let error = parse_variant_upgrade(request, supply)
            .err()
            .unwrap_or_else(|| panic!("{request} -> {supply} must be rejected"));
        assert!(
            error.to_string().contains("model upgrade"),
            "{request} -> {supply}: {error}"
        );
    }
}

#[test]
fn variant_substitution_keeps_strict_version_packaging_and_numeric_shape_guards() {
    let mut wrong = Vec::new();
    for (request, supply, expected_reason) in [
        (
            "acme-fast",
            "acme",
            "model shape is not an exact same-line version upgrade",
        ),
        (
            "acme-4-fast",
            "acme-4",
            "model shape is not an exact same-line version upgrade",
        ),
        (
            "acme-4.1-preview-fast",
            "acme-4.1-preview",
            "packaging tokens are not upgrade substitutions",
        ),
        (
            "acme-4.1-128-fast",
            "acme-4.1-128",
            "model shape is not an exact same-line version upgrade",
        ),
        (
            "acme-4-fast-1",
            "acme-4.1",
            "serving variants substitute only within one version and snapshot",
        ),
        (
            "acme-4.1-10-fast-17",
            "acme-4.1-10-17",
            "serving variants substitute only within one version and snapshot",
        ),
    ] {
        match parse_variant_upgrade(request, supply) {
            Ok(_) => wrong.push(format!("{request} -> {supply} was accepted")),
            Err(error) if !error.to_string().contains(expected_reason) => wrong.push(format!(
                "{request} -> {supply} missed {expected_reason:?}: {error}"
            )),
            Err(_) => {}
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// A variant pair never falls back to every supply deployment: the operator
// names the legs, so an unpriced supply is not opened by sharing the model.
#[test]
fn variant_substitution_requires_named_supply_legs() {
    for selection in ["", "supply_deployments = []"] {
        let error = parse_variant_upgrade_selection("acme-4.1-fast", "acme-4.1", selection)
            .err()
            .unwrap_or_else(|| panic!("an unscoped variant pair must be rejected"));
        assert!(error.to_string().contains("supply_deployments"), "{error}");
    }
}

// The same-variant supply is chosen before the substitute when both exist.
#[test]
fn same_variant_supply_is_ordered_before_the_substitute() {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "acme-4.1-fast"
[[models.deployments]]
id = "exact-fast"
auth = "none"
provider = "openai_compat"
base_url = "https://exact.example/v1"
upstream_model = "acme-4.1-fast"
[[models]]
name = "acme-4.1"
[[models.deployments]]
id = "base"
auth = "none"
provider = "openai_compat"
base_url = "https://base.example/v1"
upstream_model = "acme-4.1"
[[model_upgrades]]
request = "acme-4.1-fast"
supply = "acme-4.1"
supply_deployments = ["base"]
"#;
    let config = RuntimeConfig::parse(input)
        .unwrap_or_else(|error| panic!("a variant upgrade must parse: {error}"));
    let request = config.model_names["acme-4.1-fast"];
    let candidates: Vec<String> = config
        .deployment_candidates(request)
        .map(|idx| config.deployments[idx.0 as usize].id.to_string())
        .collect();
    assert_eq!(candidates, ["exact-fast", "base"]);
    assert_eq!(upgrade_ids(&config, "acme-4.1-fast"), ["base"]);
}

#[test]
fn approved_deepseek_upgrade_pairs_still_pass() {
    let input = deepseek_config(
        r#"
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4-flash-0731"
supply_deployments = ["dahl-0731-free"]
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4.1-flash"
supply_deployments = ["apinex-41-free"]
[[model_upgrades]]
request = "deepseek-v4-flash"
supply = "deepseek-v4.1-flash-1017"
supply_deployments = ["packet-1017-free"]
[[model_upgrades]]
request = "deepseek-v4.1-flash"
supply = "deepseek-v4.1-flash-1017"
supply_deployments = ["packet-1017-free"]
"#,
    );
    let config = parse_deepseek_upgrades(&input)
        .unwrap_or_else(|error| panic!("approved DeepSeek upgrades must parse: {error}"));
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4-flash"),
        ["dahl-0731-free", "apinex-41-free", "packet-1017-free"]
    );
    assert_eq!(
        upgrade_ids(&config, "deepseek-v4.1-flash"),
        ["packet-1017-free"]
    );
}

// 2026-12-03 user decision (WO-OPENDESIGN-MAX-20261203): the eco serving leg
// may attach to the ci deepseek advertising SKUs. The exception is an exact
// (request, supply) allowlist and never changes the rule for any other pair.
const ECO_UPSTREAM: &str = "deepseek-v4.1-flash-eco";

fn assert_conflict(canonical: &str, upstream: &str, expected: llmux_config::IdentityConflict) {
    assert_eq!(
        model_identity_conflict(canonical, upstream),
        Some(expected),
        "{canonical} -> {upstream}"
    );
}

#[test]
fn eco_upstream_exception_allows_the_advertising_skus() {
    let pairs = [
        ("deepseek-v4.1-flash", ECO_UPSTREAM),
        ("deepseek-v4.1-flash-1017", ECO_UPSTREAM),
        ("deepseek-v4-flash", ECO_UPSTREAM),
        ("deepseek-v4-flash-0731", ECO_UPSTREAM),
    ];
    for (canonical, upstream) in pairs {
        assert_eq!(
            model_identity_conflict(canonical, upstream),
            None,
            "{canonical} should accept {upstream}"
        );
        assert_allowed(canonical, upstream);
    }
}

#[test]
fn eco_upstream_exception_does_not_allow_empty_names() {
    // An empty canonical model name is rejected by config validation before the
    // identity rule runs; an empty upstream is rejected by the deployment rule.
    let empty_name = parse_pair("", ECO_UPSTREAM)
        .err()
        .unwrap_or_else(|| panic!("an empty model name must not load"));
    assert!(
        empty_name
            .to_string()
            .contains("model names and aliases must be nonempty"),
        "{empty_name}"
    );
    let empty_upstream = parse_pair("deepseek-v4-flash", "")
        .err()
        .unwrap_or_else(|| panic!("an empty upstream_model must not load"));
    assert!(
        empty_upstream
            .to_string()
            .contains("upstream_model must not be empty"),
        "{empty_upstream}"
    );
    // Neither is an exception pair, so the pure rule stays opaque, not allowed.
    assert_eq!(model_identity_conflict("", ECO_UPSTREAM), None);
    assert_eq!(model_identity_conflict(ECO_UPSTREAM, ""), None);
}

#[test]
fn eco_upstream_exception_is_one_directional() {
    // eco as the requested name, a plain SKU as its supply: still a conflict.
    for plain in [
        "deepseek-v4.1-flash-1017",
        "deepseek-v4-flash",
        "deepseek-v4-flash-0731",
    ] {
        assert_conflict(ECO_UPSTREAM, plain, llmux_config::IdentityConflict::Version);
    }
    // eco as a request with a plain supply is rejected at the config boundary.
    assert_rejected(ECO_UPSTREAM, "deepseek-v4-flash");
    // A plain pair that only looks similar is not an exception either.
    assert_rejected("deepseek-v4-flash-0731", "deepseek-v4.1-flash");
}

#[test]
fn eco_upstream_exception_leaves_other_pairs_unchanged() {
    assert_conflict(
        "deepseek-v4-flash",
        "deepseek-v4.1-flash-1017",
        llmux_config::IdentityConflict::Version,
    );
    // Versions are compared first, so this cross-family pair reports Version.
    assert_conflict(
        "deepseek-v4-flash",
        "kimi-k2.7-code",
        llmux_config::IdentityConflict::Version,
    );
    assert_conflict(
        "deepseek-v4.1-flash",
        "kimi-k2.7-code",
        llmux_config::IdentityConflict::Version,
    );
    // Same version, different family: Family.
    assert_conflict(
        "deepseek-v4.1-flash",
        "deepseek-v4.1-pro",
        llmux_config::IdentityConflict::Family,
    );
    // A non-listed deepseek SKU is not an exception.
    assert_conflict(
        "deepseek-v4.1-pro",
        ECO_UPSTREAM,
        llmux_config::IdentityConflict::Family,
    );
    assert_conflict(
        "deepseek-v4-flash-1017",
        ECO_UPSTREAM,
        llmux_config::IdentityConflict::Version,
    );
    // eco with a namespace or pricing tag is still the listed upstream.
    assert_allowed(
        "deepseek-v4-flash",
        "deepseek-ai/deepseek-v4.1-flash-eco:free",
    );
}

#[test]
fn approved_upgrade_shape_exceptions_still_route_exact_first() {
    use llmux_config::{approved_upgrade_shape_exception, exact_first_upgrade_shape_exception};
    for (request, supply) in [
        ("deepseek-v4-flash", "deepseek-v4-flash-0731"),
        ("deepseek-v4-flash", "deepseek-v4.1-flash"),
        ("deepseek-v4-flash", "deepseek-v4.1-flash-1017"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash-1017"),
    ] {
        assert!(approved_upgrade_shape_exception(request, supply));
        assert!(exact_first_upgrade_shape_exception(request, supply));
    }
    // eco pairs are routing exceptions only; they never become upgrade pairs.
    assert!(!approved_upgrade_shape_exception(
        "deepseek-v4-flash",
        ECO_UPSTREAM
    ));
    assert!(!exact_first_upgrade_shape_exception(
        "deepseek-v4-flash",
        ECO_UPSTREAM
    ));
}

fn parse_variant_upgrade_upstream(
    request: &str,
    supply: &str,
    upstream: &str,
) -> Result<RuntimeConfig, llmux_config::ConfigError> {
    std::env::set_var("LLMUX_MODEL_IDENTITY_TEST_KEY", "test-secret");
    let input = format!(
        r#"[server]
client_keys = ["env:LLMUX_MODEL_IDENTITY_TEST_KEY"]
[[models]]
name = "{request}"
[[models]]
name = "{supply}"
[[models.deployments]]
id = "variant-supply"
auth = "none"
provider = "openai_compat"
base_url = "https://variant.example/v1"
upstream_model = "{upstream}"
[[model_upgrades]]
request = "{request}"
supply = "{supply}"
supply_deployments = ["variant-supply"]
"#
    );
    RuntimeConfig::parse(&input)
}

#[test]
fn eco_upgrade_supply_is_checked_against_the_ultimate_request() {
    let error = parse_variant_upgrade_upstream(
        "deepseek-v4.1-flash-1017-fast",
        "deepseek-v4.1-flash-1017",
        ECO_UPSTREAM,
    )
    .err()
    .unwrap_or_else(|| panic!("an unlisted fast variant must not reach the eco upstream"));
    assert!(
        error.to_string().contains("eco upstream"),
        "the rejection should name the eco boundary: {error}"
    );

    assert!(
        parse_variant_upgrade_upstream(
            "deepseek-v4.1-flash-1017-fast",
            "deepseek-v4.1-flash-1017",
            "deepseek-v4.1-flash-1017",
        )
        .is_ok(),
        "the genuine same-snapshot supply stays accepted"
    );
    assert!(
        parse_variant_upgrade_upstream(
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash-1017",
            ECO_UPSTREAM,
        )
        .is_ok(),
        "an approved request may use the eco upstream through an explicit upgrade"
    );
}
