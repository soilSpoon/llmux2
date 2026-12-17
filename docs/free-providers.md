# Official free API providers

Research snapshot: **2026-11-20** for the standing provider comparison; the
temporary-offer scan was refreshed **2026-12-17** and is configured in
[`examples/llmux.free-providers.example.toml`](../examples/llmux.free-providers.example.toml),
a separate sample because it needs five extra provider keys the quickstart does
not. Official pages were
retrieved with `curl -L -sS`; quotations below are the text returned, not remembered
quotas. Free offers and catalogs change. A documented API is not a promise of
capacity, production suitability, permission to resell, or identical models to an
OmniRoute bridge. **Unverified** means do not budget capacity or enable that offer
on the strength of this document.

The compatibility/config sections now include explicit keyless deployment support.
AI Horde's current official OpenAPI schema was rechecked for anonymous auth.

Only official API keys or explicitly documented anonymous access qualify. Do not
use playground internals, TLS impersonation, MITM, or consumer OAuth tokens in a
third-party client. Browser login to obtain an official API key is different from
replaying a consumer product's OAuth credentials. Codex and Morph are outside
this research; Gemini credential mapping is being handled separately. Factory is
excluded. No accounts were created and no paid inference was performed.

## Temporary free offers (promotions that appear and expire)

Promotions like XPLabs' 48-hour free windows recur: a provider lists a model at
100% off for a short time, then it reverts to paid or disappears. Track them as
deployments with `expires_at`, not as a separate list, so the same routing,
limits and stats machinery covers them.

- **Configure with an end time.** `expires_at = <RFC 3339 timestamp>` on
  `[[models.deployments]]` makes the deployment permanently ineligible once the
  promo ends — skipped like a disabled deployment, without consuming an attempt
  or recording a failure — until config changes via `/admin/reload` or restart.
  Use the provider's stated end time; when a promo lists none, pick a short
  conservative expiry (e.g. a few days) and let the tracker extend it.
- **Watch via `/admin/deployments`.** Each deployment reports `expires_at`
  and `expired`, so a tracking job reads live state instead of parsing
  `llmux.toml`. An external tracker (scheduled check of provider
  pricing/model pages, or a human filing a change) adds the deployment, sets or
  extends `expires_at`, and `POST /admin/reload`s — no restart, no downtime.
- **Expiry is not the only signal.** Promos can also end by rate-limiting
  harder or withdrawing the model; the existing cooldown and quota
  observation path handles those and fails over, so `expires_at` only needs to
  cover the announced end.
- **Priority:** give promo deployments low `priority` (tried last) unless the
  goal is to burn the free window first — the quota-expiry-first ordering
  already prefers allowances that lapse sooner.

### Runtime free-catalog discovery

Providers with a machine-readable free catalog (OpenCode Zen, Kilo and
OrcaRouter's anonymous free package) no longer need a config edit per model
addition or removal: a `[[free_catalogs]]` entry makes the server poll the
provider's catalog itself.

```toml
[[free_catalogs]]
id = "zen"
kind = "opencode_zen"          # catalog shape and free-marker rule, fixed in code
shared_quota = "opencode-free" # every discovered leg draws on this family
poll_interval_secs = 3600      # default; how often the catalog is re-read
```

- **Fail closed, always.** Only a model whose free signal is explicit in the
  provider's own metadata is registered `billing = "free"` — Zen: chat type
  with an explicit zero input and output price (any stated cache price zero);
  Kilo: an explicit `isFree` true whose `expiration_date` has not passed;
  OrcaRouter: an explicit `is_free_tier` true inside a `success` answer whose
  package is `active`. A missing, ambiguous or unparseable signal never
  registers, so nothing discovered can leak into paid spend.
- **Alias means the upstream model id.** For `kind = "orcarouter_free"`, the
  entry's `free_alias` is both the `model` the discovered leg dials and the
  name `<prefix>-<sanitized alias>` it appears under; a padded alias is
  trimmed, and a repeated alias registers once. The aggregator's own rotating
  `orcarouter/free` alias is never registered. This catalog needs a
  `credential` when it keeps the default gateway, because its legs dial
  `https://api.orcarouter.ai/v1`; the OpenCode Zen and Kilo anonymous lanes
  need none.
- **Last known good.** The discovered set is persisted to
  `llmux-free-catalogs.json` beside the config file. A failed, timed-out or
  malformed fetch changes nothing: the cached set keeps serving, and a
  restart serves the cache from its first build. A changed set rebuilds
  routing through the same path as `/admin/reload`.
- **Static config wins.** A written `[[models]]` entry of the same generated
  name (`<prefix>-<sanitized upstream id>`) shadows the discovered one, so an
  operator can always pin or override a lane. Once discovery is enabled the
  matching static entries can simply be dropped.
- **Never OpenRouter.** `openrouter.ai` and its subdomains are rejected as
  catalog URLs at config load.
- New providers join by adding a `kind` (its catalog default, deployment
  adapter and parsing rule) in code; XPLabs, NVIDIA NIM and freemodel.in are
  candidates once their catalogs carry an explicit machine-readable free
  marker.

### Offers tracked on 2026-12-17

The 2026-12-17 reconciliation rechecked the five configured suppliers and kept
OpenRouter excluded. The example contains **36 temporary/free deployments**
across those providers (31 live, plus five ended or parked legs). The 2026-12-16
audit added **19 standing free-tier lanes** across two more: 12 Cloudflare
Workers AI chat models live-verified with the operator's token, and 7 Kilo
anonymous free lanes from the official catalog. The parked temporary legs are
three expired Packet promotions, NVIDIA Mistral Large 4 after shutdown, and
NVIDIA Qwen4, whose model page says `Free Endpoint: Not available` [N4].
The providers ship as `[[models.deployments]]` in
[`examples/llmux.free-providers.example.toml`](../examples/llmux.free-providers.example.toml),
not in the quickstart example: the loader resolves every credential at startup, so
mixing them into `examples/llmux.example.toml` would make the llama-70b quickstart
demand all five extra keys. Run that file on its own or copy the blocks you want.
They are **test and failover capacity, not capacity you can budget**: every one of
them is a promotion, a free tier, or a third-party aggregator that can change
without notice. Shared quotas keep the whole account under the documented or
conservative ceiling; where no public ceiling exists, the configured rpm is a
guard rather than a verified entitlement.

| Source | Live deployments in the example | Free window and configured guard |
| --- | --- | --- |
| XPLabs / Experiential free core and launch promos | `explabs-gpt-6-luna`, `explabs-deepseek-v4.1-flash`, `explabs-deepseek-v4.1-flash-1214-uncensored` | Recurring free plan for card/payment-verified organizations: 10 RPM / 250K input TPM per model and 1M tokens/day per account [XE1]. Shared core guard `rpm = 10`, `tpm = 250000`, `tpd = 900000`; no expiry. The upstream uses the documented `<slug>:free` spelling so the provider stops at the free allowance instead of continuing on credits. A new DeepSeek V4.1 Flash 1214 Uncensored free-launch lane is served only as `deepseek-v4.1-flash-1214-uncensored:free`, with provider cost caps but no published end date or request rate; it uses a separate conservative `rpm = 10` guard and the scan tracker's short `2026-12-19T00:00:00Z` expiry. The old `platform.xplabs.ai` host now redirects to `platform.experientiallabs.ai/models`, and the Experiential docs host is live. The directory still lists `gpt-6-luna-decisions:free`, but that model serves only `POST /v1/decisions` — "not a chat or streaming model" — so it is not configured. |
| packet.ai Token Factory | Ended/parked: `packet-deepseek-v4.1-flash`, `packet-minimax-m3.1-flash`, `packet-qwen2.5-1.5b-instruct` | The current page says models are billed per 1M tokens from a Packet balance and that launch prices are 50% off for a limited time; it no longer documents a free month [P1]. The conservative one-month end was `2026-12-16T00:00:00Z`, so all three example lanes remain expired. No rate limit is published; the shared `rpm = 20` guard is moot while every Packet lane is expired. |
| OpenCode free pool | `opencode-big-pickle`, `opencode-iceman-free`, `opencode-deepseek-v4.1-flash-free`, `opencode-hy4-flash-free`, `opencode-mimo-v2.6-flash-free`, `opencode-nemotron-3.5-lightning-free`, `opencode-nemotron-3.5-super-vl-free`, `opencode-flint-v1.1-free`, `opencode-subq-savant-1.4-free`, `opencode-muse-ember-1.1-free` | The 2026-12-17 catalog lists ten chat IDs with explicit zero input and output prices; the docs say “for a limited time” and publish no end date [Z1]. No `expires_at` is configured: the scan's next recheck is only a horizon, while `expires_at` would hard-stop the route. The native keyless `opencode` adapter discovers catalog entries and shares `rpm = 5`. Tidepool is documented but absent from the live catalog; `jev-1.13-free` is zero-priced but typed `decision`, not chat. All ten zero-priced chat lanes are configured. |
| NVIDIA NIM free endpoints | Live: `nvidia-kimi-k3.1-pro`, `nvidia-nemotron-3.5-bolt-e4b`, `nvidia-minimax-m3.1-flash`, `nvidia-nemotron-3.5-super-vl`, `nvidia-step-5-preview`, `nvidia-glm-5.3-flash`, `nvidia-nemotron-3.5-lightning`, `nvidia-laguna-xs-2.1`, `nvidia-nemotron-3-ultra`, `nvidia-nemotron-3-nano-omni`, `nvidia-inkling-2-small`, `nvidia-inkling-2-mini`. Ended/parked: `nvidia-mistral-large-4` (shutdown passed and its upstream ID is absent from the integrate catalog) and `nvidia-qwen4-35b-a3b` (its page says `Free Endpoint: Not available`, so its lane is scan-expired). | NVIDIA's `/v1/models` catalog lists models but has no free, price, or availability field [N3]. The GLM page's labeled field says `Free Endpoint: Available`; Qwen4's says `Free Endpoint: Not available` [N4]. Mistral Large 4's announced shutdown at 2026-12-15 09:00 UTC has passed. No numerical official limit is published for the live endpoints; shared conservative guard `rpm = 20`. Special-purpose or non-chat endpoints (embed, translate, safety, starcoder2, cosmos, gliner, ising, nvclip) are not configured. Gemma chat IDs have no Free Endpoint marker, so they are not configured. |
| freemodel.in Free plan | `freemodel-gpt-6.2-astra`, `freemodel-gpt-6-luna`, `freemodel-grok-4.7`, `freemodel-claude-haiku-5.5`, `freemodel-glm-5.3-flash`, `freemodel-deepseek-v4.1-flash-1017` | Free plan: 1M tokens per 30-day cycle, 30 RPM, 400K TPM, 3 parallel requests [F2]. Shared guard `rpm = 30`, `tpm = 400000`, fixed 1M-token 30-day window, and `concurrent = 3` shared on the credential. `gpt-6.2-astra` counts at 1.5× per the plan page, so its effective window is ~667K model tokens. The fixed-window anchor is account-specific; edit it to the cycle start shown in the freemodel dashboard. |
| Cloudflare Workers AI free allocation | `cf-gpt-oss-120b`, `cf-gpt-oss-20b`, `cf-llama-3.3-70b-instruct-fp8-fast`, `cf-llama-4-scout-17b`, `cf-gemma-4-26b-a4b-it`, `cf-qwen3.8-27b`, `cf-qwen2.5-coder-32b-instruct`, `cf-glm-4.7-flash`, `cf-mistral-small-3.1-24b-instruct`, `cf-gemma-sea-lion-v4-27b-it`, `cf-granite-4.0-h-micro`, `cf-phonellm-mini-alpha-2` | Recurring free allocation: 10,000 neurons/day resetting 00:00 UTC [CF1]. Every lane answered a live chat generation with the operator's token on 2026-12-16 and has a per-model neuron rate in the official pricing table. The shared guard is a fixed 30,000 tokens/day window anchored at midnight UTC plus `rpm = 20`: at the most expensive configured lane's output rate (~0.291 neurons/token for qwen3.8-27b), admitted usage within that budget cannot exceed the neuron allowance under any input/output mix. The lanes require a Workers Free account — see the caveat below. |
| Kilo anonymous free lanes | `kilo-auto-free`, `kilo-glm-5.3-free`, `kilo-flint-v1.1-free`, `kilo-nemotron-3.5-lightning-free`, `kilo-nemotron-3.5-super-vl-free`, `kilo-nemotron-3-ultra-free`, `kilo-nemotron-3-nano-omni-free` | Documented unauthenticated access for free models at 200 requests/hour/IP [K2]; shared guard `rpm = 3` admits at most 180/hour, the closest sliding bound. Six lanes answered a live anonymous generation on 2026-12-16; `z-ai/glm-5.3:free` was upstream-429 at probe time but stays `isFree` in the official catalog. `meta/muse-ember-1.1:free` expired 2026-12-16 per the catalog's `expiration_date`, the scaledown toolcall lanes refuse chat without tools, and `~z-ai/glm-latest:free` is priced despite its suffix, so none are configured. |
| OpenRouter free variants | — | Scanned but deliberately unconfigured: llmux2 routes nothing through `openrouter.ai`. Zero-priced `:free` variants remain in the catalog [O1–O3], but they are audit evidence only. |

Caveats that decide whether you can send real prompts to each one:

- **XPLabs / Experiential** publishes a free-core allowance plus occasional
  launch promotions [XE1]. The example uses the provider's `<slug>:free`
  spelling as the hard no-credit backstop and still keeps the account below
  the published core daily ceiling because local token accounting is
  estimate-based. Input TPM is used as a conservative total-token proxy for
  free core. The DeepSeek V4.1 Flash 1214 Uncensored launch lane has
  dollar-denominated provider caps rather than a published request rate, so
  the example uses only a conservative rpm guard locally; its short expiry is
  a scan-tracking horizon, not a provider-stated end. Retention and resale
  terms are **unverified**. Here `:free` is the provider's free-only spelling,
  not by itself proof of a permanent free tier. Clef is also in Free core, but its page says it is served through
  `/v1/systemone` and is “not a chat or streaming model”, so no chat
  deployment is configured. `gpt-6-luna-decisions:free` is still
  free-listed, but it also serves only `POST /v1/decisions`, which llmux2
  has no adapter for, so it stays unconfigured like Clef.
- **packet.ai Token Factory** requires account signup [P1]. Its model IDs are
  now taken from the official docs/catalog surface, but keyless unauthenticated
  API probing is blocked, so live serving was not tested. The current page bills
  per 1M tokens from a Packet balance and advertises 50% launch pricing; it does
  not document a free allowance. Whether an empty wallet blocks Token Factory
  after the previous free window is **unverified**.
  Nothing on the page states a rate limit or a data-retention policy — both
  **unverified**.
- **OpenCode** says “Free-tier chat models require OpenCode; use paid models or Go
  from other clients” [Z1]. The native adapter reproduces the pinned OpenCode
  client request shape, but that client shape is a local protocol constraint, not
  proof that every outside gateway use is permitted or will receive free capacity.
  Treat `FreeUsageLimitError` as rate limiting, not auth failure. OpenCode says
  providers generally follow zero-retention/no-training, with exceptions now
  stated for the free pool: Big Pickle may train; Seaglass Alpha and Iceman
  retain and train; Flint 1.1 may train and retains 30 days; Muse Ember retains
  30 days without training; SubQ Savant retains for misuse review; and the
  NVIDIA free endpoints use trial telemetry/improvement logging. The adapter
  currently serves only inbound OpenAI chat and rejects image-bearing requests; zero-priced
  non-chat IDs like `jev-1.13-free` (type `decision`) are out of scope for it.
  `flint-v1.1-free`, `subq-savant-1.4-free` and `muse-ember-1.1-free` are
  configured since the 2026-12-16 onboarding: the operator settled on
  2026-12-15 that OpenCode Zen free models stay enabled whenever they actually
  work for free, so the entitlement boundary no longer keeps them out.
  `tinsel-alpha-free`, first seen on 2026-12-08, `flint-40b-free`, and
  `seaglass-alpha-free` are already gone from the zero-priced chat catalog.
- **NVIDIA NIM** marks free endpoints per model, not account-wide [N4]. The
  `/v1/models` catalog lists IDs but no free, price, or availability field [N3].
  The model pages expose a labeled `Free Endpoint` field; only that field's
  value is treated as free-status evidence. Some pages are trial/evaluation
  surfaces; do not send confidential prompts. The scan checked model-page
  metadata, not successful generation with an account key. Ended, explicitly
  not-available, or unmarked lanes are parked with a past `expires_at` rather
  than deleted, so their evidence remains readable and they cannot serve
  possibly billed traffic.
- **freemodel.in** is a third-party aggregator. Its own plan page is the only
  clear entitlement; upstream provider logging, training and resale terms are
  **unverified**. The 1M cap counts prompt and reply together and requests pause
  with `402` when spent [F2], but keeping a local fixed window avoids wasting
  attempts near the cap. The cycle is rolling/account-specific rather than a
  calendar month, so the example's anchor is a placeholder to edit. The published
  three-parallel-request cap is account-wide, so it is set on the credential
  (`quota = { concurrent = 3 }`): every freemodel leg shares one in-flight
  counter and overflow falls back to the next leg.
- **Cloudflare Workers AI**'s free allocation is account-wide across every
  Workers AI model, not per model [CF1]. The lanes REQUIRE a Workers Free
  account: there the allocation is a hard provider-side cap, requests fail
  once it is spent, and no billing is possible. On Workers Paid the example
  is NOT safe against overage: llmux2 reserves estimated input plus the
  request's `max_output_tokens` (zero when the caller omits it) and settles
  actual usage only after the reply, so one in-flight uncapped request can
  cross the allowance before the window blocks further admissions. The
  fixed window shapes usage on Workers Free; it is not a paid-account
  backstop. `mistral-7b-instruct-v0.2-lora` serves live but is absent from
  the official pricing table — without a published neuron rate the window
  arithmetic does not cover it, so it is not configured. Other free-catalog
  lanes not configured: `llama-3.2-11b-vision-instruct` needs a click-through
  model agreement in the dashboard (403 Model Agreement at probe time),
  `apertus-v1.5-8b` is account-restricted, `eurollm-9b-it` answers 400
  "model does not have config" upstream, and the `clef`/`clairic` System One
  extraction models plus `llama-guard-3-8b` are not general chat. `glm-5.2`
  is explicitly paid-method-gated. Training/resale terms are **unverified**.
- **Kilo** free routes can log/train, and NVIDIA free routes are trial-only
  with no confidential data [K3]. The lanes are anonymous by design: keyed
  free limits are unverified, and the documented anonymous allowance is
  per-IP, so the example must not be replicated across hosts to multiply it.
- **OpenRouter** publishes free variants and training controls [O1–3], but
  llmux2 policy is to route nothing through `openrouter.ai`; those offers are
  audit evidence only and no deployment is configured.

Configured sources use only `env:` credential references. The OpenCode lane is
explicitly keyless and uses no operator credential. `examples/llmux.example.toml`
remains free of these expiring offers, so the quickstart does not require keys for
capacity it does not use.

## Fixture candidates whose free class is not settled (WO-SUPPLY-REPAIR N)

Candidates to put in a fixture, recorded on 2026-12-05. Each one is present
on a configured provider but its free class is **unverified**, so it stays
`unknown`: it is not advertised, not put in `KNOWN_MODEL_TIERS`, and no
config here enables it. The production config is not changed by this list.

| Candidate | Where it is seen | What is known | What is **unverified** | Why it is not free supply yet |
| --- | --- | --- | --- | --- |
| `gemma-4-26b-a4b-it`, `gemma-4-31b-it` | Google AI Studio (5 keys); OpenRouter `:free` (key off); Respan | OpenRouter prices the `:free` ids at zero; Respan prices gemma at cost 0 but the leg is billed | Google AI Studio's free tier for these ids | No Google gemma leg exists; the free signal of the other two hosts is not a settled class for this provider. |
| `gpt-oss-120b`, `gpt-oss-20b` | Runcrate (`free_tier = true`, registered billed); Groq `/models`; Cloudflare (daily allowance spent) | Runcrate's own metadata says `free_tier = true` | Groq's free-plan limits for these ids; Runcrate's per-key allowance | Runcrate leg is billed while its metadata says free: a billing disagreement in the other direction, which no table row settles. Cloudflare allowance is spent. |
| `gemini-3.1-pro-preview` | Google AI Studio (5 keys); Apinex `free/gemini-3.1-pro` | Apinex `allowFree = false`: subscription-only, settled | Google AI Studio's free tier for this id | The Apinex leg is subscription-only (`KNOWN_MODEL_TIERS`), so it is not free supply. Google's tier is unknown. |

A candidate moves out of this table when a real answer from the provider
settles its class: a free verdict with its allowance stated goes to the
config; a paid or subscription-only verdict goes to `KNOWN_MODEL_TIERS`.
One probe per candidate, never an automatic adoption.

## Import gaps → replacements

The dry-run counts are **group totals**, not per-provider counts: 43 bridge legs,
34 OAuth legs (including separately handled Codex), 7 no-auth legs, 1 custom-header
leg. These are not counts of legs that can be restored unchanged.

| Skipped connection | Official replacement | Free status and llmux2 decision |
| --- | --- | --- |
| `cloudflare-direct`, `cloudflare-playground` (43-leg bridge group) | Workers AI account API token, `/client/v4/accounts/ACCOUNT_ID/ai/v1` [CF1–2] | 10,000 neurons/day; `openai_compat`. Use a free-eligible model, not the playground catalog. In particular GLM-5.2 is explicitly paid-method-gated. |
| `deepai` (same group) | DeepAI's `https://api.deepai.org/api/<model>` with an `Api-Key` header [D1] | The `deepai` adapter converts text Chat Completions for `text-generator` and `summarization`. Neither authenticated generation nor free API use is verified. |
| `deepai-code` (same group) | DeepAI Code's `https://api.deepai.org/deepai_code` Chat Completions lane, `api-key` authenticated [DC1] | Native as `provider = "deepai_code"`; no sidecar needed. The key must belong to an account signed in with Google or Apple, and every request carries `x-deepai-code-theos = "7"`. A sidecar at `http://127.0.0.1:8790/deepai/v1` also works through `openai_compat`. See the DeepAI Code block under Ready-to-paste configuration. |
| `duckduckgo-web` / `ddgw` (same group) | No supported third-party Duck.ai inference API verified [D2] | Direct import remains unavailable. The existing opt-in importer replacement uses only reviewed same-model matches. |
| `antigravity` (34-leg OAuth group) | Google AI Studio/Gemini API key [G1–3] | Official free eligible models, project quotas, data-use caveats. `openai_compat`; do not migrate consumer OAuth. Five existing keys are not five independent project quotas. |
| `xai-oauth` / grok-cli (same group) | xAI API key at `https://api.x.ai/v1` [X1–2] | Official keyed access, but no current free credit grant verified. Do not count as a free replacement. Current quickstart demonstrates Responses; llmux2 has no native upstream `responses` kind. Chat compatibility/model eligibility must be checked separately. |
| `kilo`, `kilo-free` (7-leg no-auth group) | Same official gateway with Kilo API key; anonymous free access is also explicitly documented [K1–3] | Both keyed and explicit `auth = "none"` deployments work. Anonymous is 200 requests/hour/IP. |
| `aihorde` (same group) | Official OpenAI-compatible `https://oai.aihorde.net/v1`, Horde key or anonymous access [H1–4] | Omit Authorization: the service selects anonymous key `0000000000`. Works with `openai_compat`; native `https://aihorde.net/api/v2` is asynchronous and is not compatible. Queue/worker capacity, no fixed free token budget verified. |
| `hms` (1 custom-header leg) | Unknown operator/protocol; require the original operator's API/auth documentation | No connection named `hms` was present in the supplied connection list. Its bridge leg needed custom headers, which `[[models.deployments]] headers` can now carry. Do not infer legitimacy from a working bridge or import arbitrary headers. |

## Ranked provider shortlist

Rank favors verified recurring free access and useful compatibility, not benchmark
quality. Rows marked conditional/trial are **not** recommended as unattended free
production fallback. All compatible rows use `provider = "openai_compat"` with
Bearer auth unless stated otherwise; no additional provider kind is needed for
their Chat Completions subset. Model examples are from the linked official docs
or live catalog, not a guarantee that they remain free or available.

| Rank / provider | Base URL; auth | Verified free allowance; notable models | Eligibility, data/ToS caveats; as-is? |
| --- | --- | --- | --- |
| 1 Cloudflare Workers AI (**configured** in the example) | `https://api.cloudflare.com/client/v4/accounts/ACCOUNT_ID/ai/v1`; account API token | 10,000 neurons/day [CF1]; `@cf/meta/llama-3.1-8b-instruct` [CF2] | Keep Workers Free to avoid paid overage; several frontier models require paid billing. Training, resale and multi-account clauses **unverified**. Yes, Chat. |
| 2 Kilo Gateway (**configured** anonymous lanes in the example) | `https://ai-gateway.kilo.ai/api/v1`; Kilo API key, or official anonymous | Anonymous 200 requests/hour/IP [K2]; `kilo-auto/free`, examples `minimax/minimax-m2.1:free`, `z-ai/glm-5:free` [K2–3]. Keyed numeric limit **unverified** | Free routes can log/train; NVIDIA routes trial-only, no confidential data [K3]. Both keyed and anonymous supported. Do not assume anonymous quota also applies to keyed requests. |
| 3 Google AI Studio (already being mapped) | `https://generativelanguage.googleapis.com/v1beta/openai`; Gemini API key | Free tokens on eligible models [G1]; exact current RPM/TPM/RPD account-dependent, not verified. Compatibility example `gemini-4-hydrogen` is **not evidence of free eligibility** [G3] | Unpaid prompts/responses used for product/model improvement, regional exceptions in terms [G4]. Quotas per project [G2]; do not rotate keys to bypass them. Yes, Chat. |
| 4 AI Horde | `https://oai.aihorde.net/v1`; Horde key or public anonymous key | Free queue-based access [H1]; live example `koboldcpp/Artemis-31B-v1.2` [H3]; numerical quota **unverified** | Anonymous lowest priority, may be restricted at high load. Volunteer workers see requests; do not send secrets. Kudos cannot be bought/sold [H1]. Yes via official chat front, not native v2 API. |
| 5 SambaNova (evaluation only) | Console-issued base URL; historical `https://api.sambanova.ai/v1` **not reverified**; API key | Free Tier without payment method; free table `gpt-oss-120b` and `gemma-4-31B-it`: 20 RPM / 20 RPD / 200,000 TPD [S1] | All SambaCloud models preview, explicitly not for production [S1]. Training/resale/multi-account rules **unverified**; website terms are not API-service terms. Chat SDK yes [S2]; get current URL from console before use. |
| 6 Cohere (evaluation only) | `https://api.cohere.ai/compatibility/v1`; trial API key | 1,000 calls/month; Command A family 20 requests/min [C1]. Compatibility example `command-a-plus-05-2026` [C2] | Trial/evaluation, not a production serving entitlement. Data training, resale and multi-account clauses **unverified**. Yes, supported compatibility subset. |
| Devin SWE-2 | local `devin acp` CLI bridge, not an HTTP upstream; `provider = "devin_acp"` with `auth = "none"` | `swe-2-high` marked **Free** in the `devin models` catalog [DV1]; `swe-2-high-lightning` is paid ($1 / 1M input) | Needs the Devin CLI installed and signed in under `LLMUX_DEVIN_HOME`; it runs the owner's own Devin account, so do not treat it as a shared free pool. Chat via the bridge only. |
| Conditional: Groq | `https://api.groq.com/openai/v1`; API key [R2] | Current free-plan entitlement is account state (needs `--free-providers` evidence); the rate-limit page lists Free Plan per-model limits, e.g. `qwen/qwen3.8-27b` 10 RPM / 100 RPD / 8K TPM / 200K TPD [R1]. `openai/gpt-oss-20b`, `openai/gpt-oss-120b` [R2–3] | Do not copy historical 30 RPM/14,400 RPD into config. Organization-scoped limits [R1]; default no retention with exceptions [R4]. Resale/multi-account terms **unverified**. Chat compatible [R2]. |
| Trial only: Cerebras | `https://api.cerebras.ai/v1`; API key [B2] | $5 credits, verified payment method, expires 30 days; explicitly no permanently free tier [B1]. `gpt-oss-120b`: 5 RPM, 30K uncached TPM, 90K total TPM, 1M TPH/TPD | Not recurring free. `qwen-3.8-27b` also listed; do not infer its separate limits from GPT-OSS. Training/resale/multi-account terms **unverified**. Chat yes. |
| Trial only: Scaleway | Console endpoint; current base URL/auth details **unverified** in fetched quickstart [SC2] | New customers get 1,000,000 tokens, then paid [SC1]; `glm-5.3` listed | Not verified as recurring monthly. OpenAI-compatible per official product page; billing/retention/resale/multi-account details **unverified**. No ready-to-enable config until endpoint/key confirmed. |
| Conditional: NVIDIA NIM / build.nvidia.com | `https://integrate.api.nvidia.com/v1`; Developer API key [N1, N3] | The model pages expose a labeled **Free Endpoint** field: GLM 5.3 Flash says **Available** and Qwen4 says **Not available**. The `/v1/models` catalog has no free, price, or availability field [N3–4]. Mistral Large 4's announced shutdown passed on 2026-12-15 and its upstream ID is absent. Numerical limit **unverified**: the quickstart gives none, third parties report roughly 40 RPM for some models [N1] | Trial/evaluation use only; availability is per model. `google/gemma-4-31b-it` is now deprecated, while the Llama 3.1 8B page still says **Free Endpoint Deprecated** [N2]. Do not copy the old 1,000-credit figure into config. Terms **unverified**. Chat yes; configured with a shared `rpm = 20` guard in the example, and ended or unmarked lanes stay expired. |
| Hold: Mistral La Plateforme / AI Studio | `https://api.mistral.ai/v1`; API key [M1] | Current Experiment/free allowance **unverified**. `mistral-small-latest` official example | Old tier URL returned 404. Current quickstart requires a plan with API access and points to adding a payment method; limits in Admin [M1–2]. Training, resale and multi-account rules **unverified**. Chat yes, but not established free. |
| Exclude: Hugging Face Inference Providers | `https://router.huggingface.co/v1`; HF token | Current free-user credits **None**; paid PRO $2/month [F1]. Example `deepseek-ai/DeepSeek-V3-0324` | Purchasing credits/PRO is not free. Underlying provider/model terms apply; training/resale/multi-account details **unverified**. Chat yes technically. |
| Exclude: Chutes | Current API base/auth/model catalog **unverified** | “We do not offer a free tier at this time.” [CH1] | Pay-as-you-go, not a free replacement. Compatibility, data and resale terms **unverified** in fetched pricing page. |
| Exclude: GitHub Models | No active endpoint/auth | Official docs say fully retired July 30, 2026 [GH1]; no current free models/limits | Do not configure legacy `models.github.ai/inference` or PAT examples. No. |
| Hold: LLM7 | `https://api.llm7.io/v1`; dashboard API token; `default`, `fast`, `pro` selectors [L1] | No current free allowance or limits verified. Homepage advertises lower prices, not free access | First-party docs establish keyed OpenAI client support, not underlying provider authorization. Training/resale/multi-account terms and provenance **unverified**. Technically Chat yes; do not recommend until those are established. |
| Temporary: packet.ai Token Factory | `https://api.packet.ai/v1`; account API key after signup; verification requirements unverified [P1] | The current page bills per 1M tokens and advertises 50% launch pricing, not a free allowance. The previous conservative one-month cutoff was `2026-12-16T00:00:00Z`; all three example lanes are expired [P1]. Rate limit **unverified** | Ended promo, not recurring. Retention policy unstated. Chat with streaming, JSON mode and tool calling per the page. |
| Conditional: OpenCode free pool | keyless native `opencode` adapter [Z1] | Ten free-priced chat IDs in the 2026-12-17 catalog, all “for a limited time”, no dates [Z1] | “Free-tier chat models require OpenCode”; use in llmux2 reproduces the documented client shape but does not prove outside entitlement. Privacy terms now vary by free model: several stealth lanes retain or train, and NVIDIA free endpoints use trial logging. |
| Conditional: freemodel.in Free plan | `https://freemodel.in/v1`; account key [F2] | 1M tokens per 30-day cycle, prompt and reply combined, 30 RPM, 400K TPM, 3 parallel requests; `402` when spent [F2]. Six chat models are free-plan-enabled on the current free-plan page | Third-party aggregator reselling other providers' models; upstream training/resale terms are **unverified**. Not an expiry: the allowance recurs. The account-specific cycle anchor must be edited in the example's fixed quota window. |
| Exclude: OpenRouter | `https://openrouter.ai/api/v1`; API key | Free variants exist [O1–O2], but they are not usable in llmux2 | Excluded by operator policy: route nothing through `openrouter.ai`, regardless of zero price. |

Do not treat “unverified” ToS fields as permission. Before serving other users,
check the exact API service agreement, upstream model license, geographic/age
restrictions, training controls and resale restrictions for the chosen account.
Do not aggregate trial accounts, create accounts to bypass quotas, or publish
shared keys. A personal, authenticated gateway is the conservative starting point;
this review does not clear any provider for commercial resale.

## Official evidence: exact text and URLs

Quotes preserve returned wording (table rows are flattened to spaces). Where a
page only exposes account-specific limits, no number is invented.

- **CF1** [Workers AI pricing](https://developers.cloudflare.com/workers-ai/platform/pricing/):
  “Our free allocation allows anyone to use a total of 10,000 Neurons per day at no charge.”
  “All limits reset daily at 00:00 UTC.” Also: “Some models require a paid billing method.”
  The following list includes `@cf/zai-org/glm-5.2`; a bridge's GLM model is not a free Workers AI entitlement.
- **CF2** [OpenAI compatibility](https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/):
  “Workers AI provides OpenAI-compatible endpoints for text generation through Chat Completions”
  and “for text embedding models”.
  Example base: `https://api.cloudflare.com/client/v4/accounts/${env.CLOUDFLARE_ACCOUNT_ID}/ai/v1`;
  curl auth: `Authorization: Bearer {api_token}`; example model `@cf/meta/llama-3.1-8b-instruct`.
  “The Responses API is supported only by the @cf/openai/gpt-oss-120b and @cf/openai/gpt-oss-20b models.”
  “Responses requests must be non-streaming, only stream: false is supported.” Use Chat here.
- **K1** [Gateway](https://kilo.ai/docs/gateway):
  “The Kilo AI Gateway provides a unified, OpenAI-compatible API to access hundreds of AI models through a single endpoint at https://ai-gateway.kilo.ai/api/v1”.
- **K2** [Authentication](https://kilo.ai/docs/gateway/authentication):
  “API keys are JWT tokens tied to your Kilo account.”
  “The gateway allows unauthenticated access for free models only. Anonymous requests are identified by IP address and are subject to rate limiting (200 requests per hour per IP).”
  “Free models include models tagged with :free in their model ID, such as minimax/minimax-m2.1:free and z-ai/glm-5:free.”
- **K3** [Models and providers](https://kilo.ai/docs/gateway/models-and-providers):
  “Free with limited capability. No credits required.” (`kilo-auto/free`).
  “Auto Free may route your requests to providers that log prompts and outputs and use them to improve their services”.
  “For NVIDIA free endpoints (Super/Ultra/etc): Trial use only - do not submit personal or confidential data.”
- **H1** [Official AI Horde repository README](https://raw.githubusercontent.com/Haidra-Org/AI-Horde/main/README.md):
  “Anyone can use the AI Horde for free, even [anonymously]”.
  “The Horde has an OpenAI-compatible endpoint at `https://oai.aihorde.net/v1`.”
  “Send a Horde API key as the bearer token, or use the anonymous key `0000000000`.”
  “Anonymous use may be restricted when the Horde is under high load.”
  “Kudos cannot be bought or sold. Trading them is against the [Terms of Service]”.
- **H2** [Chat front reference](https://haidra-org.github.io/AI-Horde/reference/chat_front/):
  “The chat front exposes OpenAI-compatible chat completions and model listings through the Horde's native /v2/generate/chat routes.”
  This disproves the assumption that Horde necessarily needs a new llmux2 adapter.
- **H3** [Official live model catalog](https://oai.aihorde.net/v1/models): returned
  `"id":"koboldcpp/Artemis-31B-v1.2"` and other worker-dependent IDs. This is a
  catalog check, not a successful generation/latency test.
- **H4** [Official chat front OpenAPI schema](https://oai.aihorde.net/openapi.json),
  discovered from the Swagger UI at [the official root](https://oai.aihorde.net):
  `AIHordeApiKey` description: “An AI Horde API key. Omit it to use the anonymous key `0000000000`.”
  Therefore true keyless access is supported, without a stored anonymous key.
  Importer mapping of anonymous connections is handled separately in PR #28.
- **O1** [OpenRouter limits](https://openrouter.ai/docs/api-reference/limits.md):
  “Making additional accounts or API keys will not affect your rate limits, as we govern capacity globally.”
  Free usage table headings: “Credits purchased (all time) | Requests per minute | Requests per day”;
  rows: “Less than 10 | 20 | 50” and “At least 10 | 20 | 1000”.
  The page also describes a rounding/top-up concession one credit below the
  threshold; use `GET /api/v1/key` for the actual ceiling, not that concession as a budget guarantee.
- **O2** [Free variants](https://openrouter.ai/docs/guides/routing/model-variants/free.md) and
  [live model catalog](https://openrouter.ai/api/v1/models) (retrieved 2026-12-16):
  “Append `:free` to the ID of a model that has a free entry.”
  “To keep a request free, list only `:free` models in `models`” or use
  `openrouter/free`, “which falls back only to other free models.”
  The example variant is `meta-llama/llama-3.2-3b-instruct:free`. The
  2026-12-16 catalog carried fourteen `:free` IDs plus the
  `openrouter/free` router meta-model. All remain audit-only here.
- **O3** [Provider logging](https://openrouter.ai/docs/guides/privacy/logging):
  “There are separate settings for paid and free models.”
  “If you opt out of training in your account settings, OpenRouter will not route to providers that train.”
- **G1** [Gemini pricing](https://ai.google.dev/gemini-api/docs/pricing): free plan lists
  “Limited access to certain models”, “Free input & output tokens”, and
  “Content used to improve our products”. Do not generalize this to every Gemini model.
- **G2** [Gemini rate limits](https://ai.google.dev/gemini-api/docs/rate-limits):
  “Rate limits are applied per project, not per API key.”
  “View your active rate limits in AI Studio”. Exact account quotas were not accessible here.
- **G3** [Gemini OpenAI compatibility](https://ai.google.dev/gemini-api/docs/openai):
  `base_url="https://generativelanguage.googleapis.com/v1beta/openai/"`,
  `api_key="GEMINI_API_KEY"`, example `model="gemini-4-hydrogen"`.
- **G4** [Gemini API terms](https://ai.google.dev/gemini-api/terms):
  “When you use Unpaid Services, including, for example, Google AI Studio and the unpaid quota on Gemini API, Google uses the content you submit to the Services and any generated responses to provide, improve, and develop Google products and services and machine learning technologies”.
  Read the entire terms for regional exceptions and sensitive-data restrictions.
- **S1** [SambaNova rate limits](https://docs.sambanova.ai/docs/en/models/rate-limits):
  “Free Tier : Applied when there is no payment method linked with your account”.
  Free Tier table headings are “Developer Model ID RPM RPD TPD”; rows
  “OpenAI gpt-oss-120b 20 20 200000” and “Google gemma-4-31B-it 20 20 200000”.
  “All SambaCloud models are Preview models: they are intended for evaluation purposes and developer experimentation only, and should not be used in production environments.”
- **S2** [SambaNova quickstart](https://docs.sambanova.ai/docs/en/get-started/quickstart):
  OpenAI client example uses `base_url="your-sambanova-base-url"`,
  `api_key="your-sambanova-api-key"`; curl uses `Authorization: Bearer $API_KEY`.
  Current concrete public base URL was not established by that placeholder.
- **C1** [Cohere rate limits](https://docs.cohere.com/docs/rate-limits):
  “Cohere offers two kinds of API keys: evaluation keys (free but limited in usage), and production keys (paid and much less limited in usage).”
  “Trial keys (and prod keys on newer Chat model variants) are limited to 1,000 API calls a month.”
  Table: “Command A+ 20 req / min Contact sales@cohere.com”.
- **C2** [Cohere compatibility API](https://docs.cohere.com/docs/compatibility-api):
  `base_url="https://api.cohere.ai/compatibility/v1"`, model `command-a-plus-05-2026`.
- **R1** [Groq rate limits](https://console.groq.com/docs/rate-limits):
  “Rate limits apply at the organization level, not individual users.”
  Retrieved 2026-12-15, the Free Plan table lists per-model limits; for
  `qwen/qwen3.8-27b` they are 10 RPM, 100 RPD, 8K TPM and 200K TPD, which the
  importer stamps on a Groq leg `--free-providers` evidence marks free. Do not
  mistake example response-header values for an account's entitlement.
- **R2** [Groq OpenAI compatibility](https://console.groq.com/docs/openai) and
  [overview](https://console.groq.com/docs/overview): official client base
  `https://api.groq.com/openai/v1`, env key `GROQ_API_KEY`, example `openai/gpt-oss-20b`.
- **R3** [Groq models](https://console.groq.com/docs/models): lists
  `openai/gpt-oss-120b` and `openai/gpt-oss-20b`; published developer/paid limits
  are not free-plan limits.
- **R4** [Groq data](https://console.groq.com/docs/your-data):
  “By default, Groq does not retain customer data for inference requests.”
  The same page gives feature-state and reliability/abuse-monitoring exceptions.
- **B1** [Cerebras rate limits](https://inference-docs.cerebras.ai/support/rate-limits):
  “New accounts receive $5 in free credits after adding a verified payment method. These credits expire 30 days after they’re granted and can be used across all public models.”
  “Cerebras doesn’t currently offer a no-cost tier that renews automatically or a per-model always-free allowance.”
  Free Trial row: “gpt-oss-120b 5 30K 90K 1M 1M” under RPM / Uncached TPM / Total TPM / TPH / TPD.
- **B2** [Cerebras quickstart](https://inference-docs.cerebras.ai/quickstart):
  `https://api.cerebras.ai/v1/chat/completions`, `Authorization: Bearer ${CEREBRAS_API_KEY}`.
- **SC1** [Scaleway Generative APIs](https://www.scaleway.com/en/generative-apis/):
  “Every new customer gets 1,000,000 free tokens—start paying only from the 1,000,001st token.”
- **SC2** [Scaleway quickstart](https://www.scaleway.com/en/docs/generative-apis/quickstart/):
  console-driven model/endpoint instructions; no free quota renewal verified.
- **N1** [NVIDIA API quickstart](https://docs.api.nvidia.com/nim/docs/api-quickstart):
  “Follow the instructions below to set up an API Key and send a request to a model.”
  “If you already have an NVIDIA Developer API Key, skip to step 4.” No free quota verified there.
- **N2** [NVIDIA Llama model](https://build.nvidia.com/meta/llama-3_1-8b-instruct):
  “Model Availability Free Endpoint Deprecated Partner Endpoint Available Download Available”.
- **N3** [NVIDIA models](https://integrate.api.nvidia.com/v1/models) (retrieved
  2026-12-17): returned 33 model entries with no `free`, `price`, or `availability`
  field. Model-list membership is not a free-generation entitlement.
- **M1** [Mistral API key quickstart](https://docs.mistral.ai/getting-started/quickstarts/studio/activate-and-generate-api-key):
  Requires a Mistral account “on a plan with API access — see Set up billing to add a payment method.”
  curl uses `https://api.mistral.ai/v1/chat/completions`, Bearer key, `mistral-small-latest`.
- **M2** [Mistral usage and limits](https://docs.mistral.ai/admin/billing-usage/usage-limits):
  “Review API rate limits” → “Admin Panel › API › Limits”. No free numerical allowance verified.
  Older `https://docs.mistral.ai/deployment/ai-studio/tier` returned HTTP 404.
- **F1** [HF pricing](https://huggingface.co/docs/inference-providers/pricing):
  “Free users can use Inference Providers by purchasing credits, or by upgrading to PRO”.
  Table: “Free Users None - yes (credits purchase required)”. OpenAI example base
  `https://router.huggingface.co/v1` with `HF_TOKEN`.
- **CH1** [Chutes pricing](https://chutes.ai/pricing):
  “We do not offer a free tier at this time. Top up your account in the app to get started.”
- **GH1** [GitHub Models](https://docs.github.com/en/github-models/prototyping-with-ai-models):
  “As of July 30, 2026, GitHub Models has been fully retired. The playground, model catalog, inference API, and bring your own key (BYOK) are no longer available to any customer.”
- **L1** [LLM7 quickstart](https://docs.llm7.io/quickstart.md):
  “OpenAI SDK requires an API token from [dash.llm7.io]”.
  Example `base_url="https://api.llm7.io/v1"`, `model="default"` with comment
  `# or "fast", "pro", or a model ID from /v1/models`. Free limits unverified.
- **D1** [DeepAI docs](https://deepai.org/docs):
  “Pass your key in the api-key header and the model's inputs as form fields. The endpoint URL is https://api.deepai.org/api/<model>”.
  Keyless probes returned HTTP 401 for `text-generator` and `summarization`.
  That verifies endpoint recognition, not successful generation or free API use.
- **DC1** [DeepAI Code docs](https://deepai.org/docs) (retrieved 2026-11-25):
  “DeepAI Code is for accounts signed in with Google or Apple, or on DeepAI Pro
  with a verified email.” `POST https://api.deepai.org/deepai_code/chat/completions`
  takes an OpenAI-compatible body and an `Api-Key` header; `Authorization: Bearer`
  is refused with 401 `auth_required`. `GET /deepai_code/theos` returns the
  account's daily metered balance, and a request without `x-deepai-code-theos: 7`
  is refused with 426. Probe on 2026-11-25: 28 catalog models, 12 with
  `theosPerRequest: "0"`, `claude-haiku-5-5` answered and left the balance
  unchanged. No `x-ratelimit-*` or `retry-after` headers are returned.
- **D2** [Duck.ai terms](https://duckduckgo.com/duckai/privacy-terms):
  Prohibit automated querying and circumventing safeguards. Status requests to
  both Duck.ai hosts returned a browser challenge, not a plain anonymous token.
- **X1** [xAI overview](https://docs.x.ai/docs/overview):
  `base_url="https://api.x.ai/v1"`, `model="grok-4.7"` in Responses example;
  navigation says “Purchase credits”.
- **X2** [xAI rate limits](https://docs.x.ai/docs/key-information/consumption-and-rate-limits):
  tiers are “based on total revenue received through prepaid credit purchases or successfully fulfilled invoices.”
  No current free-credit entitlement verified. Do not assume old promotions still apply.
- **XE1** [Experiential free-models guide](https://docs.experientiallabs.ai/kb/free-models) and
  [free directory](https://api.experientiallabs.ai/api/models?free=true) (retrieved 2026-12-17):
  Free core requires a verified card or payment and covers
  `gpt-6-luna`, `deepseek-v4.1-flash` and `clef`: 10 requests and 250,000
  input tokens per minute each, plus 1 million input+output tokens per day
  shared across the account. Clef is not configured because its model page says
  it uses `/v1/systemone` and is not a chat or streaming model. When the allowance runs out, calls can continue on credits at list price,
  so local quota must stop before the daily ceiling if cost avoidance matters.
  `https://platform.xplabs.ai` now redirects to
  `https://platform.experientiallabs.ai/models`. The
  live catalog again lists two served promotions. `gpt-6-luna-decisions:free`
  answers `POST /v1/decisions` and is "not a chat or
  streaming model", so no deployment is configured. The new chat promotion is
  `deepseek-v4.1-flash-1214-uncensored:free`, a text-only lane with a
  1,048,576-token context window served by Experiential Cloud. The promotion
  has no calendar end: its platform metadata carries a $72 lifetime
  organization cap, a $6/hour cap and an $18/day cap, and the free directory
  restates the hourly cap as about 17,777,778 tokens/hour at the published
  5:1 input/output ratio. Because the free-only suffix never draws credits
  and llmux2 quotas count tokens rather than dollars, the example uses a
  conservative `rpm = 10` guard plus a short `2026-12-19T00:00:00Z`
  scan-tracking expiry instead of pretending the cost caps are token quotas.
  `gpt-6.3-astra:free` and `qwen4-35b-a3b-uncensored:free` remain absent.
  The platform's "100% off" rows remain paid-plan discounts, not free-plan
  lanes, unless the promotion is an explicit free-only suffix lane. The
  directory also lists other providers' free lanes (`kenari`, `kiosapi`,
  `tokenharbor`, `freellm:*`) marked `serving: "external"` — unverified and
  out of this scan's scope.
- **P1** [packet.ai Token Factory](https://packet.ai/token-factory) (retrieved
  2026-12-17): “Token Factory serves open-weight models behind an OpenAI-compatible
  API.” The 2026-11-30 copy said “Every token, input and output, is free until
  December 16, 2026”; a 2026-12-16 capture said “Free at launch (one month), then
  billed per 1M tokens”. The current page says models are “billed per 1M tokens
  from your Packet balance” and “Launch prices are 50% off for a limited time”;
  the discount does not establish a free allowance. The conservative cutoff,
  `2026-12-16T00:00:00Z`, has passed. “Set base_url to api.packet.ai/v1 and reuse
  your existing OpenAI client and prompts.”
  The model table lists `DeepSeek-V4.1-Flash-NVFP4`,
  `MiniMax-M3.1-Flash` and `Qwen2.5-1.5B-Instruct`; the detailed page carries the
  upstream IDs `nvidia/DeepSeek-V4.1-Flash-NVFP4`,
  `MiniMaxAI/MiniMax-M3.1-Flash` and `Qwen/Qwen2.5-1.5B-Instruct`. No rate limit,
  retention policy, or verification prerequisite is stated in the retrievable
  page. Keyless `/v1/models` remains blocked by security policy; docs pages
  are behind a browser challenge for direct curl.
- **Z1** [OpenCode Zen](https://opencode.ai/docs/zen/) and
  [live model catalog](https://opencode.ai/inference/v1/models) (retrieved
  2026-12-17): “Free-tier chat models require OpenCode; use paid models or Go from
  other clients.” Free models are “free on OpenCode for a limited time”; no calendar
  end date is given. The catalog prices ten chat IDs at zero: `big-pickle`,
  `iceman-free`, `deepseek-v4.1-flash-free`,
  `flint-v1.1-free`, `hy4-flash-free`, `mimo-v2.6-flash-free`,
  `nemotron-3.5-lightning-free`, `nemotron-3.5-super-vl-free`,
  `subq-savant-1.4-free` and `muse-ember-1.1-free`. Tidepool is
  documented but absent from that catalog; `jev-1.13-free` is also zero-priced
  but typed `decision`, not chat. `seaglass-alpha-free` disappeared from the
  zero-priced chat catalog since the prior scan, so its legacy deployment was
  removed. The privacy section says providers generally
  follow zero-retention/no-training, then lists free-pool exceptions: Big Pickle
  may train; Tidepool, Seaglass Alpha and Iceman retain and train; Flint 1.1 may
  train and retains 30 days; Muse Ember retains 30 days without training; SubQ
  Savant retains requests for misuse review; and the NVIDIA free endpoints use
  trial telemetry/improvement logging. A keyless chat request previously returned
  `429 FreeUsageLimitError`.
- **N4** [NVIDIA build model index](https://build.nvidia.com/models),
  [GLM 5.3 Flash page](https://build.nvidia.com/z-ai/glm-5-3-flash),
  [Qwen4 35B A3B page](https://build.nvidia.com/qwen/qwen4-35b-a3b) and
  [integrate catalog](https://integrate.api.nvidia.com/v1/models) (retrieved
  2026-12-17): the GLM page's labeled field reads “Free Endpoint Available”; the
  Qwen4 page's field reads “Free Endpoint Not available”. The field label is the
  evidence; a generic “Available” value does not establish free access. Both
  upstream IDs appear in the integrate catalog, which has no free-status field
  [N3]. Mistral Large 4's announced shutdown at 2026-12-15 09:00 UTC has passed;
  its ID is absent from the catalog, and its deployment expired one hour earlier
  at `2026-12-15T08:00:00Z`. The quickstart [N1] publishes no numerical rate
  limit. The model pages are per-model evidence, not a machine-readable free
  catalog.
- **F2** [freemodel.in pricing](https://freemodel.in/pricing),
  [free plan](https://freemodel.in/docs/free-plan), [limits](https://freemodel.in/docs/rate-limits)
  and [live models](https://freemodel.in/v1/models) (retrieved 2026-12-17): “1M
  tokens every 30 days”, “30 requests/min”, “400K tokens/min”, “3 parallel requests”,
  no card required, after a one-time Telegram verification. “Tokens cover both
  your prompt and the model's reply, combined”;
  once used up, requests pause with HTTP 402. The cycle is rolling/account-specific,
  not a calendar month. The free-plan page now names six chat models:
  `gpt-6.2-astra`, `gpt-6-luna`, `grok-4.7`, `claude-haiku-5.5`,
  `glm-5.3-flash` and `deepseek-v4.1-flash-1017`. `gpt-6-luna` returned to both
  the free plan and live catalog, so its deployment was restored;
  `qwen3.8-omni-flash` remains absent. `gpt-6.2-astra` burns the allowance at
  1.5× per the plan page. The page states no data-retention policy.

## What current llmux2 can configure

- **Explicit keyless deployments:** set `auth = "none"` and
  `provider = "openai_compat"` (or `"openai"`) on a deployment, with no
  `credential`. The executor supplies `AuthMaterial::None`, and the adapter sends
  no Authorization header. A missing credential without opt-in is still a load
  error, as are ambiguous credential/auth/provider combinations. Keyless is
  currently restricted to OpenAI-compatible adapters; keyed config is unchanged.
  Keyless and keyed deployments share model routing and fallback but retain
  separate RPM/concurrency limits, cooldowns and anonymous auth-failure state.
  Their upstream account/IP policies still apply across gateway instances.
- **DeepAI text requests:** Use one user message with text content and set
  `stream` to false or omit it. The official text endpoint accepts a single
  text input and does not expose Chat Completions options. The adapter rejects
  unsupported options instead of ignoring them.
- **Credential headers:** A `deepai` API-key credential sets `Api-Key`. An
  `openai_compat` API-key credential sets Bearer authorization. A
  `deepai_code` API-key credential also sets `Api-Key`, because the Code lane
  refuses Bearer with 401 `auth_required`.
- **DeepAI Code lane:** `provider = "deepai_code"` reuses the OpenAI-compatible
  adapter against `https://api.deepai.org/deepai_code`; the lane version header
  `x-deepai-code-theos = "7"` is a deployment header, not a credential, and a
  request without it is refused with 426. Models whose
  `theosPerRequest` is `"0"` cost nothing; the rest draw on the account's
  daily metered balance, and a `403 theos_exhausted`/`theos_insufficient` is
  classified as a spent quota, not a dead credential. That lane reports no
  `x-ratelimit-*` or `retry-after` headers, so keep `rpm`/`rpd` quotas
  conservative instead of relying on upstream hints. `machine_required` and
  `social_login_required` are credential refusals: the leg parks until the
  account signs in with Google or Apple and registers a machine.
- **Per-deployment upstream headers are configurable:** `headers` on
  `[[models.deployments]]` sets extra headers, for example provider-specific
  attribution headers, and accepts `env:`/`file:`
  references for the value. Hop-by-hop names and a keyed deployment's own
  `Authorization`/`x-api-key` are rejected, as are duplicate, invalid, or
  control-character entries, so do not set the credential header again there.
- **Kinds:** the server registry includes `deepai` for the official text API and
  `deepai_code` for DeepAI Code's keyed Chat Completions lane.
  `/v1/responses` is an **inbound** route converted for existing adapters, not a
  native upstream `provider = "responses"` implementation. A config string parsing
  does not mean a provider kind exists in the server registry.
- **Local quotas:** `quota` accepts `rpm`, `rpd`, `tpm`, `tpd` and `concurrent`,
  each a sliding window (requests or estimated tokens per minute or day). Numbers
  must be positive. `[[shared_quotas]]` can share those ceilings across
  deployments and also accepts fixed anchored windows (`fixed`) for recurring
  allowances such as a 1M-token 30-day provider cycle. The anchor pins the phase,
  so an account-specific reset date still has to be copied from the provider's
  dashboard. There is no money ceiling: a provider that grants a free spending
  cap has to be enforced upstream. Keep paid billing off where possible and
  monitor upstream limits. Do not use gateway fallback to bypass account/IP
  policies.

## Ready-to-paste configuration

Each block is a **separate complete `llmux.toml`**, not a fragment to concatenate.
The temporary/free-offer scan also exists combined, as
[`examples/llmux.free-providers.example.toml`](../examples/llmux.free-providers.example.toml).
Export `LLMUX_CLIENT_KEY` and the named upstream key first; llmux2 accepts only
`env:`/`file:` secret references, not inline secrets. Free tier eligibility is
your responsibility, not the config’s.

Use only non-sensitive test prompts initially. Syntactic/runtime-config validation
does not verify a live key, current free eligibility, model access, or generation.
For Google, select a model shown as free in your existing project's AI Studio;
the placeholder below is deliberate. For SambaNova, substitute the console's
current base URL. Neither placeholder is environment-variable interpolation:
llmux2 resolves `env:` for secrets only, not URLs/model IDs.

### Cloudflare Workers AI

Replace `ACCOUNT_ID` with the Cloudflare account ID; token must have Workers AI
inference permission for that account. Stay on Workers Free for a hard free cap.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "cloudflare-key"
kind = "api_key"
provider = "openai_compat"
key = "env:CLOUDFLARE_API_TOKEN"

[[models]]
name = "free-cloudflare"
[[models.deployments]]
id = "cloudflare"
credential = "cloudflare-key"
base_url = "https://api.cloudflare.com/client/v4/accounts/ACCOUNT_ID/ai/v1"
upstream_model = "@cf/meta/llama-3.1-8b-instruct"
```

### DeepAI Code (Google- or Apple-signed-in account)

The key comes from the DeepAI account's API keys page; the account itself must
have signed in with Google or Apple, or be on DeepAI Pro with a verified email,
otherwise every request fails with `403 social_login_required`. Every model
below costs 0 theos, which keeps the leg free on the account's daily balance.
A brand-new account or day can answer `403 machine_required` until the account
registers a machine; that is an account step, not a route through llmux2.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "deepai-code-key"
kind = "api_key"
provider = "deepai_code"
key = "env:DEEPAI_CODE_KEY"

[[models]]
name = "claude-haiku-5-5"
[[models.deployments]]
id = "claude-haiku-5-5-deepai-code"
credential = "deepai-code-key"
base_url = "https://api.deepai.org/deepai_code"
upstream_model = "claude-haiku-5-5"
headers = { x-deepai-code-theos = "7" }
quota = { rpm = 30, concurrent = 4 }
```

Repeat the `[[models]]` block for `deepseek-v4.1-flash`, `glm-5.3-flash`,
`mimo-2.6-flash`, `qwen-3.8-flash`, `minimax-m3.1-flash`, `muse-ember`,
`solar-mini-4`, `gpt-6-luna`, `mimo-2.6-pro`, `glyph-cluster` and
`deepai-cyber`. Do not add the metered models (`minimax-m3` = 2 theos,
`glm-5.3` = 3, `claude-sonnet-5-5` = 10, `gpt-6.1-sol` = 10 per request)
without a spending decision; the daily balance is small.

### JetBrains Junie Lite (free tier, ends 2026-12-31)

Junie Lite serves `gpt-6-luna` at zero cost for JetBrains accounts until
2026-12-31. There is no public API key for the free tier; access is the Junie
CLI's OAuth login (one browser sign-in, out of band). The refresh token never
rotates, and the bearer for inference is the OIDC `id_token`, not the access
token — hence `token_field = "id_token"`. The static headers are required:
`x-llm-model: openai` routes the request at the edge (a wrong value is a 404),
and `x-forced-license-free: 2` activates the free license interpretation (a
missing one is a 403). The credit balance always reads 0.0 even when healthy,
so quota exhaustion can only be observed through 429/403 responses. Backup/failover
positioning only: one account, one model, program ends 2026-12-31.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "junie-lite-oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "https://oauth.account.jetbrains.com/oauth2/token"
client_id = "junie-cli"
refresh_token = "file:secrets/junie-refresh-token"
token_field = "id_token"

[[models]]
name = "gpt-6-luna"
[[models.deployments]]
id = "gpt-6-luna-junie-lite"
credential = "junie-lite-oauth"
base_url = "https://ingrazzio-cloud-prod.labs.jb.gg/v1"
upstream_model = "gpt-6-luna"
headers = { x-llm-model = "openai", x-keep-path = "true", x-forced-license-free = "2", x-client-feature-id = "junie", x-accept-eap-license = "false", x-accept-release-license = "false", openai-version = "2020-11-07" }
quota = { rpm = 20, concurrent = 3 }
```

### AutoClaw managed gateway (desktop-app sign-in, unofficial path)

AutoClaw 2.6.1's desktop app reaches an OpenAI-compatible managed gateway
with a signed-in account. The route is reconstructed from the app bundle
(spec: `Shared/free-prospecting/autoclaw-261-gateway-spec-2026-12-04.md`),
not from a published API, and **third-party use of its refresh endpoint is
not officially permitted as far as we know**. Treat the leg as free but
fragile: the operator may change the signing scheme, codes or model list
without notice. The 2026-12-04 account shows a 7-day credit grant that
expires; nothing here is a standing capacity promise.

What the gateway does per request: it sends the account's access token as
`X-Authorization: Bearer <token>` (never `Authorization`), plus
`X-Auth-TimeStamp` (unix seconds) and `X-Auth-Sign` = `md5("<appId>&<ts>&<appKey>")`
in lowercase hex. The access token is a 24-hour JWT; llmux2 refreshes it 5
minutes before its `exp` claim through `POST /userapi/v1/refresh` with the
refresh token (30-day) and the device id, falling back once to
`/userapi/v1/agent-refresh` when the first answers `400002`. The response's
refresh token always replaces the stored one. Only `{"code":0}` is success;
`400000`, `410004`/`410005` and anything else leave the leg to the existing
background backoff and never prompt a re-login loop.

Service codes arrive on a 403 with a top-level `{"code":N}` envelope:
`810000` parks the leg as a spent quota (`QuotaExhausted`, no reset time is
reported), `810001` is a rate limit that honors `retry-after-ms`, and
`410004`/`410005` (banned/deleted account) park the leg without a refresh.
A 402 keeps the generic points-insufficient handling. The other `8200xx`
codes fall through as a plain 403.

Preparing the tokens: sign in to the AutoClaw desktop app once, then stop
the app (its own refresh may rotate the token out from under llmux2). The
state file holds the signed-in account's `access_token`, `refresh_token`,
`device_id` and `api_base_url`; a login helper that writes it is not part
of this change. Create it with mode 0600 from the app's own account store
or a one-time export, then point `state_file` at it. The signing client
identifier and key (`app_id`, `app_key`) are the same for every install of
the app; keep them in `env:`/`file:` references like any other secret
rather than in the config file.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "autoclaw"
kind = "autoclaw_portal"
provider = "autoclaw"
state_file = "/var/lib/llmux/autoclaw/state.json"
app_id = "env:AUTOCLAW_APP_ID"
app_key = "env:AUTOCLAW_APP_KEY"

[[models]]
name = "glm-5.3-flash"
[[models.deployments]]
id = "glm-5.3-flash-autoclaw"
credential = "autoclaw"
base_url = "https://autoglm-api.autoglm.ai/autoclaw-proxy/proxy/autoclaw"
upstream_model = "zai_glm-5.3-flash"
headers = { x-version = "2.6.1", x-tm = "mac", x-product = "autoclaw", x-auth-appid = "<same value as app_id>", x-lang = "zh-CN", x-channel = "official", x-client-type = "pc", x_trace_id = "autoclaw-desktop" }
billing = "free"
```

`x-auth-appid` must hold the same value as `app_id`; nothing cross-checks
the two, so copy the value from the same source. The static headers mirror
what the desktop client sends; they are not secrets and live in the
deployment's `headers` map. The model list is what the account's model-config endpoint
returned on 2026-12-04 (`zai_glm-5.3-flash` at low credit consumption is the
safest free choice; `zai_glm-5.4` and `zaicoding_glm-5.3` consume credits
fast). `zai_auto` is not registerable: the server picks the model, which
llmux2 cannot resolve to a canonical name.

### Kilo Gateway (official API key)

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "kilo-key"
kind = "api_key"
provider = "openai_compat"
key = "env:KILO_API_KEY"

[[models]]
name = "free-kilo"
[[models.deployments]]
id = "kilo"
credential = "kilo-key"
base_url = "https://ai-gateway.kilo.ai/api/v1"
upstream_model = "kilo-auto/free"
```

### Google AI Studio (coordinate with existing mapping)

Replace `FREE_MODEL_FROM_YOUR_PROJECT` with a currently free-eligible model ID;
do not reuse the consumer Antigravity credentials. Multiple keys in one project
share quotas. Project limits are not encoded here.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "gemini-key"
kind = "api_key"
provider = "openai_compat"
key = "env:GEMINI_API_KEY"

[[models]]
name = "free-gemini"
[[models.deployments]]
id = "gemini"
credential = "gemini-key"
base_url = "https://generativelanguage.googleapis.com/v1beta/openai"
upstream_model = "FREE_MODEL_FROM_YOUR_PROJECT"
```

### Kilo Gateway (mixed anonymous and keyed)

One public model uses anonymous access first, then its official API key after a
429 or another eligible failure. Only the keyed deployment needs an upstream
secret. No fake Bearer token is sent for anonymous requests. Hourly IP limits and
keyed account quotas remain upstream policies; this is not permission to evade
them; llmux2 does not gate paid models, so choose carefully.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "kilo-key"
kind = "api_key"
provider = "openai_compat"
key = "env:KILO_API_KEY"

[[models]]
name = "free-kilo-mixed"
[[models.deployments]]
id = "kilo-anonymous"
auth = "none"
provider = "openai_compat"
base_url = "https://ai-gateway.kilo.ai/api/v1"
upstream_model = "kilo-auto/free"
priority = 0

[[models.deployments]]
id = "kilo-keyed"
credential = "kilo-key"
base_url = "https://ai-gateway.kilo.ai/api/v1"
upstream_model = "kilo-auto/free"
priority = 10
```

### AI Horde (official anonymous access)

No upstream key is needed: the official chat front selects the anonymous key
when Authorization is omitted [H4]. For registered access instead, use an
`api_key` credential through an env/file reference. Refresh the live model
catalog before use; expect queues and worker turnover.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]
request_timeout_ms = 300000

[[models]]
name = "free-horde"
[[models.deployments]]
id = "horde"
auth = "none"
provider = "openai_compat"
base_url = "https://oai.aihorde.net/v1"
upstream_model = "koboldcpp/Artemis-31B-v1.2"
quota = { concurrent = 1 }
```

### SambaNova (evaluation only)

Replace the entire URL `https://YOUR_CONSOLE_HOST/v1` with the console-issued
base URL; the current quickstart does not verify a fixed public URL. This block
is a parseable template, not a verified endpoint. Do not use for production.

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "samba-key"
kind = "api_key"
provider = "openai_compat"
key = "env:SAMBANOVA_API_KEY"

[[models]]
name = "free-samba-eval"
[[models.deployments]]
id = "samba"
credential = "samba-key"
base_url = "https://YOUR_CONSOLE_HOST/v1"
upstream_model = "gpt-oss-120b"
quota = { rpm = 20 }
```

### Cohere (evaluation only)

```toml
[server]
client_keys = ["env:LLMUX_CLIENT_KEY"]

[[credentials]]
id = "cohere-key"
kind = "api_key"
provider = "openai_compat"
key = "env:COHERE_API_KEY"

[[models]]
name = "free-cohere-eval"
[[models.deployments]]
id = "cohere"
credential = "cohere-key"
base_url = "https://api.cohere.ai/compatibility/v1"
upstream_model = "command-a-plus-05-2026"
quota = { rpm = 20 }
```

### Temporary/free-offer config


The compatibility request names `deepseek-v4.1-flash`, `minimax-m3.1-flash` and
`hy4-flash` are preserved. DeepSeek groups the packet and OpenCode legs under one
canonical model with per-deployment context caps; the other source-specific lanes
keep provider-prefixed request names.

The complete temporary-offer inventory is maintained in
[`examples/llmux.free-providers.example.toml`](../examples/llmux.free-providers.example.toml)
rather than duplicated here. It contains the exact `shared_quotas`, expiry
timestamps, upstream IDs and `billing = "free"` markers for Experiential,
packet.ai, OpenCode, NVIDIA NIM and freemodel.in. Before copying it,
edit the freemodel fixed-window anchor to the account cycle shown in its
dashboard; every other value is either a documented account ceiling, a dated
promotion end, or the conservative guard described in the table above.
Groq is a conditional candidate, not a verified free recommendation in this
snapshot. Its real config shape is already demonstrated in
[`examples/llmux.example.toml`](../examples/llmux.example.toml); confirm account
free eligibility and current free limits before adopting it. No snippets are
provided for providers whose current offer is paid, retired, provenance-unclear,
or otherwise not established as free.

### Devin SWE-2 (devin_acp bridge)

Not an HTTP provider: the gateway spawns `devin acp --agent-type summarizer`
per request over ACP on stdio. `swe-2-high` is marked Free by `devin models`;
`swe-2-high-lightning` is paid. The CLI must be installed on the gateway host
(LLMUX_DEVIN_BIN) and signed in under a dedicated home (LLMUX_DEVIN_HOME,
default `$HOME/.devin-sandbox`).

```toml
[[models]]
name = "swe-2"
capabilities = { stream = true, max_context = 262144 }

[[models.deployments]]
id = "devin-swe2-high"
auth = "none"
provider = "devin_acp"
upstream_model = "swe-2-high"
priority = 0
timeout_ms = 120000
```

## Validation performed

All seven HTTP-provider TOML blocks were extracted verbatim into separate temporary config
files outside the repository (the Devin `devin_acp` block below was checked with
`llmux-server --check` instead, since it is not an `openai_compat` snippet). A small external Rust harness depending on this
checkout's `llmux-config` called `RuntimeConfig::load` for every file, supplying
non-secret printable placeholder environment values and asserting one model,
the expected deployments, and `openai_compat`. No production credentials or upstream
inference calls were used. Output:

```text
PASS free-cloudflare: 1 model, 1 deployment(s), openai_compat
PASS free-kilo: 1 model, 1 deployment(s), openai_compat
PASS free-gemini: 1 model, 1 deployment(s), openai_compat
PASS free-kilo-mixed: 1 model, 2 deployment(s), openai_compat
PASS free-horde: 1 model, 1 deployment(s), openai_compat
PASS free-samba-eval: 1 model, 1 deployment(s), openai_compat
PASS free-cohere-eval: 1 model, 1 deployment(s), openai_compat
Validated 7 documentation snippets with RuntimeConfig::load (placeholder env secrets; no upstream calls).
```

The current temporary-offer example is covered by the
`shipped_examples_keep_the_free_offers_out_of_the_quickstart` parser test. It
loads the TOML with placeholder environment values and checks structure and
generic rules only: every free deployment states `billing = "free"` and a
defined shared quota, plus the OpenCode and Kilo catalog sources and the
configured quota guards. It does not pin deployment IDs, expiry dates, or exact
route counts, so a rotated temporary offer or a changed dated inventory does not
flip the permanent check. Alias resolution and multiple legs are covered by a
fixed synthetic-input test instead.

The 2026-12-17 status above (which NIM lanes were active, expired, or absent,
including Qwen4 and Mistral Large 4) is a dated audit record, not an automated
guarantee. No permanent test asserts that dated NIM inventory.
Fixed catalog fixtures test explicit free signals and reject priced, unmarked,
malformed, or expired entries. No live upstream calls are made.

Checks run on 2026-12-17:

```text
cargo fmt --all -- --check: passed
cargo clippy --locked --workspace --all-targets -- -D warnings: passed
cargo test --locked --workspace: passed
cargo test --locked -p llmux2-ops: passed
cargo test --locked -p llmux-bench: passed
cargo test --locked -p llmux-config shipped_examples_keep_the_free_offers_out_of_the_quickstart: 1 passed
cargo test --locked -p llmux-config structural_free_leg_ignores_billed_fallback_disabled_and_expired_legs: 1 passed
cargo test --locked -p llmux-server --test free_catalog: 8 passed
cargo test --locked -p llmux-config --test free_catalogs: 15 passed
```

- **DV1** Local `devin models` catalog output on the gateway host:
  `swe-2-high   SWE-2 High   [262K context, Free]` and
  `swe-2-high-lightning   SWE-2 High Lightning   [262K context, $1 / 1M Input, new]`.
  The Devin block above was validated the same way: `llmux-server --check` on a
  minimal config carrying only the `swe-2` model and its `devin_acp` deployment
  passed. The catalog is fetched live by the gateway; a stale upstream id is
  skipped like a cooled deployment (see the routing spec).

This validates config loading only: placeholders, actual account entitlements,
live generations, upstream payload edge cases and UI rendering were not tested.
The keyless implementation also has loopback tests asserting absent upstream
Authorization and mixed-auth fallback with independent cooldown/RPM limits.


### Krafton Raon `raon-1-mini` (time-limited free)

Raon is an OpenAI-compatible Chat Completions upstream: configure the existing
`openai_compat` provider with base URL `https://raon-api.krafton.ai/v1`, a
bearer API key, and exact upstream model id `raon-1-mini` (262,144-token combined
context). The ready-to-copy isolated example is `examples/llmux.raon.example.toml`;
it is intentionally keyless and uses `env:RAON_API_KEY`. Do not duplicate `/v1`
in the base URL.

The example is inert by default. Its credential has `disabled = true`, and its
deployment carries a parked sentinel `expires_at`. The sentinel is not a
provider-published end time. Raon currently advertises a time-limited free
offer. As of 2026-12-01, the official docs say the model is "free for a
limited time" but do not publish an end time. Before enabling the example,
replace `expires_at` with the provider-published end time when one exists. If
none exists, choose a short internal re-verification time. Also verify the
account-specific price, quota, and expiry after authentication before
production use. Do not convert the lane to billed automatically when the
sentinel or chosen expiry passes. Re-verify the offer and update the config
instead. Its reasoning output is returned in the OpenAI-compatible
`message.reasoning` field and counts toward `max_tokens`.
