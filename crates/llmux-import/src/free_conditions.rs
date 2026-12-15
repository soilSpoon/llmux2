//! Reviewed per-provider free-tier conditions. Every row cites an official
//! source; the footnote ids match `docs/free-providers.md`.
//! The table gives the emitted config the limits a provider documents so the
//! gateway throttles a free leg client-side instead of learning the cap from
//! a 429, marks Kilo anonymous access free without an operator flag, and stamps
//! `expires_at` on time-boxed free offers so parked legs do not keep taking
//! requests after the promo ends.
//!
//! Only limits `QuotaSpec` can express are emitted: rpm/rpd/tpm/tpd plus
//! fixed anchored windows. Calendar-monthly caps and rows whose real window
//! shape or phase is unverified stay on the closest safe sliding bound —
//! each row's comment records the real limit; upgrading them to fixed
//! windows needs per-provider evidence of the reset phase.

/// One provider's documented free-tier conditions, keyed on the connection's
/// base URL host.
pub(super) struct Conditions {
    /// Exact base URL host the row applies to — substring matches would let
    /// `notfreemodel.in` or `openrouter.ai.evil.com` take another host's caps.
    pub host: &'static str,
    /// Only legs whose upstream model leaf starts with this prefix qualify
    /// (Cohere's Command A family, per [C1]).
    pub model_prefix: Option<&'static str>,
    /// `model_prefix` names the whole model leaf, not a family prefix.
    pub model_exact: bool,
    /// Only legs without a credential qualify (per-IP anonymous allowances).
    pub anonymous_only: bool,
    /// Whether matching alone marks the leg `billing = "free"` — only for
    /// plan-independent free offers. Key-gated providers whose free and paid
    /// plans share a host never set this; their free state needs
    /// `--free-providers` evidence.
    pub asserts_free: bool,
    /// Deployment `quota` fields to emit on a free leg. When `shared` names a
    /// family they become the `[[shared_quotas]]` spec instead — the
    /// documented limit is one account-wide allowance, not one per leg.
    pub quota: &'static [(&'static str, u32)],
    /// `[[shared_quotas]]` family name matching legs bind, `Some` when the
    /// row's cap is a per-account (or per-IP) allowance rather than per
    /// model. The gateway scopes the family by credential — or provider +
    /// base URL for anonymous legs — so two keys never share a window.
    pub shared: Option<&'static str>,
    /// RFC3339 `expires_at` for time-boxed free offers, stamped on free legs.
    pub expires_at: Option<&'static str>,
}

const TABLE: &[Conditions] = &[
    // Kilo anonymous access: 200 requests/hour/IP [K2]. QuotaSpec has no
    // hourly window; rpm=3 admits at most 180/hour — the closest bound that
    // never exceeds the real cap. Keyed requests do not share the anonymous
    // allowance, so this is anonymous-only.
    Conditions {
        host: "ai-gateway.kilo.ai",
        model_prefix: None,
        model_exact: false,
        anonymous_only: true,
        asserts_free: true,
        quota: &[("rpm", 3)],
        shared: Some("kilo-anonymous"),
        expires_at: None,
    },
    // Experiential free core: 10 requests and 250K input tokens per minute
    // per model, 1M input+output tokens a day shared across the account
    // [XE1]. Past the allowance calls continue on credits, so the shared
    // daily bound stops below the ceiling. Only `xplabs::FREE` models reach
    // a free leg on this host; free-only routing needs the token cap here.
    Conditions {
        host: "api.experientiallabs.ai",
        model_prefix: None,
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[("rpm", 10), ("tpm", 250_000), ("tpd", 900_000)],
        shared: Some("experiential-free-core"),
        expires_at: None,
    },
    // Groq Free plan, `qwen/qwen3.8-27b`: 10 RPM / 100 RPD / 8K TPM / 200K
    // TPD per organization [R1]. Limits differ per model, so the row matches
    // that leaf exactly; plan-gated, so the free tag still needs
    // --free-providers evidence naming the key.
    Conditions {
        host: "api.groq.com",
        model_prefix: Some("qwen3.8-27b"),
        model_exact: true,
        anonymous_only: false,
        asserts_free: false,
        quota: &[("rpm", 10), ("rpd", 100), ("tpm", 8_000), ("tpd", 200_000)],
        shared: None,
        expires_at: None,
    },
    // freemodel.in Free plan: 30 RPM / 400K TPM / 1M tokens per rolling
    // 30-day cycle [F2]. The cycle anchor is account-specific, so use the
    // closest safe sliding token bound: 33,333 tokens/day never exceeds the
    // average monthly allowance. Plan-gated — a key could be on a paid plan,
    // so the free tag still needs --free-providers evidence.
    Conditions {
        host: "freemodel.in",
        model_prefix: None,
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[("rpm", 30), ("tpm", 400_000), ("tpd", 33_333)],
        shared: Some("freemodel-free"),
        expires_at: None,
    },
    // Cohere trial Command A family: 20 RPM [C1]. The 1,000 calls/month
    // cap has no verified reset phase, so no client-side monthly cap is
    // emitted. [C1] rates the Command A family only, so the row is scoped
    // to `command-a*` leaves.
    Conditions {
        host: "api.cohere.ai",
        model_prefix: Some("command-a"),
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[("rpm", 20)],
        shared: Some("cohere-trial"),
        expires_at: None,
    },
    // SambaNova free tier: 20 RPM / 20 RPD / 200K TPD [S1].
    Conditions {
        host: "api.sambanova.ai",
        model_prefix: None,
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[("rpm", 20), ("rpd", 20), ("tpd", 200_000)],
        shared: Some("sambanova-free"),
        expires_at: None,
    },
    // packet.ai Token Factory: $0 until 2026-12-16, then paid [P1]. Rate
    // limit and exact cutoff time unverified — the free legs conservatively
    // expire at the start of the stated end date.
    Conditions {
        host: "api.packet.ai",
        model_prefix: None,
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[],
        shared: None,
        expires_at: Some("2026-12-16T00:00:00Z"),
    },
    // Alibaba DashScope: each model has its own free token allowance and
    // billing switches to pay-as-you-go once it is used [A1]. The cap and
    // its reset are not yet reviewed, so the row states none: the importer
    // keeps these legs billed (`policy::billed`) until a reviewed cap is
    // added here; if one were marked free without a cap, the gateway would
    // rank it below stated free legs.
    Conditions {
        host: "dashscope-intl.aliyuncs.com",
        model_prefix: None,
        model_exact: false,
        anonymous_only: false,
        asserts_free: false,
        quota: &[],
        shared: None,
        expires_at: None,
    },
];

/// Whether the reviewed table states an allowance for this leg: a token
/// or spend cap the gateway can meter. A row with no cap is a free offer
/// whose end is unknown.
pub(super) fn has_allowance(base_url: &str, model: &str) -> bool {
    lookup(base_url, model, false)
        .is_some_and(|cond| !cond.quota.is_empty() || cond.shared.is_some())
}

/// The conditions matching a leg, if any row applies.
pub(super) fn lookup(base_url: &str, model: &str, anonymous: bool) -> Option<&'static Conditions> {
    let host = crate::policy::host(base_url);
    let leaf = model.rsplit('/').next().unwrap_or(model);
    TABLE.iter().find(|cond| {
        host == cond.host
            && (!cond.anonymous_only || anonymous)
            && cond
                .model_prefix
                .is_none_or(|prefix| match cond.model_exact {
                    true => leaf == prefix,
                    false => leaf.starts_with(prefix),
                })
    })
}

/// Whether the row alone marks this leg free (plan-independent offers only).
pub(super) fn asserts_free(base_url: &str, model: &str, anonymous: bool) -> bool {
    lookup(base_url, model, anonymous).is_some_and(|cond| cond.asserts_free)
}
