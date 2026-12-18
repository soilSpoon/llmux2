//! Conservative model identity comparison between a canonical model name and a
//! deployment's `upstream_model`.
//!
//! Both names are normalized (ASCII case, `/` namespace, `:` tag, and
//! `-`/`_`/`.` separators), then split into three kinds of evidence:
//!
//! - the numeric version run (every component, trailing `.0` ignored),
//! - identity tokens (family, SKU, vendor, and packaging words), and
//! - snapshot tokens (valid compact or split release dates), and
//! - ignored tokens: the serving-variant allowlist [`SERVING_VARIANTS`],
//!   other all-digit release metadata, `v<N>` revision tags after the version
//!   run, and the `free` pricing tag.
//!
//! The names conflict when any version component or release-date snapshot
//! differs or appears on only one side, when each side has
//! an identity token the other lacks (`scout` vs `maverick`, `deepseek` vs
//! `qwen`), or when a token from [`SKU_TOKENS`] appears on only one side
//! (`flash` vs `flash-vision`, `codex` vs `codex-max`). An unknown token on
//! only one side, such as a vendor prefix (`runcrate-`, `deepseek-ai`) or a
//! packaging word (`preview`, `instruct`, `fp8`), is not explicit evidence of
//! another model and is accepted.
//!
//! A name without a version token yields no comparable evidence (opaque or
//! incomplete) and is not judged, except that differing Claude tier tokens
//! always conflict.
//!
//! An explicit `[[model_upgrades]]` pair has its own lane. A strictly higher
//! same-line version is one valid shape ([`upgrade_substitution_conflict`]).
//! A serving-variant pair is the other: one or both names carry a serving
//! variant and, without the variants, both name the same exact two-part-version
//! model without packaging or extra numeric tokens. Any other pair is rejected.

use std::collections::BTreeSet;

/// Trailing serving variants that may differ between canonical and upstream
/// names of the same model. Nothing else is ignored.
pub const SERVING_VARIANTS: [&str; 5] = ["low", "high", "thinking", "fast", "ultrafast"];

/// Words that name a distinct model tier, size, modality, or line. One of
/// these on only one side is an explicit SKU mismatch.
pub const SKU_TOKENS: [&str; 32] = [
    "haiku",
    "sonnet",
    "opus",
    "fable",
    "scout",
    "maverick",
    "behemoth",
    "pro",
    "flash",
    "lite",
    "mini",
    "nano",
    "max",
    "plus",
    "ultra",
    "medium",
    "small",
    "large",
    "tiny",
    "micro",
    "air",
    "vision",
    "vl",
    "omni",
    "audio",
    "image",
    "coder",
    "codex",
    "embed",
    "embedding",
    "reasoner",
    "nemotron",
];

const CLAUDE_TIERS: [&str; 4] = ["haiku", "sonnet", "opus", "fable"];

/// Packaging words that change what a name offers without changing its model
/// line. An explicit upgrade pair never carries one on either side.
const PACKAGING_TOKENS: [&str; 10] = [
    "preview",
    "instruct",
    "fp8",
    "turbo",
    "versatile",
    "beta",
    "alpha",
    "rc",
    "latest",
    "experimental",
];

/// Why two names cannot be the same model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityConflict {
    Version,
    Family,
}

impl IdentityConflict {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Version => "different numeric model versions",
            Self::Family => "different model families or SKUs",
        }
    }
}

/// Returns the explicit conflict between `canonical` and `upstream`, or `None`
/// when they agree or either name is too opaque to compare.
pub fn model_identity_conflict(canonical: &str, upstream: &str) -> Option<IdentityConflict> {
    if eco_upstream_identity_exception(canonical, upstream) {
        return None;
    }
    let canonical = normalized_tokens(canonical);
    let upstream = normalized_tokens(upstream);
    if claude_tier_conflict(&canonical, &upstream) {
        return Some(IdentityConflict::Family);
    }
    let canonical = parse(&canonical)?;
    let upstream = parse(&upstream)?;
    if canonical.version != upstream.version || canonical.snapshots != upstream.snapshots {
        return Some(IdentityConflict::Version);
    }
    family_conflict(&canonical, &upstream).then_some(IdentityConflict::Family)
}

/// Whether comparable identity evidence proves that `upstream` is not the
/// canonical model's own serving variant. Opaque upstream IDs return false:
/// a direct deployment's operator-chosen alias must not be demoted merely
/// because the gateway cannot compare it.
pub fn known_variant_upstream_mismatch(canonical: &str, upstream: &str) -> bool {
    let canonical_tokens = normalized_tokens(canonical);
    let upstream_tokens = normalized_tokens(upstream);
    if claude_tier_conflict(&canonical_tokens, &upstream_tokens) {
        return true;
    }
    let (Some(canonical_identity), Some(upstream_identity)) =
        (parse(&canonical_tokens), parse(&upstream_tokens))
    else {
        return false;
    };
    if canonical_identity.version != upstream_identity.version
        || canonical_identity.snapshots != upstream_identity.snapshots
        || family_conflict(&canonical_identity, &upstream_identity)
    {
        return true;
    }
    serving_variant_tokens(&canonical_tokens) != serving_variant_tokens(&upstream_tokens)
}

/// Family evidence lives before the version run and is compared per position:
/// a vendor prefix on one side (`nvidia-`) does not conflict with post-version
/// packaging tokens (`-1t-a52b`) on the other.
fn family_conflict(canonical: &Identity, upstream: &Identity) -> bool {
    let family_both_differ = has_excess(&canonical.family, &upstream.family)
        && has_excess(&upstream.family, &canonical.family);
    let post_both_differ =
        has_excess(&canonical.post, &upstream.post) && has_excess(&upstream.post, &canonical.post);
    let canonical_tokens: BTreeSet<&String> = canonical.family.union(&canonical.post).collect();
    let upstream_tokens: BTreeSet<&String> = upstream.family.union(&upstream.post).collect();
    let one_sided_sku = canonical_tokens
        .difference(&upstream_tokens)
        .chain(upstream_tokens.difference(&canonical_tokens))
        .any(|token| SKU_TOKENS.contains(&token.as_str()));
    family_both_differ || post_both_differ || one_sided_sku
}

/// Why an explicit lower→higher version substitution cannot be configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeSubstitutionConflict {
    NotStrictUpgrade,
    Family,
    Snapshot,
    ClaudeTier,
    ServingVariant,
    Packaging,
    AmbiguousShape,
}

/// Operator-approved exceptions to the strict same-line shape. Listing a pair
/// here never enables it by itself; the operator still has to configure the
/// exact `[[model_upgrades]]` pair and select its supply deployments.
pub struct ApprovedUpgradeShapeException {
    pub request: &'static str,
    pub supply: &'static str,
    /// Whether this operator-approved pair keeps every eligible same-version
    /// deployment ahead of upgrade supply instead of using legacy free-first
    /// class ordering.
    pub exact_first: bool,
}

pub const APPROVED_UPGRADE_SHAPE_EXCEPTIONS: [ApprovedUpgradeShapeException; 4] = [
    ApprovedUpgradeShapeException {
        request: "deepseek-v4-flash",
        supply: "deepseek-v4-flash-0731",
        exact_first: true,
    },
    ApprovedUpgradeShapeException {
        request: "deepseek-v4-flash",
        supply: "deepseek-v4.1-flash",
        exact_first: true,
    },
    ApprovedUpgradeShapeException {
        request: "deepseek-v4-flash",
        supply: "deepseek-v4.1-flash-1017",
        exact_first: true,
    },
    ApprovedUpgradeShapeException {
        request: "deepseek-v4.1-flash",
        supply: "deepseek-v4.1-flash-1017",
        exact_first: true,
    },
];

/// Operator-approved request names that the `deepseek-v4.1-flash-eco` serving
/// leg may attach to (2026-12-03 user decision, ci deepseek advertising SKUs).
/// Only the identity rule is relaxed for these exact pairs. They are not
/// upgrade pairs and never enter [`APPROVED_UPGRADE_SHAPE_EXCEPTIONS`]. The
/// exception is directional: the eco name is accepted only as `upstream`.
pub const ECO_UPSTREAM_IDENTITY_EXCEPTIONS: [&str; 4] = [
    "deepseek-v4.1-flash",
    "deepseek-v4.1-flash-1017",
    "deepseek-v4-flash",
    "deepseek-v4-flash-0731",
];

/// The single approved eco upstream.
pub const ECO_UPSTREAM_MODEL: &str = "deepseek-v4.1-flash-eco";

/// Whether `canonical` (request) may be served by the eco `upstream`, compared
/// with the same normalization the identity rule applies (ASCII case,
/// namespace, `:tag`, and `-`/`_`/`.` separators).
pub(crate) fn is_eco_upstream_model(upstream: &str) -> bool {
    normalized_tokens(upstream) == normalized_tokens(ECO_UPSTREAM_MODEL)
}

pub(crate) fn eco_upstream_identity_exception(canonical: &str, upstream: &str) -> bool {
    if !is_eco_upstream_model(upstream) {
        return false;
    }
    let canonical_tokens = normalized_tokens(canonical);
    ECO_UPSTREAM_IDENTITY_EXCEPTIONS
        .iter()
        .any(|request| canonical_tokens == normalized_tokens(request))
}

/// The `model` a client is told it was served by, given the request SKU and
/// the `model` string the upstream actually answered with. The eco leg
/// answers with its own name; for the operator-approved pairs
/// ([`ECO_UPSTREAM_IDENTITY_EXCEPTIONS`]) the response `model` is restored
/// to the requested SKU so the call stays tied to the SKU the buyer asked
/// for. Any other upstream answer is passed through unchanged so a
/// mis-served response stays visible (MODEL-IDENTITY-RULES §11).
pub fn restored_response_model<'a>(request: &'a str, served: &'a str) -> Option<&'a str> {
    eco_upstream_identity_exception(request, served).then_some(request)
}

pub fn approved_upgrade_shape_exception(request: &str, supply: &str) -> bool {
    APPROVED_UPGRADE_SHAPE_EXCEPTIONS
        .iter()
        .any(|exception| exception.request == request && exception.supply == supply)
}

pub fn exact_first_upgrade_shape_exception(request: &str, supply: &str) -> bool {
    APPROVED_UPGRADE_SHAPE_EXCEPTIONS.iter().any(|exception| {
        exception.exact_first && exception.request == request && exception.supply == supply
    })
}

impl UpgradeSubstitutionConflict {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotStrictUpgrade => "supply is not a strictly higher version of the request",
            Self::Family => "different model families or SKUs",
            Self::Snapshot => "date snapshot selectors are never substituted",
            Self::ClaudeTier => "Claude tier substitutions are not approved",
            Self::ServingVariant => {
                "serving variants substitute only within one version and snapshot"
            }
            Self::Packaging => "packaging tokens are not upgrade substitutions",
            Self::AmbiguousShape => "model shape is not an exact same-line version upgrade",
        }
    }
}

/// Returns why `supply` may not explicitly serve requests for `request`, or
/// `None` for one of two shapes: the same model line, same two-part version
/// shape, no snapshot or serving variant, and a strictly higher version; or a
/// [`variant_substitution_pair`] whose stripped names keep an exact two-part
/// version, matching snapshots, and no packaging or extra numeric tokens. This
/// deliberately does not infer quality or compatibility from ordering; it only
/// validates an operator-approved pair.
pub fn upgrade_substitution_conflict(
    request: &str,
    supply: &str,
) -> Option<UpgradeSubstitutionConflict> {
    if approved_upgrade_shape_exception(request, supply) {
        return None;
    }
    if request == supply
        || request.contains('/')
        || request.contains(':')
        || supply.contains('/')
        || supply.contains(':')
    {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    }
    let request_tokens = normalized_tokens(request);
    let supply_tokens = normalized_tokens(supply);
    if request_tokens
        .iter()
        .chain(&supply_tokens)
        .any(|token| SERVING_VARIANTS.contains(&token.as_str()))
    {
        if !variant_pair_tokens(&request_tokens, &supply_tokens) {
            return Some(UpgradeSubstitutionConflict::ServingVariant);
        }
        if unstripped_version_or_snapshot_differs(&request_tokens, &supply_tokens) {
            return Some(UpgradeSubstitutionConflict::ServingVariant);
        }
        if request_tokens
            .iter()
            .chain(&supply_tokens)
            .any(|token| is_packaging_token(token))
        {
            return Some(UpgradeSubstitutionConflict::Packaging);
        }
        if !valid_variant_shape(&strip_serving_variants(&request_tokens)) {
            return Some(UpgradeSubstitutionConflict::AmbiguousShape);
        }
        return None;
    }
    if request_tokens
        .iter()
        .chain(&supply_tokens)
        .any(|token| CLAUDE_TIERS.contains(&token.as_str()))
    {
        return Some(UpgradeSubstitutionConflict::ClaudeTier);
    }
    if request_tokens
        .iter()
        .chain(&supply_tokens)
        .any(|token| is_packaging_token(token))
    {
        return Some(UpgradeSubstitutionConflict::Packaging);
    }
    let (Some(request_identity), Some(supply_identity)) =
        (parse(&request_tokens), parse(&supply_tokens))
    else {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    };
    if !request_identity.snapshots.is_empty() || !supply_identity.snapshots.is_empty() {
        return Some(UpgradeSubstitutionConflict::Snapshot);
    }
    if request_identity.family != supply_identity.family
        || request_identity.post != supply_identity.post
    {
        return Some(UpgradeSubstitutionConflict::Family);
    }
    if request_tokens.len() != supply_tokens.len() {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    }
    let Some((version_start, request_version)) = two_part_version(&request_tokens) else {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    };
    let Some((supply_start, supply_version)) = two_part_version(&supply_tokens) else {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    };
    if version_start != supply_start {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    }
    if version_prefix(&request_tokens[version_start])
        != version_prefix(&supply_tokens[version_start])
    {
        return Some(UpgradeSubstitutionConflict::AmbiguousShape);
    }
    // Exact same token shape outside the two version components, and no extra
    // all-digit token at any length: `-128` or `-12345` is ambiguity, not
    // release metadata, in this strict lane.
    for (index, token) in request_tokens.iter().enumerate() {
        if index == version_start || index == version_start + 1 {
            continue;
        }
        if *token != supply_tokens[index]
            || token.bytes().all(|byte| byte.is_ascii_digit())
            || supply_tokens[index]
                .bytes()
                .all(|byte| byte.is_ascii_digit())
        {
            return Some(UpgradeSubstitutionConflict::AmbiguousShape);
        }
    }
    if supply_version <= request_version {
        return Some(UpgradeSubstitutionConflict::NotStrictUpgrade);
    }
    None
}

/// Whether an explicit `[[model_upgrades]]` pair is a serving-variant
/// substitution: at least one side carries a [`SERVING_VARIANTS`] token and,
/// with every serving-variant token removed, the two names are the identical
/// model: same tokens in the same order, so the same family, SKU, numeric
/// version and date-snapshot selectors. A pair whose stripped names differ
/// (another version, snapshot, family or SKU) is not a pair.
pub fn variant_substitution_pair(request: &str, supply: &str) -> bool {
    variant_pair_tokens(&normalized_tokens(request), &normalized_tokens(supply))
}

/// Whether `reported` names the same serving model as the one `registered`
/// stands for, under the identity rules this config already applies. The leaf
/// after the vendor namespace and `:tag`, ASCII case and `-`/`_`/`.`
/// separators do not distinguish names (`normalized_tokens`); the approved
/// eco pair is one model in either position
/// (`eco_upstream_identity_exception`); a `-fast`-style serving variant
/// substitutes the same model (`variant_substitution_pair`); and two names
/// that both carry comparable identity evidence and do not conflict are the
/// same model (`model_identity_conflict`). Opaque names that differ, and any
/// version, snapshot or family conflict, are different models.
pub fn same_serving_model(registered: &str, reported: &str) -> bool {
    if eco_upstream_identity_exception(registered, reported)
        || eco_upstream_identity_exception(reported, registered)
    {
        return true;
    }
    let registered_tokens = normalized_tokens(registered);
    let reported_tokens = normalized_tokens(reported);
    registered_tokens == reported_tokens
        || variant_pair_tokens(&registered_tokens, &reported_tokens)
        || (parse(&registered_tokens).is_some()
            && parse(&reported_tokens).is_some()
            && model_identity_conflict(registered, reported).is_none())
}

fn variant_pair_tokens(request: &[String], supply: &[String]) -> bool {
    if !has_serving_variant(request) && !has_serving_variant(supply) {
        return false;
    }
    strip_serving_variants(request) == strip_serving_variants(supply)
}

fn has_serving_variant(tokens: &[String]) -> bool {
    tokens.iter().any(|token| is_serving_variant(token))
}

/// The name without its serving-variant tokens, as owned strings so the two
/// sides compare without borrowing from either input.
fn strip_serving_variants(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .filter(|token| !is_serving_variant(token))
        .cloned()
        .collect()
}

fn unstripped_version_or_snapshot_differs(request: &[String], supply: &[String]) -> bool {
    let (Some(request_identity), Some(supply_identity)) = (parse(request), parse(supply)) else {
        return false;
    };
    request_identity.version != supply_identity.version
        || request_identity.snapshots != supply_identity.snapshots
}

fn valid_variant_shape(tokens: &[String]) -> bool {
    let Some((version_start, _)) = two_part_version_allowing_snapshots(tokens) else {
        return false;
    };
    let snapshot_positions = snapshot_positions_after(tokens, version_start + 2);
    !tokens.iter().enumerate().any(|(index, token)| {
        index != version_start
            && index != version_start + 1
            && token.bytes().all(|byte| byte.is_ascii_digit())
            && !snapshot_positions.contains(&index)
    })
}

fn snapshot_positions_after(tokens: &[String], start: usize) -> BTreeSet<usize> {
    let mut positions = BTreeSet::new();
    let mut index = start;
    while index < tokens.len() {
        if compact_snapshot(&tokens[index]) {
            positions.insert(index);
            index += 1;
            continue;
        }
        if index + 1 < tokens.len() && valid_month_day(&tokens[index], &tokens[index + 1]) {
            positions.insert(index);
            positions.insert(index + 1);
            index += 2;
            continue;
        }
        index += 1;
    }
    positions
}

fn is_serving_variant(token: &str) -> bool {
    SERVING_VARIANTS.contains(&token)
}

/// Packaging word, including one attached to the version (`beta1`, `rc2`),
/// which marks a different offering even inside one model line.
fn is_packaging_token(token: &str) -> bool {
    PACKAGING_TOKENS.iter().any(|packaging| {
        token == *packaging
            || (token.starts_with(packaging)
                && token[packaging.len()..]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit()))
    })
}

/// The alphabetic marker of a version token (`v4` -> `v`); empty for a bare
/// number. Two paired names must carry the same marker, so `v1.2` never pairs
/// with `k1.3`.
fn version_prefix(token: &str) -> &str {
    version_start(token)
        .map(|(prefix, _)| prefix)
        .unwrap_or_default()
}

/// The raw two-part numeric version run of an upgrade pair, read from the
/// tokens rather than the identity-normalized version: `1.0` keeps its zero
/// minor, and `v4.1` keeps its prefixed major. Exactly two components are
/// accepted, and the component after them must not be numeric.
fn two_part_version(tokens: &[String]) -> Option<(usize, (u64, u64))> {
    two_part_version_shape(tokens, false)
}

fn two_part_version_allowing_snapshots(tokens: &[String]) -> Option<(usize, (u64, u64))> {
    two_part_version_shape(tokens, true)
}

fn two_part_version_shape(
    tokens: &[String],
    allow_snapshot_trailer: bool,
) -> Option<(usize, (u64, u64))> {
    let start = tokens
        .iter()
        .position(|token| version_start(token).is_some())?;
    let (_, major) = version_start(&tokens[start])?;
    let minor = tokens.get(start + 1)?;
    if minor.is_empty() || minor.len() > 2 || !minor.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if tokens
        .get(start + 2)
        .is_some_and(|next| next.bytes().all(|byte| byte.is_ascii_digit()))
        && !(allow_snapshot_trailer && starts_snapshot_at(tokens, start + 2))
    {
        return None;
    }
    Some((start, (major, minor.parse().ok()?)))
}

fn starts_snapshot_at(tokens: &[String], index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    compact_snapshot(token)
        || tokens
            .get(index + 1)
            .is_some_and(|day| valid_month_day(token, day))
}

/// Returns the canonical spelling a deployment leg belongs to when the only
/// identity difference is the release-date snapshot. An undated canonical
/// (`deepseek-v4.1-flash`) retargets a dated upstream to its dated canonical
/// (`deepseek-v4.1-flash-1017`), and a dated canonical retargets an undated
/// upstream to the undated one. A trailing serving variant stays last
/// (`deepseek-v4.1-flash-1017-fast` / `deepseek-v4.1-flash-fast`).
///
/// A different version, family, or SKU, two different snapshots, or a snapshot
/// this name cannot express is not retargeted: that leg stays where it is so
/// configuration validation reports the real mismatch instead of the importer
/// inventing a model or mixing `1017` with `0731`.
pub fn snapshot_retarget(canonical: &str, upstream: &str) -> Option<String> {
    let canonical_tokens = normalized_tokens(canonical);
    let upstream_tokens = normalized_tokens(upstream);
    if claude_tier_conflict(&canonical_tokens, &upstream_tokens) {
        return None;
    }
    let canonical_identity = parse(&canonical_tokens)?;
    let upstream_identity = parse(&upstream_tokens)?;
    if canonical_identity.version != upstream_identity.version
        || family_conflict(&canonical_identity, &upstream_identity)
    {
        return None;
    }
    match (
        canonical_identity.snapshots.len(),
        upstream_identity.snapshots.len(),
    ) {
        // Undated canonical, dated upstream: name the dated canonical.
        (0, 1) => {
            let snapshot = upstream_identity.snapshots.iter().next()?;
            Some(with_snapshot(canonical, snapshot))
        }
        // Dated canonical, undated upstream: the undated supply keeps its own
        // canonical rather than claiming a snapshot it does not serve.
        (1, 0) => {
            let snapshot = canonical_identity.snapshots.iter().next()?;
            without_snapshot(canonical, snapshot)
        }
        _ => None,
    }
}

/// Split a `:tag` off the final name component. Identity parsing ignores the
/// tag, so a snapshot must be inserted into the untagged name and the tag
/// reattached: `deepseek-v4.1-flash:free` → `deepseek-v4.1-flash-1017:free`.
fn split_tag(canonical: &str) -> (&str, &str) {
    match canonical.rsplit_once(':') {
        Some((base, tag)) => (base, tag),
        None => (canonical, ""),
    }
}

fn join_tag(base: String, tag: &str) -> String {
    if tag.is_empty() {
        base
    } else {
        format!("{base}:{tag}")
    }
}

/// Append the snapshot before a trailing serving variant so the speed grade
/// survives. `deepseek-v4.1-flash-fast` → `deepseek-v4.1-flash-1017-fast`.
fn with_snapshot(canonical: &str, snapshot: &str) -> String {
    let (name, tag) = split_tag(canonical);
    for variant in SERVING_VARIANTS {
        if let Some(base) = name.strip_suffix(&format!("-{variant}")) {
            return join_tag(format!("{base}-{snapshot}-{variant}"), tag);
        }
    }
    join_tag(format!("{name}-{snapshot}"), tag)
}

/// Drop a trailing `-<snapshot>` selector, keeping a serving variant last:
/// `deepseek-v4.1-flash-1017-fast` → `deepseek-v4.1-flash-fast`. A selector
/// this name cannot drop whole (no token boundary) yields `None`.
fn without_snapshot(canonical: &str, snapshot: &str) -> Option<String> {
    let (name, tag) = split_tag(canonical);
    let (base, tail) = name.rsplit_once(&format!("-{snapshot}"))?;
    let keep_tail = tail.is_empty()
        || tail
            .strip_prefix('-')
            .is_some_and(|variant| SERVING_VARIANTS.contains(&variant));
    keep_tail.then(|| join_tag(format!("{base}{tail}"), tag))
}

fn serving_variant_tokens(tokens: &[String]) -> BTreeSet<&str> {
    tokens
        .iter()
        .map(String::as_str)
        .filter(|token| SERVING_VARIANTS.contains(token))
        .collect()
}

fn has_excess(own: &BTreeSet<String>, other: &BTreeSet<String>) -> bool {
    own.iter().any(|token| !other.contains(token))
}

struct Identity {
    version: Vec<u64>,
    snapshots: BTreeSet<String>,
    family: BTreeSet<String>,
    post: BTreeSet<String>,
}

fn normalized_tokens(raw: &str) -> Vec<String> {
    let leaf = raw.trim().rsplit('/').next().unwrap_or_default();
    let leaf = leaf.split(':').next().unwrap_or_default();
    leaf.split(['-', '_', '.'])
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn parse(tokens: &[String]) -> Option<Identity> {
    let start = tokens
        .iter()
        .position(|token| version_start(token).is_some())?;
    let (prefix, major) = version_start(&tokens[start])?;
    let mut version = vec![major];
    let mut end = start + 1;
    while end < tokens.len() && version_component(&tokens[end]) && !split_date_at(tokens, end) {
        version.push(tokens[end].parse().ok()?);
        end += 1;
    }
    while version.len() > 1 && version.last() == Some(&0) {
        version.pop();
    }
    let mut family: BTreeSet<String> = tokens[..start]
        .iter()
        .filter(|token| !is_ignored(token))
        .cloned()
        .collect();
    if !matches!(prefix, "" | "v" | "m" | "k") {
        family.insert(prefix.to_owned());
    }
    let post: BTreeSet<String> = tokens[end..]
        .iter()
        .filter(|token| !is_ignored(token) && !is_revision_tag(token))
        .cloned()
        .collect();
    let snapshots = snapshot_tokens(&tokens[end..]);
    Some(Identity {
        version,
        snapshots,
        family,
        post,
    })
}

/// A token that opens a version run: a bare 1–2 digit number (`4`) or an
/// alphabetic prefix followed by exactly one digit (`v4`, `r1`, `qwen3`).
fn version_start(token: &str) -> Option<(&str, u64)> {
    if version_component(token) {
        return token.parse().ok().map(|value| ("", value));
    }
    let digits = token.bytes().rev().take_while(u8::is_ascii_digit).count();
    if digits != 1 || digits == token.len() {
        return None;
    }
    let (prefix, digit) = token.split_at(token.len() - 1);
    if !prefix.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    digit.parse().ok().map(|value| (prefix, value))
}

fn version_component(token: &str) -> bool {
    (1..=2).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_digit())
}

/// `MM-DD` release date at `index` that ends the numeric run, e.g. the
/// `05-28` in `deepseek-r1-05-28`. Trailing `0` components after the day do
/// not change the answer, matching the version's trailing-zero rule.
fn split_date_at(tokens: &[String], index: usize) -> bool {
    let (Some(month), Some(day)) = (tokens.get(index), tokens.get(index + 1)) else {
        return false;
    };
    let terminates = tokens[(index + 2).min(tokens.len())..]
        .iter()
        .take_while(|next| version_component(next))
        .all(|next| next.bytes().all(|byte| byte == b'0'));
    terminates
        && month.len() == 2
        && day.len() == 2
        && month.parse::<u64>().is_ok_and(|m| (1..=12).contains(&m))
        && day.parse::<u64>().is_ok_and(|d| (1..=31).contains(&d))
}

/// Exact release-date snapshot selectors after the version run. Compact MMDD
/// spellings (`1017`, `0528`) and split `MM-DD` spellings carry the same
/// evidence, so `r1-05-28` and `r1-0528` compare equal. Eight-digit revision
/// pins (`20251001`) and other numeric tokens remain release metadata: an
/// undated canonical alias may map to its dated upstream revision, while the
/// MMDD selectors distinguish buyer-facing SKUs (`1017` vs `1028`/`0731`).
fn snapshot_tokens(tokens: &[String]) -> BTreeSet<String> {
    let mut snapshots = BTreeSet::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        // A full split date (`2025-04-14`) is a revision pin, not an `MM-DD`
        // selector: consume the whole group so its month/day are not read as a
        // standalone selector against a compact `YYYYMMDD` spelling.
        if full_date_year(token)
            && index + 2 < tokens.len()
            && valid_month_day(&tokens[index + 1], &tokens[index + 2])
        {
            index += 3;
            continue;
        }
        if compact_snapshot(token) {
            snapshots.insert(token.clone());
            index += 1;
            continue;
        }
        if index + 1 < tokens.len() && valid_month_day(token, &tokens[index + 1]) {
            snapshots.insert(format!("{}{}", token, tokens[index + 1]));
            index += 2;
            continue;
        }
        index += 1;
    }
    snapshots
}

/// A four-digit `YYYY` year token that opens a full split date.
fn full_date_year(token: &str) -> bool {
    token.len() == 4
        && token.bytes().all(|byte| byte.is_ascii_digit())
        && (token.starts_with("19") || token.starts_with("20"))
}

fn compact_snapshot(token: &str) -> bool {
    let bytes = token.as_bytes();
    if !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    bytes.len() == 4 && valid_month_day_bytes(bytes[0], bytes[1], bytes[2], bytes[3])
}

fn valid_month_day_bytes(month_tens: u8, month_ones: u8, day_tens: u8, day_ones: u8) -> bool {
    let month = (month_tens - b'0') * 10 + (month_ones - b'0');
    let day = (day_tens - b'0') * 10 + (day_ones - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn valid_month_day(month: &str, day: &str) -> bool {
    month.len() == 2
        && day.len() == 2
        && month.bytes().all(|byte| byte.is_ascii_digit())
        && day.bytes().all(|byte| byte.is_ascii_digit())
        && month.parse::<u64>().is_ok_and(|m| (1..=12).contains(&m))
        && day.parse::<u64>().is_ok_and(|d| (1..=31).contains(&d))
}

/// Serving variants, the `free` pricing tag, and all-digit release metadata
/// outside the version run.
fn is_ignored(token: &str) -> bool {
    SERVING_VARIANTS.contains(&token)
        || token == "free"
        || token.bytes().all(|byte| byte.is_ascii_digit())
}

/// `v<N>` revision tag; ignored only after the version run. Before the
/// version it stays identity evidence (`acme-v10-4.1` vs `acme-v11-4.1`).
fn is_revision_tag(token: &str) -> bool {
    token
        .strip_prefix('v')
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

fn claude_tier(tokens: &[String]) -> Option<&str> {
    if !tokens.iter().any(|token| token == "claude") {
        return None;
    }
    tokens
        .iter()
        .map(String::as_str)
        .find(|token| CLAUDE_TIERS.contains(token))
}

fn claude_tier_conflict(canonical: &[String], upstream: &[String]) -> bool {
    matches!(
        (claude_tier(canonical), claude_tier(upstream)),
        (Some(a), Some(b)) if a != b
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_reasons_are_distinct() {
        assert_ne!(
            IdentityConflict::Version.reason(),
            IdentityConflict::Family.reason()
        );
    }

    #[test]
    fn variant_upstream_mismatch_requires_comparable_evidence() {
        for (canonical, upstream, expected) in [
            ("acme-4.1-fast", "acme-4.1", true),
            ("acme-4.1-fast", "acme-4.1-high", true),
            ("acme-4.1-fast", "acme-4.2-fast", true),
            ("acme-4.1-fast", "acme-4.1-fast", false),
            ("acme-4.1-fast", "provider-native-fast-alias", false),
            ("acme-4.1-fast", "acme-4.1-fast-experimental", false),
        ] {
            assert_eq!(
                known_variant_upstream_mismatch(canonical, upstream),
                expected,
                "{canonical} vs {upstream}"
            );
        }
    }

    #[test]
    fn variant_substitution_keeps_strict_version_packaging_and_numeric_shape_guards() {
        for (request, supply, expected) in [
            (
                "acme-fast",
                "acme",
                UpgradeSubstitutionConflict::AmbiguousShape,
            ),
            (
                "acme-4-fast",
                "acme-4",
                UpgradeSubstitutionConflict::AmbiguousShape,
            ),
            (
                "acme-4.1-preview-fast",
                "acme-4.1-preview",
                UpgradeSubstitutionConflict::Packaging,
            ),
            (
                "acme-4.1-128-fast",
                "acme-4.1-128",
                UpgradeSubstitutionConflict::AmbiguousShape,
            ),
            (
                "acme-4-fast-1",
                "acme-4.1",
                UpgradeSubstitutionConflict::ServingVariant,
            ),
            (
                "acme-4.1-10-fast-17",
                "acme-4.1-10-17",
                UpgradeSubstitutionConflict::ServingVariant,
            ),
        ] {
            assert_eq!(
                upgrade_substitution_conflict(request, supply),
                Some(expected),
                "{request} -> {supply}"
            );
        }
        for (request, supply) in [
            ("acme-4.1-fast", "acme-4.1"),
            ("acme-4.1-low", "acme-4.1-high"),
            ("deepseek-v4.1-flash-1017-fast", "deepseek-v4.1-flash-1017"),
            (
                "deepseek-v4.1-flash-10-17-fast",
                "deepseek-v4.1-flash-10-17",
            ),
        ] {
            assert_eq!(
                upgrade_substitution_conflict(request, supply),
                None,
                "{request} -> {supply}"
            );
        }
    }

    #[test]
    fn variant_pair_strips_only_serving_variants() {
        for (request, supply, expected) in [
            ("acme-4.1", "acme-4.1", false),
            ("acme-4.1", "acme-4.2", false),
            ("acme-4.1-fast", "acme-4.1", true),
            ("acme-4.1-fast", "acme-4.1-fast", true),
            ("acme-4.1-fast", "acme-4.1-ultrafast", true),
            ("acme-4.1-fast", "acme-4.2-ultrafast", false),
            ("acme-4.1-fast", "acme-4.1-low-preview-ultrafast", false),
            ("acme-4.1-fast", "acme-4.1-pro", false),
            ("acme-4.1-low", "acme-4.1-high", true),
            ("acme-4.1-thinking", "acme-4.1-fast", true),
            (
                "deepseek-v4.1-flash-1017-fast",
                "deepseek-v4.1-flash-1017",
                true,
            ),
            (
                "deepseek-v4.1-flash-1017-fast",
                "deepseek-v4.1-flash-1017-ultrafast",
                true,
            ),
            (
                "deepseek-v4.1-flash-1017-fast",
                "deepseek-v4.1-flash-1028-ultrafast",
                false,
            ),
            (
                "deepseek-v4.1-flash-1017-fast",
                "deepseek-v4.1-flash-fast",
                false,
            ),
            ("claude-sonnet-4.5-low", "claude-opus-4.5-high", false),
        ] {
            assert_eq!(
                variant_substitution_pair(request, supply),
                expected,
                "{request} <-> {supply}"
            );
        }
    }

    #[test]
    fn canonical_names_in_another_case_or_serving_variant_are_one_model() {
        for (registered, reported) in [
            ("deepseek-v4.1-flash", "DeepSeek-V4.1-Flash"),
            ("deepseek-v4.1-flash", "vendor/deepseek-v4.1-flash"),
            ("deepseek-v4.1-flash", "deepseek-v4.1-flash:free"),
            ("deepseek-v4.1-flash", "deepseek-v4.1-flash-fast"),
            ("deepseek-v4.1-flash-eco", "deepseek-v4.1-flash"),
            ("deepseek-v4.1-flash", "deepseek-v4.1-flash-eco"),
            ("deepseek-v4-flash", "deepseek-v4.1-flash-eco"),
        ] {
            assert!(
                same_serving_model(registered, reported),
                "{registered} and {reported}"
            );
        }
        for (registered, reported) in [
            ("deepseek-v4.1-flash", "DeepSeek-V4.2-Flash"),
            ("deepseek-v4.1-flash", "deepseek-v4.1-pro"),
            ("deepseek-v4.1-flash", "another-model"),
            ("upstream", "other"),
            ("upstream", "upstream-pro"),
        ] {
            assert!(
                !same_serving_model(registered, reported),
                "{registered} and {reported} differ"
            );
        }
    }

    #[test]
    fn pure_function_matches_config_boundary_cases() {
        assert_eq!(model_identity_conflict("4-1-flash", "4.1-flash"), None);
        assert_eq!(
            model_identity_conflict("4-5", "4.6"),
            Some(IdentityConflict::Version)
        );
        assert_eq!(
            model_identity_conflict("deepseek-v4.1-flash", "deepseek-v4.1-pro"),
            Some(IdentityConflict::Family)
        );
        assert_eq!(model_identity_conflict("big-pickle", "big-pickle"), None);
    }
}

#[cfg(test)]
mod restored_response_model_tests {
    use super::*;

    #[test]
    fn eco_answers_are_restored_for_every_approved_request() {
        for request in ECO_UPSTREAM_IDENTITY_EXCEPTIONS {
            assert_eq!(
                restored_response_model(request, ECO_UPSTREAM_MODEL),
                Some(request)
            );
        }
    }

    #[test]
    fn other_upstream_answers_pass_through() {
        assert_eq!(
            restored_response_model("deepseek-v4.1-flash", "deepseek-v4.1-flash-1017"),
            None
        );
        assert_eq!(
            restored_response_model("kimi-k2.7-code", ECO_UPSTREAM_MODEL),
            None
        );
        assert_eq!(restored_response_model("deepseek-v4.1-flash", ""), None);
    }
}
