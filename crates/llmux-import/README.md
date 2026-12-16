# OmniRoute importer

```sh
cargo run --locked -p llmux-import -- --input export.json --output llmux.toml
# Optional: --secrets-dir /absolute/private/directory
cargo run --locked -p llmux-server -- llmux.toml
```

Use OmniRoute's operator-only `GET /api/settings/export-json` export
(`_meta.version = "omniroute-v3-legacy-export"`). Treat the input as sensitive:
it contains plaintext credentials. Unknown fields are tolerated. Unversioned
legacy JSON is accepted with a warning, including combos stored as `data` JSON.

Regeneration can run offline from a saved export. Pass it with `--input`
or set `LLMUX_IMPORT_SNAPSHOT` to the path of the private snapshot and omit
`--input`. An explicit `--input` always takes precedence. The importer
does not refresh or remove its input.

Raw SQLite table dumps are also auto-detected by the `provider_connections`
root; use the same CLI command without converting the file first. Supported
tables are `provider_connections`, `provider_nodes`, `combos`, and optional
`api_keys`. Snake_case columns and boolean or 0/1 `is_active` values are
normalized into the same import path. Combo `data` may be an object or JSON
string; steps retain their camelCase fields such as `connectionId`.
JSON columns (`custom_headers_json`, `provider_specific_data`, and
`rate_limit_overrides_json`) accept objects, encoded objects, or null;
malformed values fail without printing their contents. Connections and steps
marked `usable: false` are skipped with warnings in either input format.
Model aliases from `key_value.modelAliases` (or `key_value` table rows) and
enabled `model_combo_mappings` are imported. Other namespaces and overrides are
ignored with one summary warning. Provider-specific base URL overrides are
applied before node/catalog defaults. No table-dump contents are required as
repository fixtures.

Redacted credential placeholders with printable non-whitespace ASCII are
treated as opaque credentials and written only to secret files, never TOML or
logs. This permits offline validation, not working upstream authentication;
replace placeholders securely before use.

The output directory must already exist. The default secret directory is
`secrets/` beside the output. On Unix, the directory is secured to 0700 and each
secret is exclusively created at 0600; existing output/secret files are never
overwritten. TOML contains absolute `file:` references, never credential values.
Move the secrets and update references together when relocating the config.
On failure, newly created secret files may remain; review/remove them before
retrying. Non-Unix secure file creation is not supported.

Active API-key connections become credentials. Each nonempty combo becomes a
canonical model; connection priorities sort ascending within each step. Pinned
connections and allowed-connection lists restrict selection. Nested combos expand
inline (cycle/depth/deployment limits and a 1024-step work budget per top-level
combo, including references producing no deployments); nested routing policy is not preserved.
Round-robin combos use equal deployment priority; other unsupported strategies
are approximated as sequential priority. Warnings and an import summary go to
stderr. Model names may contain spaces or punctuation in llmux; generated IDs
are sanitized and deduplicated. If there are no client keys, set
`LLMUX_CLIENT_KEY` before starting the server.

Built-ins: openai, anthropic, groq, deepseek (`ds` step alias),
mistral, xai, together, fireworks, cerebras, gemini, morph, aihorde, kilo, kilocode.
Two reviewed Antigravity routes are imported through existing Gemini API-key
connections: `antigravity/gemini-3-flash` uses `gemini-3-flash-preview`, verified
by the operator using Gemini `models.list` on OCI
(https://ai.google.dev/api/models#method:-models.list).
`antigravity/gemini-3.1-flash-lite` uses the GA `gemini-3.1-flash-lite`:
OCI verified all five Gemini keys list it and `generateContent` returned 200
with that `modelVersion`. Both routes receive Gemini's `seed`/`user` stripping.
The direct name, aliases, and combo legs use all eligible built-in Gemini
connections in priority order. Antigravity source connection pins/allowlists
cannot transfer to Gemini and are replaced with that eligible set, with a warning;
step `usable: false` and malformed restrictions still fail closed.
An imported native Antigravity OAuth connection takes precedence over the
Gemini rewrite and serves the requested model id unchanged; without either an
imported Antigravity connection or an eligible Gemini connection, no native
replacement is emitted. No other Antigravity models are mapped.
The optional OmniRoute fallback follows native deployments using the normal
fallback rules; omitting the fallback flags leaves only Gemini deployments.
These use the existing Gemini accounts' quota/billing, not a free-tier guarantee.
To roll back the mapping, regenerate using the previous importer version.

### Context-window overrides

`modelContextOverrides` export rows (`provider`, `modelId`, `realContext`)
and SQLite `model_context_overrides` rows (`provider`, `model_id`, `real_context`)
set the existing deployment `max_context` field. Values must be positive integer
token counts that fit `u32`. Provider identities use the same custom-node and
registry-alias rules as routing. Model IDs match the actual upstream model
exactly, including embedded slashes; limits are not copied from a replaced
checkpoint onto its replacement. Both manual and auto-discovered rows apply.

Combos, nested combos, and aliases retain each native deployment's own limit;
there is no invented single window for a heterogeneous combo. OmniRoute fallback
deployments remain unchecked because their capacity is unknown. This uses the
gateway's existing context-fit routing (prompt estimate plus requested output),
not a new token clamp or output-limit policy. `/v1/models` is unchanged and does
not advertise these limits; the admin model metadata still exposes the existing
model-level capability field, not per-deployment overrides.

The import report counts applied rows once, ignored rows with no imported native
deployment, and invalid rows. Duplicate normalized provider/model keys keep the
first valid row and warn. Invalid values warn without echoing their contents.
`model_capability_overrides` / `modelCapabilityOverrides` rows are counted as
unsupported: input-only limits, output-only limits, and message-part limits must
not be misrepresented as total context windows. No capability/output enforcement
is added. With no context rows, deployment limits remain unchanged. To roll back,
regenerate with the previous importer or omit the context override table.

### Anthropic sampling parameters

`anthropic` deployments whose upstream model is `claude-<family>-5…` or
`claude-opus-4-8…` (`.` or `-` separators) import with
`strip_request_fields = ["temperature", "top_p"]`, because Anthropic rejects
those fields for these models. Older Claude models are unchanged.

### Provider parameter compatibility

Deployments with a DeepSeek upstream model ID set
`strip_request_fields = ["seed", "user", "safety_identifier", "reasoning.effort"]`
using the core per-deployment option on `openai` and `openai_compat` adapters,
independent of the connection provider or public combo name. Other adapters,
including `anthropic-compatible` nodes, import without DeepSeek field stripping
because those protocols do not carry those fields.
After routing-prefix stripping, matching is case-insensitive:
the final model segment starts with `deepseek-` and has a nonempty suffix, or a
preceding vendor segment is exactly `deepseek` or `deepseek-ai`. This includes
DeepSeek models hosted by compatible gateways and applies to matching fallback
upstream IDs too; the catch-all is unchanged. Substring lookalikes such as
`notdeepseek-r1` or `deepseekish/r1` do not match. `logprobs` and `top_logprobs`
are preserved. Non-DeepSeek upstream IDs remain unchanged, including on an
official DeepSeek connection. Roll back by regenerating with the prior importer.
Remove that deployment field to roll back stripping.
Gemini OpenAI-compatible deployments on the exact host
`generativelanguage.googleapis.com` also strip `seed` and `user`, independent of
provider or model name. Only those two fields are added: Google's
[compatibility documentation](https://ai.google.dev/gemini-api/docs/openai) does
not specify their rejection, while OmniRoute's native Gemini request translator
constructs a new payload without them. No additional unsupported-field rejection
is inferred from that translation. Reasoning and logprobs fields are preserved;
existing DeepSeek stripping is retained if both rules match. Other hosts and
unsupported adapters are unchanged. Remove the field or regenerate with the
previous importer to roll back.
The URL/protocol table comes from
OmniRoute `open-sse/config/providers/registry/<provider>/index.ts`.
Custom `openai-compatible` chat and `anthropic-compatible` nodes use `baseUrl`;
custom prefix aliases are resolved. llmux appends `/chat/completions` or
`/messages`, so built-in URLs omit that suffix, retaining `/v1` where present.
For custom nodes, routing prefixes/internal node IDs are stripped from the
upstream model; model vendor segments such as `openai/` are preserved. Repeated
node routing segments are stripped, matching OmniRoute's resolver.
Connection `providerSpecificData.baseUrl` wins over the node/catalog URL;
chat/message endpoint suffixes are removed because llmux appends them.
Node `customHeaders` (`custom_headers_json` in table dumps) become per-deployment
headers. Connection `providerSpecificData.customHeaders` replaces the whole node
map, including an explicitly empty map, rather than merging individual keys.
All values are written to 0600 files and referenced with `file:`; input strings
beginning `env:` or `file:` are treated as literal upstream values, not opened.
Malformed, invalid, or forbidden headers skip the connection with a content-free
warning. Core header validation applies: credentialed deployments cannot override
Authorization or their adapter's credential header; custom OpenAI-compatible
nodes explicitly using `authType = "none"` may provide Authorization without a
credential. Remove custom headers to roll back; no header values appear in TOML.
Loopback, localhost (including subdomains), unspecified addresses, and mapped
IPv4 loopback addresses are skipped with a warning before writing credentials.
This does not test DNS resolution or network reachability. Morph is imported
only at its official `https://api.morphllm.com/v1` endpoint. A built-in Morph
connection's loopback override is replaced with that official endpoint, with a
warning: OCI verified the existing key lists `morph-dsv41flash-1017` at
`https://api.morphllm.com/v1/models` and returns chat logprobs. This reviewed
exception does not apply to custom nodes or other loopback providers, and does
not accept arbitrary nonofficial Morph hosts or unspecified bind addresses.

The reviewed combos `deepseek-v4.1-flash`, `deepseek-v4.1-flash-fast`,
`deepseek-v4.1-flash-1017`, `deepseek-v4.1-flash-1017-fast`, and
`deepseek-v4.1-flash-1017-ultrafast` move the official Morph
`morph-dsv41flash-1017` deployments ahead of Vibe/Mistral and bridge replacements.
The three fast combos start with Morph; the two base combos keep declared Numes
ahead of Morph. Remaining legs retain their relative order. OCI observed Mistral
rejects logprobs and could not verify Numes logprobs (503); this is an explicit
reviewed routing-policy change, not a general capability sort or a claim about
OmniRoute's original order. Other combo names/models/endpoints are unchanged.
No logprobs fields are stripped. An enabled OmniRoute fallback remains last.
To roll back, remove the reviewed
Morph endpoint exception and combo-order policy before regenerating config.

`--morph-ultra` marks keyed connections to the official Morph endpoint as
Ultra-plan credentials. The importer keeps only the reviewed DeepSeek plus
Kimi K3.1 subset — `morph-kimik31`, `morph-dsv41flash`,
`morph-dsv41flash-1017`, and `morph-dsv41flash-abliterated` — not every id
Morph may mark with Ultra metadata. It warns and drops other Morph upstream
ids, and
writes the same exact list as the credential's `allowed_upstream_models` so
later hand-added out-of-plan legs fail config validation. `morph-kimik3` and
`morph-kimik3-fast` are excluded even though the Ultra prose calls
`morph-kimik3` a K3.1 alias: Morph's machine-readable model catalog identifies
`morph-kimik3` as `moonshotai/Kimi-K3`, while `morph-kimik31` is
`moonshotai/Kimi-K3.1-Pro`. Exact whitelisting therefore uses only the
canonical K3.1 id; if the prose is right, nothing is lost because
`morph-kimik31` serves the same model, and if the catalog is right, a K3 leg
never enters a K3.1-only config. `morph-kimik3-abliterated` is excluded
because Morph bills it per token even for privileged-access accounts. The
DeepSeek Abliterated id remains listed because the Ultra plan covers it without a token meter when the account
has privileged access; without that approval Morph rejects it rather than
billing list price. Without `--morph-ultra`, Morph imports are unchanged
because the importer cannot infer a key's plan.

Free XPLabs (Experiential Labs) routes go first in the reviewed combos
`gpt-6-luna`, `deepseek-v4.1-flash` and `deepseek-v4.1-flash-fast` (after Morph
in the fast combo), using the active API-key connection of the custom
`experlabs` node at `https://api.experientiallabs.ai/v1`. A declared leg for the
same model moves instead of duplicating. OCI saw `usage.cost` 0 for both models
and logprobs on DeepSeek; the Free tier allows 10 RPM and 1M tokens/day shared,
so a 429 falls through to the next leg. Billed XPLabs models (Haiku 5.5,
Qwen3.8 27B, the 1017 model) are dropped with a warning in every combo and
strategy — the account is overdrawn, so nothing billed may draw on it — and a
combo left with no deployments is skipped. Other names are unchanged.

The existing source combo `gpt-6-luna` also has a reviewed Respan secondary
policy, opt-in via `--openrouter-replacements`. After its surviving source
legs (Experlabs stays first), the importer
appends `gpt-6-luna`, `openai/gpt-6-luna`, and `perplexity/gpt-6-luna`, in that
order, on one active API-key custom OpenAI-compatible connection with prefix
`respan` and normalized base URL `https://api.respan.ai/api/v1`. OCI verified
Responses JSON and SSE on this reviewed direct route. Azure OpenAI, Azure
Foundry, and Bedrock variants are not included. Missing, inactive, OAuth,
anonymous, Codex, wrong-protocol and wrong-endpoint connections are ineligible.
The first eligible connection in existing connection-priority order is used;
this does not rotate across keys. Each upstream ID already present on that
endpoint is skipped. Existing legs retain their order, appended legs receive
consecutive priorities, and optional OmniRoute fallback remains last.
No primary is synthesized for an empty/missing combo. Round-robin combos are
unchanged with a warning because equal priorities cannot express a secondary.
Normal endpoint normalization applies (trailing slash and `/chat/completions`
suffix removal), including connection-level base URL overrides. No live model
discovery or credential values are included in the generated config/warnings.
To roll back an individual route, remove its model ID from `secondary.rs`;
remove the reviewed row to disable all three, then regenerate config.

Gemini uses Google's documented OpenAI-compatible endpoint
`https://generativelanguage.googleapis.com/v1beta/openai`, not OmniRoute's native
Gemini protocol endpoint. See https://ai.google.dev/gemini-api/docs/openai.
Gemini connection overrides at Google's native `/v1beta` root are normalized
to `/v1beta/openai`; overrides at other roots are skipped with a warning.

AI Horde (`aihorde`) uses the official OpenAI-compatible
`https://oai.aihorde.net/v1` endpoint, not its native asynchronous API. Active
`no-auth`/`none` Horde connections use deployment `auth = "none"` with
`provider = "openai_compat"` and no credential or upstream secret file;
anonymous use may be restricted under load. API-key connections keep
their own key; a missing API key is not silently replaced. Vendor/model IDs
are preserved. Kilo (`kilo`, also OmniRoute's `kilocode` provider ID) uses
`https://ai-gateway.kilo.ai/api/v1` with an API key or the same explicit anonymous
auth mechanism. Anonymous requests send no Authorization header; Kilo's anonymous
limits apply per IP. Keyed Horde/Kilo connections with missing keys are skipped,
never downgraded to anonymous. Kilo custom nodes identified by prefix use the same
rules and must resolve to the official gateway URL. Native Horde `/api/v2` roots
are normalized to its official chat facade; other Horde roots are rejected.

Skip precedence is: unusable/inactive, replacement policy, auth/key validation,
then provider/URL validation (including loopback). Without explicit Workers AI
opt-in, Cloudflare Playground stays skipped with an official replacement hint:
it has no key-based HTTP API (the live executor is a headless browser TLS
fingerprint). Cloudflare direct (`cloudflare-direct`/`cfpd`) and DeepAI Code
(`deepai`/`deepai-code`) import as `openai_compat` when the export has a
baseUrl and a valid API key, including the reviewed loopback proxies
`http://127.0.0.1:8790/cfp/v1` and `http://127.0.0.1:8790/deepai/v1`. A
DeepAI or Cloudflare-direct row with no key and no baseUrl is still dropped.
DuckDuckGo and Cloudflare Playground have no native adapter. Their skip
warning names `--omniroute-fallback` and `--omniroute-key`. With both flags,
each of their export model ids, alias prefixes, and combos that use them gets
an OmniRoute fallback deployment last, with the same upstream model id.
For retirement, `--retire-omniroute-fallback` disables this generation even
when legacy fallback flags are still supplied. It does not edit routes
explicitly authored in the site overlay.
Other loopback URLs stay skipped.
xAI OAuth (`xai-oauth`/`xao`), Codex OAuth (`codex`/`cx`), and Antigravity
OAuth import when the export has a refresh token and a client id. A missing
refresh token or client id skips that row with a counted warning and does not
panic. Client secrets are copied only when the export contains one; none are
invented. xAI refreshes at `https://auth.x.ai/oauth2/token` and serves
`https://api.x.ai/v1`. Codex refreshes at `https://auth.openai.com/oauth/token`,
serves `https://chatgpt.com/backend-api/codex` through `openai_responses`, and
is limited to the imported gateway keys. Antigravity also requires a project
id (OmniRoute persists it at OAuth time, and the adapter cannot serve without
it), refreshes at `https://oauth2.googleapis.com/token`, and serves
`https://daily-cloudcode-pa.googleapis.com` with the same model id. When the
export omits the Antigravity OAuth client pair — OmniRoute stores only
per-connection tokens — the importer fills in the public client id and secret
the upstream Antigravity CLI embeds; export-supplied values still win and any
client secret is written to a secrets file like other credentials. Each
imported Antigravity connection gets its own credential and one deployment per
`antigravity` step in connection priority order. The
reviewed Gemini rewrite still applies only when no Antigravity OAuth
connection was imported. Factory is excluded because its organization is
deactivated. Augment (`auggie`) and Z.AI (`zcode`) are excluded because those
accounts are not being recharged. Inactive `lmarena` and `uncloseai` rows stay
out. HMS uses
the compatible-node header support above. Hints identify custom nodes
by their provider prefix and contain only fixed documentation URLs, never
connection-supplied URLs. Anonymous connections still pass provider/URL validation.
When an anonymous-only import has no client keys, loader validation uses a
unique temporary public marker file, safe for concurrent imports sharing a
secrets directory, which is removed on success or error; generated config
still requires `LLMUX_CLIENT_KEY` and retains no upstream credentials.

### Workers AI, free-only keyed Kilo, and official OpenRouter replacements

```sh
cargo run --locked -p llmux-import -- \
  --input export.json --output llmux.toml \
  --cloudflare-account-id-file /private/cloudflare-account-id \
  --cloudflare-token-file /private/cloudflare-workers-ai.token \
  --kilo-free-models /private/kilo-models.json \
  --kilo-key-file /private/kilo.key \
  --openrouter-replacements
```

The public API retains `import(...)` with safe defaults and adds
`import_with_options(..., &ImportOptions { ... })` for these flags. Both
Cloudflare paths are required together. The account ID file is read and trimmed;
it must contain 32 hexadecimal characters. llmux-config does not interpolate
file references inside URLs, so only that non-secret account ID is embedded in
`https://api.cloudflare.com/client/v4/accounts/<ACCOUNT_ID>/ai/v1`.
The token file is **never opened or copied by the importer**; the output contains
its absolute `file:` reference. The same applies to the optional external Kilo
key. The runtime must be able to read both files. Import-time validation uses
the real loader with a temporary public stand-in for external credentials;
existence, permissions, and contents of these runtime-owned files are deliberately
not validated. All stand-ins are removed, including on errors. Source-export
credentials continue to be validated and written as before.

Workers AI opt-in replaces `cloudflare-direct`/`cfpd` and
`cloudflare-playground`/`cfp` (including custom nodes with those prefixes) with
the official endpoint, never the bridge URL. Inactive/unusable/OAuth connections
remain excluded. Other providers' loopback checks are unchanged. Models use a
small source-linked allowlist in `src/policy.rs`, emitting exact `@cf/...` IDs.
Unknown, deprecated, and explicitly paid-plan-only models are warned and skipped;
in particular `@cf/meta/llama-3.2-1b-instruct` is never emitted. Catalog and billing
eligibility can change; review this allowlist before deployment.

#### Retired models and an optional current catalog

Legacy bridge `meta/llama-3.1-8b-instruct` legs (including `free-cloudflare`)
now use `@cf/ibm-granite/granite-4.0-h-micro`. This is an explicit model
substitution to a 3B instruct model, not the same 8B checkpoint: quality, latency, context, and neuron
usage can differ. The retired ID is never sent upstream. Cloudflare's
[May 8 deprecation notice](https://developers.cloudflare.com/workers-ai/changelog/#2026-05-08)
retired the original on May 30, 2026. The 8B FP8 page lists November 20, 2026
deprecation, and the FP8-fast page currently says unavailable, so neither is a
replacement. This unavailability refers specifically to **Llama 3.1 8B FP8-fast**,
not Llama 3.3 70B FP8-fast, whose model page remains available. Llama 3.2 3B is
also deprecated November 20, 2026. Instead, the current
[Granite model](https://developers.cloudflare.com/workers-ai/models/granite-4.0-h-micro/)
has no deprecation notice, supports text generation and function calling, and is
eligible for the daily free allocation, not unlimited free usage.
[IBM documents its 3B size](https://www.ibm.com/granite/docs/models/granite4-0).
Cloudflare's [neuron pricing](https://developers.cloudflare.com/workers-ai/platform/pricing/)
lists the following per **million** tokens (input / output):

| Model | Input neurons | Output neurons |
| --- | ---: | ---: |
| Retired Llama 3.1 8B instruct | 25,608 | 75,147 |
| Current Granite 4.0 H Micro (3B) | 1,542 | 10,158 |
| Llama 3.3 70B FP8-fast (not chosen) | 26,668 | 204,805 |

Granite uses about 94.0% fewer input neurons and 86.5% fewer output neurons
than the retired 8B. The free 10,000-neuron daily account allowance and
per-deployment RPM limitations below still apply.
On November 20, 2026, all nine allowlisted model pages linked in `src/policy.rs`
and the official changelog were rechecked; none of those targets had an announced
deprecation date. Pricing tables alone are not availability evidence.

Supply `--workers-ai-models /private/workers-ai-models.json` (API field
`workers_ai_models`) to intersect mapped upstream IDs with a saved successful
Cloudflare `GET /accounts/{account_id}/ai/models/search` response. The file must
contain `{"success":true,"result":[{"name":"@cf/..."},...]}`. An empty result
permits no Workers AI deployments; absent mapped targets are skipped with a
warning, including replacements. Malformed, unreadable, or failed API responses
abort import without echoing their contents. This filter never expands the
reviewed allowlist. Without it, the static policy remains in effect. Refresh
before import; a snapshot is not a runtime availability check.

OCI example (Bash, curl and jq), fetching every page without including deprecated
models. Do not enable shell tracing; the token is passed through stdin, not curl's
command-line arguments. Use a fresh snapshot filename:

```sh
set -eu
umask 077
SECRETS=/home/opc/llmux2/secrets
SNAPSHOT="$SECRETS/workers-ai-models.json"
test ! -e "$SNAPSHOT"
PAGES=$(mktemp -d "$SECRETS/workers-ai-pages.XXXXXX")
ACCOUNT=$(tr -d '\r\n' < "$SECRETS/cloudflare-account-id")
PAGE=1
while :; do
  { printf 'Authorization: Bearer '; tr -d '\r\n' < "$SECRETS/cloudflare-workers-ai.token"; printf '\n'; } |
    curl --fail --silent --show-error --header @- --get \
      "https://api.cloudflare.com/client/v4/accounts/$ACCOUNT/ai/models/search" \
      --data-urlencode include_deprecated=false --data-urlencode per_page=100 \
      --data-urlencode "page=$PAGE" --output "$PAGES/$PAGE.json"
  jq -e '.success == true and (.result | type == "array")' "$PAGES/$PAGE.json" >/dev/null
  test "$(jq '.result | length' "$PAGES/$PAGE.json")" -ge 100 || break
  PAGE=$((PAGE + 1))
done
jq -s '{success:true,result:[.[].result[]]}' "$PAGES/"*.json > "$SNAPSHOT"
chmod 600 "$SNAPSHOT"
```

Add `--workers-ai-models "$SNAPSHOT"` to the existing opt-in import command.
An older generated TOML is not rewritten automatically; regenerate the config
and restart the runtime. Rollback by using the prior config only if its upstream
models still work; removing the snapshot flag restores static filtering, not
retired upstream IDs.

**There is no Workers AI neuron or account-wide spending budget.** Core supports
`rpm`, `rpd`, `tpm`, `tpd`, and concurrency limits, but request/token counts cannot
enforce Cloudflare's model-dependent free neuron allowance. Imported Workers AI
deployments carry `quota.rpm = 30` (configurable with `--workers-ai-rpm`, which
requires the Cloudflare opt-in), and the shared `workers-ai` credential carries
a hard `quota.tpd = 6500` cap on estimated input tokens that binds across
every deployment on the account. The daily cap is sized so a day of admitted
input with output (including hidden reasoning tokens) up to 5x larger stays
under the documented 10,000-neuron free daily allowance at the most expensive
allowed model's rates (qwen3.8-27b: 6,500 × (0.040909 + 5 × 0.290909) ≈
9,720 neurons). The rpm cap is **per deployment** (combos, direct names, and
failover can multiply bursts). Credential quotas are hard ceilings — a
request whose estimate exceeds the remaining shared window is rejected even
on an empty window, unlike deployment quotas, which admit one oversized
request to an idle deployment. The shared tpd still cannot guarantee zero
charges: it counts estimated input tokens, so outputs above 5x input pass the
allowance. Use a Workers Free account/no paid overage at Cloudflare and
monitor its account-wide allowance.
See https://developers.cloudflare.com/workers-ai/platform/pricing/.

Keyed Kilo routes now fail closed unless `--kilo-free-models` supplies a saved
Kilo `/models` object (`{"data":[...]}`) or an array of model objects. Each row
needs `id` and `pricing.prompt` **and** `pricing.completion`, both exactly zero.
Use integer JSON `0` or decimal zero strings such as `"0.000"`; floating-point
numbers/exponent notation are conservatively rejected to avoid underflow or
rounding positive prices to zero. A bare array of names, `:free` suffix, or
`isFree` flag is not pricing evidence. Conflicting duplicate rows fail closed.
An empty catalog permits no keyed models; missing/malformed pricing excludes the
model. Refresh the snapshot before deployment; this is static policy, not live
price enforcement. Without a snapshot, keyed Kilo connections are skipped before
writing secrets. Anonymous Kilo behavior and authentication are unchanged.
`--kilo-key-file` adds keyed, official-endpoint free-only fallback connections,
after existing connections, without replacing anonymous authentication.

Direct OpenRouter connections are always skipped, including custom connections
targeting `openrouter.ai`; the importer writes neither their deployments nor
their credentials. Mixed combos retain eligible non-OpenRouter legs. Regenerate
old configs and remove retired OpenRouter credentials or routes from hand-managed
configs. A site overlay or OmniRoute fallback URL targeting OpenRouter is rejected,
and trusted configs cannot restore those deployments.

`--openrouter-replacements` explicitly enables the reviewed source-linked table
in `src/replacements.rs`; it never selects OpenRouter or xAI. It emits the listed
`openrouter/...` names only when the matching official endpoint is already
connected (including Mistral custom nodes such as `vibe`) or Workers AI is opted
in. This mode reserves the `openrouter/` namespace: available source combo/alias/
mapping routes for those names are replaced, not reused with unverified fallback
legs. Unavailable winning mappings still fail closed; all other namespaces keep
their existing precedence. Aliases targeting those OpenRouter IDs use the same
replacement path. Unknown IDs, new-key/paid-only
providers, unverified transports (including Gemma 31B via Gemini Interactions),
and unavailable targets remain unrouted with warnings. Pinned
OpenRouter connection restrictions are not redirected to unrelated connections.
Even with `--omniroute-fallback`, OpenRouter names and source aliases, mappings,
and nested routes are excluded from both fallback deployments and the catch-all.
Codex exclusions are computed before rewriting source combos, so replacement
cannot erase owner-only fallback restrictions.
Reviewed `:batch` IDs are synchronous same-model alternatives, with a warning:
batch scheduling and discounts are not preserved. Existing connected Anthropic,
Gemini, and Mistral keys may still be billable; this flag is not a promise of
free access on those providers. Omitting the flag disables these substitutions
without restoring the original OpenRouter connections.

The same flag also enables `src/bridge.rs`'s explicit reviewed DuckDuckGo and
DeepAI Code replacements. It does not call either web bridge or import their
authentication. Declared model identities come from OmniRoute's DuckDuckGo
model registry/catalog and the export's DeepAI node, aliases and same-model
combos; targets use exact existing imported model IDs. Only the listed
family/version/size variants are replaced. In particular, GPT Luna/Sol aliases,
Haiku effort suffixes, nested `ddgw/` wrappers and Gemma 31B are not inferred.
Numes replacements require its exact official API URL and a keyed OpenAI-compatible
connection; the other targets retain the reviewed official-endpoint checks.
Workers AI still requires opt-in and its curated/snapshot model checks.
Custom DeepAI nodes supply both node-ID and unambiguous prefix direct names;
existing combos, aliases and mappings still win collisions.

Bridge legs expand in place, except for the five reviewed DeepSeek-flash combos:
their verified Morph deployment precedes bridge replacements; the three fast
combos start with Morph, while the two base combos keep declared Numes ahead of
Morph. Other legs retain their relative order. Valid source bridge connection pins/allow-lists select no target
credentials: as with Antigravity, replacements use eligible official connections
instead, with a warning. Malformed restrictions and unusable legs remain skipped.
Existing combo/alias/mapping precedence is unchanged, and unavailable targets
remain unavailable. Explicit OmniRoute fallback follows the normal policy,
including owner-only Codex exclusions; bridge replacements do not add a new
fallback bypass. Removing the flag restores the previous bridge-skip behavior.
This is static declared-model equivalence, not a live inference or key-entitlement
check; existing official keys may be billable.

### Public model aliases

The importer uses llmux's existing model `aliases` field: aliases share their
canonical model's deployments without duplicating routing state. Combo names win
collisions; enabled mappings take precedence over legacy `modelAliases`, ordered
by descending priority then ascending creation time. Mapping targets use combo
IDs, not display labels. Missing/skipped targets are warned and never redirected
to another provider. Exact legacy aliases may target a combo (also `combo/name`),
a provider/model string, or a `{ "provider": "...", "model": "..." }` pair.
Direct targets expand through the same provider/connection checks as combo legs;
they create a canonical provider/model entry when needed. Alias chains are
flattened with cycle detection and a 128-hop limit.

### Direct provider/model IDs

Valid, usable model legs in retained combos and resolved direct alias targets
also supply direct canonical model entries. For each observed provider/model
pair, the importer emits the registry ID and its supported routing alias
(`ds`/`deepseek`, `kc`/`kilocode`), or the custom node's ID and nonempty,
unambiguous prefix. Registry routing aliases are not reassigned to another provider.
Observed direct strings with redundant custom routing segments remain usable;
only matching routing segments are stripped upstream, not vendor segments.
Each direct model uses **all eligible connections of its provider**, in ascending
connection priority, even when its source combo leg was pinned or restricted.
Anonymous connections use the same credential-free deployment mechanism.
Combo and alias names (including unavailable winning mappings) reserve their
names; direct collisions are skipped with deterministic warnings. Direct entries
never participate in real combo-reference lookup or consume its expansion budget.
Imported Codex OAuth connections are included and restricted to the imported
gateway keys. Factory, Augment, and Z.AI stay excluded.

No model catalog is invented or fetched. Node `models_path` values are discovery
paths, not model IDs; excluded-model lists are not positive catalogs. Provider
metadata in the inspected dump contains no positive model lists. Separate cached
`key_value` custom/synced catalogs are not used by this importer: this version
derives model IDs only from combo legs and resolved alias targets. A live
`/v1/models` response or traffic log is measurement input only.

Wildcard mappings are evaluated for known exact alias/mapping and combo-derived direct names; the
importer does not invent an unbounded model catalog. Wildcard alias names,
automatic catalog aliases, provider-scoped aliases, and settings-based aliases
are not imported. Unsupported or malformed entries produce warnings.

Not imported: cookie and browser-session auth, encrypted credentials, unsupported
providers/protocols (including custom Responses/custom-JSON nodes), custom chat
paths, wildcard models, per-key policies, shared
account quotas, global priority, runtime state, and combo config/transforms.
Only unrestricted active gateway keys are imported. Keys with model/connection/
combo/endpoint/scope restrictions, schedules, expiry/revocation, bans, rate/session/
spending limits or other recognized access-limiting policies are skipped, never
promoted to unrestricted llmux access. Provider-specific model transformations (e.g. Fireworks model-prefix
rewrites) are not applied: combo models must contain the actual upstream ID.
The importer validates generated URLs/config with llmux-config before writing;
it does not contact upstream providers or validate that credentials work.

### Dropping dead and user-interrupted routes

`--exclude-models PATH` reads a JSON array of model names — the shape
`llmux2-probe --dead-file` writes. Each listed name is skipped during emit:
its `[[models]]` entry, combo legs, and any alias resolving to it are dropped,
with a warning per name. Listed names also join the catch-all `exclude` set
when `--omniroute-fallback` is passed, so the wildcard cannot resurrect them;
without the fallback flags they simply disappear from `/v1/models`. The file
must contain only nonempty names — anything else aborts before output is
written. Re-import to restore a route that recovers; the list is per-import
input, not persisted state.

A small reviewed table in `src/approved_drops.rs` also interrupts exact
buyer-visible spellings whose owner approved removal because no compliant
free exact native lane exists. WO-189 covers the active `kimi-k2.6` public
spelling set and the two equivalent DDGW `gpt-5.4-mini` spellings. Under the
user's free-lanes-only constraint, WO-188 parks exact `gpt-5.6-luna` plus
`duckduckgo-web/ddgw/gpt-5.6-luna`: no adoptable free exact native lane exists
under current evidence, and the billed OmniRoute-only DDGW spelling is not
emitted. CleanAPIs is parked/rejected under current public evidence rather
than treated as a conditional candidate.
The correction does not reintroduce bare `gpt-5.4-mini`, does not alias
`gpt-5.6-luna` to `gpt-6-luna`, and does not affect neighboring Kimi,
DeepSeek or GPT spellings. These rows behave like exact
exclusions on every import, join the catch-all exclusion while that
transition catch-all exists, and are reported in warnings plus canonical-map
`drop_decisions` with non-secret approval provenance. The same exact rows are
removed from portable restricted-key `allowed_models` lists before emit; if
nothing remains allowed, that key stays skipped before a secret file is
written. Keep the table as the current-importer source until the
WO-175 fallback-policy schema accepts explicit `drop` spelling decisions;
migrate the rows there rather than maintaining two decision sources.

Separately, upstream models that cannot serve chat-class endpoints — the
reviewed non-chat table in `src/policy.rs` (`mistral-embed`,
`codestral-embed`, `span-01-lite`) — are classified out of every combo leg at
emit with a warning, and a combo left with no deployments is skipped as
usual. Matching is on the emitted id's leaf segment after stripping a
`:variant` suffix, so gateway-routed ids like
`openrouter/respan/span-01-lite[:free]` drop with `span-01-lite` while
unrelated routed models are untouched.

`--listen HOST:PORT` sets the emitted `[server].listen` (default
`127.0.0.1:8080`). Scheduled re-imports pass the deployed slot's address:
`llmux2-deploy` refuses a regenerated config whose listen differs from the
installed one. `deploy/prune.sh` reads it from `active.json`.

`--overlay PATH` merges a site TOML file into the emitted config before
validation: `[server]`/`[routing]` keys merge field-wise, and extra
`[[credentials]]`/`[[models]]` append — the local settings the export does
not carry. Scheduled re-imports must pass the site's overlay (an empty file
is a valid no-op) or the regenerated config drops them. A `[server].listen`
in the overlay must match `--listen` exactly — the prune reads the deployed
address from `active.json`, so a conflicting overlay listen aborts the
import rather than silently changing the port. `--exclude-models` applies
after the merge, so dead overlay models are dropped with the rest.
An import therefore never advertises an embedding or typed-endpoint model as
a chat route.

`--trusted-config PATH` gives the importer the running slot's validated
config. A combo can still exist in the export but collapse to no deployments
when its imported connections are parked or billed-only; the importer then
omits the model shell before site-supplied free legs can attach. If the new
export plus overlay lose a model that the trusted config serves through an
unexpired, non-fallback `billing = "free"` same-version deployment, the
importer reconstructs the model shell and aliases, then attaches that
deployment with the credential and shared-quota rows it needs. Only secret references are copied. Cross-version
routes, Antigravity, direct Anthropic-provider routes, config-disabled or
expired paths, user-approved interruptions, and `--exclude-models` names are
not restored. Direct Anthropic detection parses the URL host and compares the
exact canonical host case-insensitively, treating a trailing root dot as the
same host without blocking unrelated lookalike suffixes. Existing credentials
must keep the same authentication identity
unless explicitly disabled. For ACP agents that identity includes `command`,
`args`, `env`, `cwd`, `home`, and `auth_method`, because the home directory
locates the child CLI's config/credentials and the other fields can change
what authenticates or how. Runtime-equivalent spellings of defaults count as
unchanged: omitted empty `args`/`env` equal explicit empty collections, and an
omitted `cwd` uses `home`. Disable-only overlay rows are completed only
with fields structurally required for the credential kind, without copying
optional policy, allowlist, quota, or agent-environment fields and without
clearing that stop. Explicitly stopped trusted deployments are not
reinserted or header-reconciled: the regenerated route state, including an
intentionally changed or removed header, stays authoritative. Dead aliases do
not count as same-version evidence. Trusted model `allowed_keys` restrictions
are preserved whenever the regenerated model exists, even when the trusted
free route remains stopped; restored free routes are placed ahead of billed routes without
erasing priority ties, and literal deployment headers fail closed only when
they would actually be copied as possible secrets. Agent credentials with
literal environment values fail closed rather than copying them. A
conflicting or otherwise unsafe loss aborts before the output is written;
`deploy/prune.sh` passes the recorded active slot config and never mutates the
running config itself.

### Marking custom providers free

Custom provider legs emit `billing = "billed"` by default — a deployment
counts as free only when the config metadata says so. To mark a custom
provider free, pass `--free-providers PATH` naming a JSON array of
`{"provider": ..., "evidence": ...}` objects: `provider` matches the
provider-node id or the connection's base-url host, and `evidence` must be a
nonempty record of how the operator confirmed the provider is free (a plan
or pricing page, or the account usage API). An entry missing either field
aborts the import. Unlisted custom legs stay billed, so the sweep never
spends on an unconfirmed credential.

The same file can record a free plan on a builtin commercial provider. A free
tier is account state, so the entry sets `"kind": "connection"` and its
`provider` is the export connection id of that key (for example a Gemini API
key on the free tier); provider ids and hosts never vouch for a builtin key,
because one provider can mix free and paid keys. Add `"model"` to scope the
entry to the upstream model ids the free tier serves; other models on the
same key stay billed. Workers AI legs bill unless an entry sets
`"kind": "workers-account"` and its `provider` is the 32-hex Cloudflare
account id in the Workers endpoint — evidence that the account is on Workers
Free, which stops at the daily allocation instead of billing overage.

Each `kind` is its own namespace: an entry without `kind` (or with
`"kind": "provider"`) only matches a custom provider-node id or host, a
`connection` entry only a builtin key, and a `workers-account` entry only a
Workers endpoint, even when the strings are equal. An unknown `kind` or a
malformed account id aborts the import.

```json
[
  {"provider": "node-abc", "evidence": "pricing page shows $0"},
  {"provider": "<export connection id>", "kind": "connection",
   "model": "gemini-3.1-flash-lite", "evidence": "AI Studio: Free tier, no billing"},
  {"provider": "<32-hex account id>", "kind": "workers-account",
   "evidence": "dashboard: Workers Free plan"}
]
```
