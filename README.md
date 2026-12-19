# llmux2

Rust gateway exposing multiple API-key upstreams under one OpenAI-compatible model name. Both `POST /v1/chat/completions` and `POST /v1/responses` support JSON and SSE.

## Run

See [official free API providers](docs/free-providers.md) for importer-gap
replacements, verified free-offer evidence, compatibility caveats, and configs.

1. Copy `examples/llmux.example.toml` to `llmux.toml` and set the upstream base URLs and model IDs. Base URLs include the provider's API prefix, such as `/v1`; the adapter appends `/chat/completions` (or `/responses` for `openai_responses`).
2. Set the secrets named by the config in your environment (or use `file:/path/to/secret` references). The gateway rejects inline keys. Use a separate key for gateway clients.
3. Start the server with `cargo run --locked -- llmux.toml`. It listens on loopback by default; if exposing it remotely, use a TLS reverse proxy.

```sh
curl -sS http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $LLMUX_CLIENT_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"llama-70b","messages":[{"role":"user","content":"Hello"}]}'
```

For Chat Completions on OpenAI-compatible upstreams, the gateway rewrites only the top-level request model. Other request fields and successful response payloads pass through.

Use authenticated `GET /v1/models` to list configured model names and aliases, not upstream deployment names or the full CheaperInference catalog. An optional catch-all accepts additional IDs but is not listed. A `devin_acp` name is omitted only after `devin models` has loaded and every deployment of that name is `devin_acp` with an upstream id missing from that catalog. The refresh runs at most once a minute, a failure keeps the last successful catalog (or the full configured list if none has loaded), and chat requests do not wait on it. Ids the CLI reports but the config does not name are not added; a new public name still requires import or a config reload.

```sh
curl -sS http://127.0.0.1:8080/v1/responses \
  -H "Authorization: Bearer $LLMUX_CLIENT_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"llama-70b","input":"Hello"}'
```

The Responses route translates requests to Chat Completions on OpenAI-compatible upstreams and converts replies back. It accepts reasoning effort as either `reasoning.effort` or `reasoning_effort`; when both are non-null, `reasoning_effort` takes precedence. Stateful Responses conversations and built-in non-function tools are unsupported. For SSE on either route, add `"stream":true` and use `curl -N`.

llmux2 accepts and discards the CheaperInference routing fields `min_discount_percent`, `zdr`, and `ranking`. These fields do not impose a price ceiling, guarantee zero data retention, or change how llmux2 ranks deployments. Enforce any retention requirements in your provider configuration.

Credentials use `provider = "openai"` or `"openai_compat"` for OpenAI-compatible upstreams, or `provider = "anthropic"` for the Anthropic Messages API. Anthropic deployments use a base URL such as `https://api.anthropic.com/v1` (the adapter appends `/messages`) and send the key as `x-api-key`. The gateway converts chat requests, JSON responses and SSE chunks between the OpenAI Chat and Anthropic formats, so a model can mix both kinds of deployments and fail over between them.

A credential whose account or plan covers only some upstream models may set
`allowed_upstream_models = ["exact-upstream-id"]`. Every entry must be a
nonempty, unique exact id; `*` is not allowed. Configuration load then rejects
any deployment on that credential whose `upstream_model` is outside the list,
so a plan boundary is enforced before traffic rather than learned from upstream
errors. A catch-all deployment cannot use such a credential because its upstream
id is not statically exact.

Use `POST /v1/messages` for Anthropic Messages JSON and SSE on Anthropic deployments. Authenticate with a gateway client key in `x-api-key` or `Authorization: Bearer`.

Deployments may set `headers = { "X-Custom" = "literal value", "X-Secret" = "file:/private/header" }`.
Values can be literal or `env:`/`file:` references resolved at configuration load
time (terminal CR/LF from reference files is trimmed). Use references for secrets.
Headers apply on every upstream attempt, are marked sensitive, and are not logged.
Invalid names/values, duplicate case-insensitive names, hop-by-hop/framing headers
(`Host`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Keep-Alive`, `TE`,
`Trailer`, `Upgrade`, `Proxy-Connection`, `HTTP2-Settings`), and proxy authentication headers are rejected.
`Authorization` and the adapter credential header (`x-api-key` for Anthropic)
cannot be overridden on credentialed deployments. Explicit `auth = "none"`
deployments may supply their own Authorization instead. Existing configs are
unchanged; remove `headers` to roll back custom headers.

Chat requests converted to Anthropic return one choice even when `n` asks for more. For converted Anthropic Chat streams, set `stream_options.include_usage` to `true` for a separate usage chunk just before `[DONE]`, or `false` to omit usage. Without this option, usage remains on the finish chunk. Reported cache reads appear in `usage.prompt_tokens_details.cached_tokens` and cache writes in `usage.cache_creation_input_tokens`.

## Health, shutdown and deployment

`GET /healthz` is unauthenticated and returns `200 ok`; it is excluded from
dashboard statistics. On SIGTERM or SIGINT, the server marks itself draining
and returns 503 only for health probes. For `server.drain_grace_ms` (default
2000, valid range 0–10000 ms), it keeps accepting connections and serving
real requests, adding `Connection: close` to HTTP/1 responses so keep-alive
clients reconnect to the new slot. Zero disables this lame-duck interval.
The 10-second cap stays below the unit's 30-second watchdog: a healthy new
slot's shared-port probe can temporarily reach the draining old slot's 503.
After that interval, it closes the listener and lets in-flight requests and
SSE streams finish. The subsequent drain is bounded by
`server.shutdown_timeout_ms` (default 60000, valid range 1–86400000 ms). It exits
successfully when that timeout expires even if work remains; those unfinished
connections are closed.
Clients should allow streams to finish within that budget.

`llmux-server --check CONFIG` loads and validates configuration without binding
or contacting upstreams, prints the configured listen address, and exits 0
(invalid config: exit 1). Existing configs need no changes. Older binaries do
not recognize `shutdown_timeout_ms` or `drain_grace_ms`; remove unsupported fields
when rolling back to an older version.

Unix listeners use SO_REUSEADDR and SO_REUSEPORT for overlapping slot handoffs.
Under systemd, NOTIFY_SOCKET receives READY=1 after application/listener setup
and STOPPING=1 at drain start. WATCHDOG_USEC enables a periodic TCP HTTP health
probe; only a successful HTTP 200 sends WATCHDOG=1. See the
[user-systemd deployment guide](deploy/README.md) for install, recovery,
migration and rollback instructions, including the host's TCP queue migration
sysctl.

Deployment uses standalone `llmux2-deploy`, `llmux2-guard` and `llmux2-alert`
binaries from the
non-default `llmux2-ops` workspace package. Build them with
`cargo build --locked --release -p llmux-server -p llmux2-ops`; production hosts
need neither Python nor Cargo. Installed binary paths and systemd units are
unchanged; see the guide above for installation commands. `llmux2-alert`
evaluates `alerts.toml` thresholds (failure ratio over new attempts, cooldown
and disabled counts, health) against the running gateway and exits nonzero
with `ALERT` lines for a timer to surface.

## Live dashboard

Add `dashboard_key = "env:LLMUX_DASHBOARD_KEY"` to `[server]`, set that
environment variable to a strong key distinct from the gateway client keys,
and restart llmux2. Open `http://127.0.0.1:8080/dashboard` (or the configured
gateway address) and enter the dashboard key. Use TLS when accessing it
remotely. The page keeps the key in memory until you lock or close it.
The dashboard UI is in Korean. It defaults to a light theme and remembers
the theme you choose in this browser; the dashboard key is never stored.

The dashboard shows response rate, status counts, mean time to response
(first upstream event for streams), and routed requests, failed attempts,
stream errors and cooldowns per deployment. In-flight counts are shown
where a concurrency limit is configured. A 429 that successfully fails
over appears as a failed attempt, not a gateway 429. Gateway counts cover
authorized requests to the chat and Responses endpoints. They count
responses when ready, not when downstream transfer finishes.

Mark a deployment with optional `fallback = true` (default false) to report
cutover traffic; this flag never changes routing. Catch-all deployments are
always fallback, even if explicitly set false. The OmniRoute importer marks
its generated fallback legs automatically.

`/dashboard/stats` adds a boolean `fallback` per deployment and a top-level
`fallback` summary (`routed`, `total_routed`, and `share`, a fraction from 0 to 1).
It uses the existing `routed` counter: an upstream response was obtained, or
the first stream event was ready. Failed attempts are excluded; later stream
errors do not undo a routed request. Empty traffic has share zero.
The UI shows this share and the ten most-used retained catch-all model IDs.
`catch_all.models` retains the first 256 distinct requested IDs up to 256 UTF-8
bytes each; additional or longer IDs count in `catch_all.other`. Counts are
case-sensitive and contain model IDs only, never prompts or authentication
headers. Model IDs themselves are user-supplied; do not embed secrets in them.
All counters reset on restart. Remove explicit flags to roll back reporting
labels; catch-all traffic remains classified as fallback.

Metrics stay in memory on each instance and reset on restart. The chart
starts collecting when opened; it polls every two seconds. The dashboard
does not collect prompts, responses, upstream URLs or credential values
in its stats. Omit `dashboard_key` to disable the routes and collection.

## Operating the gateway: API, CLI and MCP

With `dashboard_key` set, the same key also unlocks an HTTP admin API under
`/admin`: `GET /admin/status`, `GET /admin/deployments`, `GET /admin/models`,
`GET /admin/credentials`, `POST /admin/credentials/{id}/disabled`
(`{"disabled": true}` stops routing through every deployment that draws on
the credential; `false` resumes; a credential may instead set
`disabled = true` in config so the state survives restarts, reported as
`disabled_in_config` on `GET /admin/credentials`; each deployment in
`GET /admin/deployments` also reports its credential id,
`credential_disabled_in_config`, and whether the admin API re-enabled that
credential since load as `credential_admin_enabled`), and `POST /admin/reload`,
which re-reads the config file and atomically swaps routing. A rejected reload keeps the
running configuration; changes to `server.listen`, `server.shutdown_timeout`
and `server.drain_grace` only apply on restart and are reported in the
response's `warnings`. Rotating or removing `dashboard_key` revokes the old
key immediately. No response ever contains secret material.

The `llmux` CLI is a thin client of that API — one subcommand per endpoint:

```sh
export LLMUX_ADMIN_URL=http://127.0.0.1:8080
export LLMUX_ADMIN_KEY=...   # the dashboard key
llmux status                 # uptime, version, response counters
llmux deployments            # deployments with live routing stats
llmux models                 # canonical models and their deployment order
llmux credentials            # kind, provider, disabled flag, quota
llmux disable spare-key      # stop routing through a credential
llmux enable spare-key       # resume it
llmux reload                 # hot-reload the config file
```

`llmux export-upstream-quota --config llmux.toml` is the one offline command: it
reads the config, the request log, and optionally a saved `llmux deployments`
snapshot (`--runtime-deployments`, `--snapshot-at`), and prints a
credential-free JSON inventory of upstream supply and quota without contacting
the gateway. The contract is `openspec/specs/upstream-export/spec.md`.

`llmux-mcp` serves the same operations over stdio as MCP tools
(`llmux_status`, `llmux_deployments`, `llmux_credentials`, `llmux_models`,
`llmux_set_disabled`, `llmux_reload`) for agents and editors, reading the
same two environment variables:

```json
{ "command": "llmux-mcp",
  "env": { "LLMUX_ADMIN_URL": "http://127.0.0.1:8080",
           "LLMUX_ADMIN_KEY": "..." } }
```

## Routing

Lower numeric priority wins, with round-robin ordering among equal priorities. On an upstream HTTP 429, the gateway tries the next deployment and skips the limited deployment until its `Retry-After` (seconds or HTTP date) expires. Missing values use the configured default, doubled for each consecutive 429 from that deployment until it serves a request again, and waits are capped by `cooldown.max_ms`. A provider's explicit quota reset is authoritative instead: a reported daily or monthly reset is honored up to `cooldown.quota_max_ms` (default 32 days, and at least `max_ms`), so a real reset horizon is not silently shortened to the backoff cap. A 429 or quota error that arrives after a stream has started cannot be retried, but it still cools the deployment down for later requests. A response whose rate-limit headers report zero remaining requests or tokens also skips that deployment until the reported reset. After a 429 or quota cooldown ends, the deployment takes one request at a time until one succeeds, and other requests fall back meanwhile, so a still-limited provider is not hit by every queued request at once. A quota-exhausted error (402, insufficient credits, daily allocation used up) cools every deployment on the same credential, since credits and daily allowances belong to the key, not the model; the stats mark such a cooldown `credential`-scoped. A provider that reports a plan without an API allowance (for example "no API allowance") does not cool the deployment or disable the credential at all: that deployment alone is parked until the next config reload, because retrying it can never succeed while siblings on the same credential keep serving. If none can serve the request, the gateway returns 429 with the earliest known retry delay. Optional local per-deployment request (`quota.rpm`, `quota.rpd`), estimated-token (`quota.tpm`, `quota.tpd`) and concurrency limits also skip deployments without contacting them. Deployments under different models that share the same provider, credential, base URL, upstream model and quota share one cooldown and one set of local limits, so a 429 on one model's route is not immediately retried through another model.

For time-limited offers (a provider's temporary free promotion), set `expires_at` on the deployment as an RFC 3339 timestamp, e.g. `expires_at = 2026-11-22T00:00:00Z`. Once the time passes the deployment is permanently ineligible — skipped like a disabled one, without consuming an attempt or counting a failure — until the config changes. `/admin/deployments` reports `expires_at` and `expired` per deployment so an external tracker can watch promotions and edit the config (then `POST /admin/reload`) instead of the gateway needing a catalog feed. See the "Temporary free offers" section of `docs/free-providers.md`.

Each deployment may set `max_context` (prompt plus completion tokens), defaulting to the model's `capabilities.max_context`. Before routing, the gateway estimates prompt tokens (about 4 bytes of prompt text per token, ignoring base64 `data:` URLs) plus the requested output limit (`max_output_tokens` for Responses, `max_completion_tokens` else `max_tokens` for Chat), and skips deployments of that model that it would not fit. It never falls back to a different model: if no deployment fits, it returns 400 `context_length_exceeded`, naming the limit, without contacting upstream.

Rejecting is the default. To trim instead, set `context_overflow = "middle-out"` on a model, or send `x-llmux-context-overflow: middle-out` (or `reject`) per request. The gateway then drops messages (Responses `input` items) from the middle of the conversation until the request fits the largest window. It keeps system and developer messages and the latest message, and drops tool results together with the call before them. The response carries `x-llmux-dropped-messages: <n>`, so a trim is never silent. If dropping every middle message still doesn't fit, the request gets the same 400.

`x-llmux-deployment` and `x-llmux-attempts` identify the winning deployment and number of HTTP attempts (not skipped deployments). Set `server.expose_routing_headers = false` to hide them. A stream commits on the first SSE event that carries content, a tool call, a finish reason, or usage, or on `[DONE]`. OpenAI-compat keepalive chunks (`choices: []` with none of those) do not commit and are dropped until then; after commit they are forwarded. An error frame before commit is classified like a non-stream embedded error and can fail over. After commit, failures end the stream with an error payload rather than replaying the request.

### Request body size

`server.max_request_bytes` caps each inbound chat completions, Messages, or
Responses request body. It is a positive byte count and defaults to 33554432
(32 MiB). A larger body returns 413 `invalid_request_error` before body
validation, routing, or any upstream call; a body exactly at the limit is accepted. Zero
or a negative value is a config error.

Large bodies do not stay in memory while they wait for retries.
`server.request_body_memory_bytes` (default 1048576, 1 MiB) is the per-request
ingress buffering threshold. Once another chunk would cross it, the body is
written incrementally to `server.request_body_spool_dir` (default
`/var/tmp/llmux2-request-bodies` on Unix). Completed spools are immutable,
mode 0600 on Unix, and atomically renamed; failover re-reads a fresh copy for
the next candidate and drops that copy when the candidate is done.
`server.request_body_spool_budget_bytes` (default 536870912, 512 MiB) is the
total in-flight disk reservation. Reservations are made before writes, so a
full budget returns a generic 503 before any upstream call and leaves no
partial spool. Files are removed on success, error, and cancellation. On Linux
and macOS, startup sweeps llmux orphans without unlinking locked files
owned by an overlapping zero-downtime process. Other platforms do not provide
that overlap-safety guarantee.

The disk budget must fit comfortably within free space on the host; on small
OCI shapes keep it on a disk-backed filesystem, not tmpfs, with the directory
writable only by the gateway service user. Admission parsing, per-candidate
materialization, and provider conversion may still hold full transient copies
of one body, so spooling bounds ingress buffering and retry accumulation; it
does not make peak memory independent of body size. The conservative 32 MiB
default reflects that honest peak-memory model: operators that raise
`max_request_bytes` must budget several transient copies per concurrent large
request in addition to the spool disk budget. Spooling is request-side only
and does not interact with streaming responses. Older binaries reject these
settings; remove them before rolling back.

### End-user attribution

Off unless `[server] end_user_header` is set. When the inbound request carries that header, the gateway hashes it and sends the hash as Anthropic `metadata.user_id` and, on `openai` / `openai_compat` deployments, as the Chat Completions `user` field. A client-supplied value is overridden. The raw header is not logged, not copied upstream, and not returned. The response header `x-llmux-end-user` is the hash only, including on gateway errors after the hash is computed, whether or not routing headers are exposed.

The hash is lowercase hex SHA-256 of the UTF-8 salt bytes immediately followed by the UTF-8 identifier, with no separator. `end_user_salt` is required when the header is set and must be a nonempty `env:` or `file:` secret (a literal or an empty resolved value is rejected). An empty or whitespace-only header falls through. If the header is absent and `end_user_from_body` is true (the default when the header is set), the OpenAI top-level `user` string is hashed the same way. Set `end_user_from_body = false` to ignore the body field. Deployments that reject `user` keep doing so: `strip_request_fields = ["user"]` still drops the field after the hash is applied. Providers that cannot strip unknown fields (`xai`, `openai_responses`, and the rest) do not receive a `user` field. With no hash, Anthropic still copies a client `user` into `metadata.user_id` as before.

`end_user_header` must be a valid HTTP header name and cannot be `Authorization`, `Cookie`, `x-api-key`, or a hop-by-hop header. Remove `end_user_header` to roll back; older binaries reject the new keys, so remove them before rolling back.

### Remote images

`remote_images` is `allow` (default) or `reject`. `reject` answers 400 `{"error":{"message":"remote image URLs are not accepted; send a data: URL",...}}` before any upstream call when a chat, Messages, or Responses body contains an `http`/`https` `image_url` (object or string) or an Anthropic image source URL. Optional `max_image_bytes` rejects a `data:` image, or a native Anthropic base64 image, whose decoded payload exceeds the limit with 413. A non-positive limit is a config error. Unset means no size cap. Both checks run in one place on the inbound body, not in each adapter.

Before a response is committed, the gateway can fail over on upstream server, connection, and timeout errors within its attempt and time limits. Rate-limit and quota-exhaustion failover are controlled by `routing.fallback_on` and enabled by default. The server uses bounded JSON bodies and SSE events; request timeouts cover upstream setup/first event, then apply as an idle timeout between events. Local request and token quotas use per-deployment sliding windows (one minute for `rpm`/`tpm`, one day for `rpd`/`tpd`) only when configured. Token quotas count the same prompt-plus-output estimate used for context fitting; for OpenAI chat the input part is floored at 5 estimated tokens, the shared minimal chat admission cost. A single request larger than a token quota is still admitted when that window is empty. A credential may also set `quota` (`rpm`, `rpd`, `tpm`, `tpd`, `concurrent`) for providers that limit per key or project across models; those windows are shared by every deployment that uses the credential, and `concurrent` gives them one shared in-flight cap, so several deployments on one account cannot exceed the account's concurrency limit (overflow falls back to the next leg). Where an owned subscription's guard also caps the credential, the tighter of the two applies.

### Strict OpenAI-compatible upstreams

Some deployments reject optional Chat Completions fields. Set
`strip_request_fields` on the affected `openai` or `openai_compat` deployment,
listing only the fields that upstream rejects. For example, on the strict
DeepSeek route:

```toml
strip_request_fields = ["seed", "user", "safety_identifier", "reasoning.effort", "logprobs", "top_logprobs"]
```

The gateway omits these fields from the upstream request in both JSON and SSE
mode; it does not emulate their behavior. `reasoning.effort` removes only that
member and drops the enclosing `reasoning` object if it becomes empty. It does
not remove the separate top-level `reasoning_effort`. Other deployments are
unchanged. Remove the setting to restore passthrough.

### Anthropic models that reject sampling parameters

Claude 5 models, Fable 5 and Opus 4.8 answer 400 `` `temperature` is deprecated
for this model`` unless the value is the default. Set
`strip_request_fields = ["temperature", "top_p"]` (`top_k` is also accepted) on
the `anthropic` deployment to omit them from both `/v1/chat/completions` and
`/v1/messages` requests; `llmux-import` does this for those models. Without the
setting the gateway also heals itself: on that exact 400 it drops the named
field and resends once to the same deployment (logging the field), so the served
model never changes.

### Catch-all route for cutover

Add one `[[models]]` entry named `"*"` to forward otherwise unknown IDs, for
example to a local OmniRoute instance:

```toml
[[models]]
name = "*"
exclude = ["codex/*", "cx/*", "some-exact-id"]

[[models.deployments]]
id = "omniroute"
auth = "none"
provider = "openai_compat"
base_url = "http://127.0.0.1:20128/v1"
upstream_model = "*"
```

The catch-all must have no aliases or `allowed_keys`, and all its deployments
must use `upstream_model = "*"` to pass through the requested ID unchanged.
Other models cannot use this upstream model value. `exclude` is valid only on
the catch-all; entries are nonempty exact IDs or prefixes with one trailing `*`,
matched ASCII case-insensitively. Excluded unknown IDs and the literal model
`"*"` retain the existing unknown-model error. Known names and aliases always
use their own route, including their key restrictions; exhaustion never spills
them into the catch-all. Existing routing limits and retry rules still apply.
No migration is needed for existing configs; remove the catch-all entry to
roll back unknown-ID forwarding (older binaries do not support `exclude`).

### Per-key model policy

`allowed_keys` restricts a model to certain keys; `[[server.key_policies]]` is
the reverse direction: it restricts which model names one gateway client key may
request. List a `client_keys` secret reference plus glob lists `models` and
`blocked`:

```toml
[server]
client_keys = ["file:secrets/personal.key", "file:secrets/ci.key"]

[[server.key_policies]]
key = "file:secrets/ci.key"
models = ["claude-*", "gpt-*", "morph-ultra"]
blocked = ["zc/*", "dva/*"]
```

A key without an entry is unrestricted. A listed key may request only names
matching at least one `models` glob and no `blocked` glob; a violation returns
403 `model_not_allowed` before any upstream call, on every inbound format. The
requested `model` string is checked before alias, canonical, or catch-all
resolution. `*` matches any substring including `/`, `?` matches exactly one
character (Unicode scalar), and matching is case-sensitive. Omit `models` (or leave it empty) for
allow-all-minus-`blocked`; an entry with neither is a config error, as is a
`key` that does not resolve to a `client_keys` value or a repeated key.
`GET /v1/models` shows a restricted key only the names its policy allows; the
`*` catch-all is never listed for any key. Older binaries reject
`key_policies`; remove it when rolling back.

`traffic_class = "ci_buyer_shaped" | "synthetic_probe" | "internal" | "unknown"`
assigns server-side accounting identity for requests authenticated by that key.
It is written to the request log as `traffic_class`; callers cannot forge it
with headers or body fields. A traffic-class-only entry is valid and does not
change routing or model access. Unclassified authenticated keys are logged as
`unknown`.

`free_only = true` makes a key free-only: every request behaves as if it sent
`x-llmux-free-only: true` unless the key has a billed exception for that model.
`GET /v1/models` advertises only models with at least one usable free leg — a
non-fallback deployment marked `billing = "free"` that could admit a minimal
OpenAI chat request at that instant. Besides credential state, expiry,
parking, stale live-catalog ids, context fit, and format support, this
includes cooldown, local quota, and concurrency state. "Free" means zero
per-request cost, so subscription- or plan-covered legs count too; a model
drops from the list while its last free leg cannot currently admit, and returns when that state
clears. The list is an admission snapshot, not a guarantee that a larger
request or one needing unsupported conversion features will fit. A
`free_only`-only entry needs no `models` or `blocked` lists.

Set `billed_allow = ["model-id", "another-id"]` in a free-only key's
`[[server.key_policies]]` entry to advertise a configured name with billed legs
and allow those legs to serve it. Entries are exact, case-sensitive requested
IDs, not globs; aliases must be listed separately. Unknown IDs do not open the
catch-all, and the usual `models`, `blocked`, and global deny rules still apply.
All other names keep the key's free-only behavior. An explicit
`x-llmux-free-only: true` disables billed exceptions for that request. Remove
`billed_allow` before rolling back to a binary that does not accept it.

A subscription the operator owns but whose quota is scarce or personal can be
marked `billing = "owned_subscription"` instead of `free`. Probes, sweeps, and
plain free-only keys skip it like a billed leg. A free-only key opts in with
`owned_subscription = true` (rejected without `free_only = true`); a request
that sends `x-llmux-free-only: true` still skips owned legs, even on that key.
On `openai_compat` owned legs the client spend knobs (`models`, `plugins`,
`provider`, `service_tier`, `web_search_options`) are dropped as on free legs.
Every such
leg's credential needs an account guard, which binds all of that credential's
legs:

```toml
[[subscription_guards]]
credential = "my-subscription"
concurrent = 1   # in flight across every model on the account
rpm = 3
rph = 40
rpd = 200
```

A 429 from an owned leg, including one inside a stream that already started,
parks every leg on the account until `Retry-After`, or for the strike backoff
(from `cooldown.default_ms`) when the provider sends none.

Some answers speak about the account rather than the request. A 403, a failed
token refresh, or an error body that mentions a deactivated, suspended or
banned account, the terms of service, a violation, or suspicious activity
disables the credential at once. Only the upstream's own words count: the
error(s), message, detail, code and type fields, minus quoted text, so a rejected
parameter or value that the upstream quotes back (`'banned_tools'`) cannot
close the account. With `trip_file` set, the gateway records
the trip there and the credential starts disabled on every load until an
operator removes the file. `trip_429s` (default 3) rate limits within a day
park the whole account for a day instead; that park lifts on its own. Both
write one `llmux: owned subscription …` line to stderr for alerting. While the
trip file exists, the admin API refuses to re-enable the credential (409) and
startup does not contact its token endpoint. To reopen a tripped account,
remove the file and then reload or restart. Without `trip_file` the trip
lasts only until the next reload or restart, and the 409 says so.

```toml
[[subscription_guards]]
credential = "my-subscription"
concurrent = 1
rpm = 3
rph = 30
rpd = 150
trip_429s = 3
trip_file = "/var/lib/llmux/my-subscription.tripped"
```

## Credentials

OpenAI-compatible deployments can explicitly opt into anonymous access with
`auth = "none"` and `provider = "openai_compat"`, omitting `credential`. They
send no upstream Authorization header. Omitting a credential without this opt-in,
or combining it with `auth = "none"`, is a configuration error. Keyed deployments
keep their existing `credential = "id"` spelling. A model can mix both forms,
with independent deployment limits and cooldowns; see the
[mixed Kilo example](docs/free-providers.md#kilo-gateway-mixed-anonymous-and-keyed).
Use anonymous access only when the upstream officially documents it. Multiple
anonymous deployments do not multiply a provider's per-IP quota.

Credentials support `kind = "api_key"` (with a `key` secret reference) and
`kind = "oauth"` (OAuth 2.0 refresh-token grant). Deployments select either by
credential `id`. Both use `provider = "openai"` or `"openai_compat"` in the server.

```toml
[[credentials]]
id = "oauth-account"
kind = "oauth"
provider = "openai_compat"
token_url = "https://auth.example.com/oauth/token"
client_id = "gateway-client"
refresh_token = "env:UPSTREAM_REFRESH_TOKEN"
client_secret = "env:UPSTREAM_CLIENT_SECRET" # optional for public clients
scopes = ["inference"] # optional
resource = "https://api.openai.com/v1" # optional; omit scopes for Sign in with ChatGPT
refresh_skew_ms = 60000 # optional; default 60 seconds, zero allowed
request_timeout_ms = 30000 # optional; default 30 seconds
```

`token_url`, `client_id`, and `refresh_token` are required and nonempty. Secrets
must be `env:` or `file:` references, never inline values. Token endpoints require
HTTPS (HTTP is allowed only on loopback), with no userinfo, query or fragment.
Timeouts are 1–86400000 ms; refresh skew is 0–86400000 ms. OAuth startup fetches
the initial access token and fails if that request fails. Access tokens are cached
and refreshed in the background. For `refresh_token = "file:/path/to/token"`, the
gateway checks the file for changes before refreshing and atomically writes
rotations back (mode 0600 on Unix). Gateways that share the file coordinate
through its adjacent `.lock` file. Keep the directory writable by both slots;
if the gateway cannot lock or write there, cross-slot coordination is not
guaranteed. A failed write retains the token in memory but may require
reauthorization after restart. `env:` references are memory-only. Optional
`resource` must be an absolute HTTPS URL without credentials or fragment. For Sign in
with ChatGPT, use `https://auth.openai.com/api/accounts/oauth/token` as `token_url`,
the issued client ID, `resource = "https://api.openai.com/v1"`, and omit `scopes`.
A refreshable authentication error can trigger one on-demand refresh and retry for the attempted deployment, still subject to request and admission limits. If refresh fails or authentication is rejected again, the gateway disables that credential for routing and can try another eligible deployment.

## Import from OmniRoute

Import an OmniRoute JSON export or SQLite table dump into a new configuration:

```sh
cargo run -p llmux-import -- \
  --input /private/omniroute-export.json \
  --output /private/llmux.toml \
  --secrets-dir /private/llmux-secrets
```

For a staged cutover, optionally add both flags:

```sh
  --omniroute-fallback http://127.0.0.1:20128/v1 \
  --omniroute-key file:/private/omniroute-client.key
```

The key must be an `env:VARIABLE` or `file:/path` reference, never a literal.
The importer writes only that reference, not its value, to the TOML. Referenced
secrets must be available during import because the generated config is checked
with the gateway's config parser. URLs must use HTTPS, or HTTP on loopback, with
no credentials, query, or fragment. Existing output and secret files are never
overwritten.

Each non-Codex, unrestricted imported model gets an OmniRoute deployment after
all its native deployments, forwarding its llmux model name as the OmniRoute ID.
The catch-all forwards otherwise unknown IDs unchanged. Its exclusions cover
Codex provider IDs and node prefixes, Codex-reaching combos and alias chains,
enabled mapping patterns, and names/aliases of models with `allowed_keys`.
Codex-reaching models and models with `allowed_keys` get no fallback leg.
Exclusions are conservative: even a lower-precedence mapping that can reach
Codex is excluded. If such a pattern cannot be represented as an exact ID or a
prefix with one trailing `*` (for example, `owner-?` or `owner-*-suffix`), import
fails rather than opening a routing gap. Review the emitted `exclude` list
before cutover. Omitting both flags preserves the existing import output;
remove the generated fallback credential, deployments, and catch-all to roll
back to native-only routing.

## Codex / Sign in with ChatGPT

`provider = "openai_responses"` calls the public Responses endpoint with an OAuth
bearer, never a ChatGPT backend endpoint. Use it **only for the owner's own account
and requests**, not to share or resell ChatGPT plan capacity to gateway users.
OpenAI describes this flow for [open-source and locally hosted apps](https://developers.openai.com/siwc/token-sharing-open-source);
review the [preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations).
The gateway's owner-only restriction is an additional project policy.

Use the credential block printed by `llmux-login`, then add a dedicated model and
its owner-key restriction as below. Replace the issued client ID and absolute
refresh-token path with the values from your login. The default upstream base URL
is `https://api.openai.com/v1`; choose an upstream model available to your account.
Do not run login concurrently with a gateway using the same rotating token file.

```toml
[server]
client_keys = ["env:LLMUX_OWNER_KEY", "env:LLMUX_OTHER_KEY"]

[[credentials]]
id = "codex"
kind = "oauth"
provider = "openai_responses"
token_url = "https://auth.openai.com/api/accounts/oauth/token"
client_id = "REPLACE_WITH_ISSUED_CLIENT_ID"
refresh_token = "file:/absolute/path/to/.config/llmux/codex/refresh_token"
resource = "https://api.openai.com/v1"

[[models]]
name = "owner-codex"
allowed_keys = ["env:LLMUX_OWNER_KEY"]

[[models.deployments]]
id = "owner-codex-primary"
credential = "codex"
upstream_model = "REPLACE_WITH_ACCOUNT_MODEL_SLUG"
# base_url = "https://api.openai.com/v1" # optional for this provider
```

`models.allowed_keys` is a nonempty list of `env:`/`file:` secret references whose
resolved values must already be in `server.client_keys`. It applies to the whole
canonical model, all aliases, and every deployment/fallback candidate. A different
authenticated gateway key gets 403 before routing or contacting an upstream.
Every model containing an OAuth `openai_responses` deployment **must** declare
this restriction, even if that deployment is only a backup. Models without it
remain available to all authenticated keys; routing never falls back across models.
Do not put a Codex credential in a model intended for other users.

Both `/v1/responses` and `/v1/chat/completions` are supported, with JSON or SSE
downstream. Upstream always uses `store: false`, `stream: true`, and an input array;
non-streaming callers receive the final `response.completed` object (or converted
chat completion), including usage. Chat system messages become `instructions`.
Unsupported preview fields (including output-token limits and sampling controls)
are omitted, so they do not constrain upstream generation. Stateful conversation
references, explicit Responses system items, and unsupported hosted tools are
rejected with 400. An incomplete, failed, or interrupted stream is not successful;
after SSE commitment errors terminate the stream without replaying the request.
Anthropic Messages requests can also be converted through this adapter, with the same model key restrictions and Codex limitations as Chat Completions.

## xAI OAuth (api.x.ai)

Sign in with xAI uses the public Grok CLI OAuth client (authorization-code
PKCE on `auth.x.ai`) and serves `api.x.ai` through `provider = "openai_compat"`,
the same pattern OmniRoute uses for its `xai-oauth` provider.

Run `cargo run -p llmux-login -- xai --dir ~/.config/llmux/xai` (the directory
is optional). It opens the browser with a private sign-in URL, listens for the
callback on `127.0.0.1:56121/callback` (falling back to a free port), validates
the ES256 ID token against xAI's JWKS, requires the `api:access` scope, and
writes `credentials.json` and `refresh_token` with owner-only permissions. Paste
the printed credential block into `llmux.toml`, then point a deployment at it:

```toml
[[credentials]]
id = "xai"
kind = "oauth"
provider = "openai_compat"
token_url = "https://auth.x.ai/oauth2/token"
client_id = "b1a00492-073a-47ea-816f-4c329264a828" # public Grok CLI client
refresh_token = "file:/absolute/path/to/.config/llmux/xai/refresh_token"

[[models]]
name = "grok-4.7"

[[models.deployments]]
id = "xai-grok-4.7"
credential = "xai"
base_url = "https://api.x.ai/v1"
upstream_model = "grok-4.7"
```

Do not run login concurrently with a gateway using the same rotating token file.
Unlike Codex, an xAI credential needs no `allowed_keys` restriction unless
your own policy wants one.

## Nous Portal (subscription login)

Nous Portal runs on the owner's subscription through the same OAuth device-code
flow Hermes Agent uses, so no API key is created. On a machine with no browser:

```sh
cargo run -p llmux-login -- nous --dir ~/.config/llmux/nous
```

It prints a verification URL and a user code, polls until you approve in any
browser, and writes `~/.config/llmux/nous/state.json` with mode 0600 (directory
0700). The state holds the rotating refresh token and the short-lived access
token, which is the bearer for `https://inference-api.nousresearch.com/v1`.
Treat it as a secret, never commit it, and do not run login while a gateway
uses the same file: Nous refresh tokens are single use.

```toml
[[credentials]]
id = "nous"
kind = "nous_portal"
provider = "openai_compat"
state_file = "/absolute/path/to/.config/llmux/nous/state.json"

[[models]]
name = "nous/tencent/hy4-flash:free"

[[models.deployments]]
id = "nous-hy4-flash-free"
credential = "nous"
base_url = "https://inference-api.nousresearch.com/v1"
upstream_model = "tencent/hy4-flash:free"
```

Startup fails with a message naming `llmux-login nous` when `state_file` is
missing or unreadable. The gateway refreshes ahead of expiry and once on a 401.
Nous models are separate `nous/<portal id>` models and never a leg of another
vendor's combo. To import them, save `GET /v1/models` from the inference API and
run `llmux-import ... --nous-state PATH --nous-models PATH`; free models
(`:free` ids, or zero prompt and completion price) rank ahead of paid ones.

## Development

### Sign in with ChatGPT

Run `cargo run -p llmux-login -- --dir ~/.config/llmux/codex` (the directory is
optional). The command opens the system browser and also prints a private sign-in
URL. Do not share that URL: returning sign-ins include a retained ID-token hint.
The loopback callback uses `127.0.0.1:1455/auth/callback`, falling back to a free port.

After validating the ID token and ChatGPT plan permission, the command atomically
writes owner-only `credentials.json` and `refresh_token` files and prints a TOML
credential snippet. A stable `host_id` survives restarts. Re-running with the same
directory reauthorizes its saved client/account; use a separate directory to add a
different account or workspace. Treat the entire directory as sensitive, never
commit it, and do not run concurrent login/gateway processes for the same session.
The snippet targets `provider = "openai_responses"` and sets
`resource = "https://api.openai.com/v1"`, matching the OAuth configuration schema.
The Responses upstream adapter remains separate work.

See the [engineering standards](AGENTS.md) for test-first development, reliability checks, and PR evidence.

- `llmux-types` defines the shared model, IR, and provider contracts.
- `llmux-config` parses and validates TOML and secret references.
- `llmux-core` selects deployments, enforces limits, and executes attempts.
- `llmux-providers` implements the OpenAI-compatible and Anthropic Messages adapters with static API-key and OAuth refresh-token credential sources, including Responses-to-Chat-Completions conversion.
- `llmux-server` assembles those crates and serves the HTTP API.
- `llmux-testkit` provides loopback HTTP fixtures.

```sh
cargo test --locked --workspace
cargo test --locked -p llmux-server --test chat -- --nocapture
node --test crates/llmux-server/tests/dashboard.cjs
```

In CI, `coverage` runs the Rust unit and integration tests once with coverage
instrumentation, including `llmux2-ops` deployment tests, while `check` runs Rust
doctests, lint, and dashboard tests. Merge-gate tests also run in `coverage`.
The `xtask` workspace member contains CI policy tools
and repository-file checks; its tests run in `coverage`, not again in `check`.
Use `cargo test --locked --workspace` to run all Rust
tests locally without instrumentation.

Run `cargo xtask pr-policy` with `PR_BODY`, `BASE_SHA`, and `HEAD_SHA` to check a
PR description and its test evidence. Run `cargo xtask coverage-ratchet coverage.json`
on an LLVM coverage JSON report to enforce `.github/coverage-floor`; optional
`BASE_SHA` also prevents lowering the committed floor. Both commands exit 0 on
success and 1 on failure. `xtask` is not a default workspace member and depends
only on `serde_json`, not the gateway crates. New tools belong in separate modules
behind subcommands of this one binary. Benchmarks live in the separate,
non-default `llmux-bench` member; `cargo xtask bench` delegates to
`cargo run --release --locked -p llmux-bench --` without adding gateway or
benchmark dependencies to xtask.

Run `cargo xtask merge-gate <n>` from a trusted, up-to-date main checkout for the
read-only autonomous merge preflight. It uses the authenticated `gh api` CLI and
the checked-in ruleset and merge policy; API errors, unknown mergeability,
unfinished latest checks, and missing fresh independent evidence fail closed.
Only a passing gate prints `Merge gate passed for PR #N at <sha>.` and exits 0.
This command does not merge; follow AGENTS.md and pass that exact SHA to the merge
command. Bootstrap changes to the gate require independent review before use.

PR policy uses its own small `xtask` Rust dependency cache with default save
behavior, so later PR body edits can reuse it without restoring the gateway's
workspace and instrumented coverage artifacts. Coverage keeps its default Rust
cache. The xtask binary itself is cheap to rebuild from cached dependencies.

## Live gateway comparison

Run on the gateway host with Cargo, reference first, llmux second.
Keep keys server-side: use `file:/absolute/path` or `env:VARIABLE`, never literal keys.

```sh
cargo xtask bench compare-gateways \
  --gateway omniroute http://127.0.0.1:20128/v1 file:/private/omniroute-client.key \
  --gateway llmux http://127.0.0.1:8090/v1 file:/private/llmux-client.key \
  --coverage /private/coverage.json --top 25 --responses 2 \
  --timeout 45 --max-requests 80 --output /private/compare-run-001
```

Or use repeated `--model NAME` / `--models-file PATH` (JSON array or one name per line).
Coverage selects top-N traffic rows, then filters `present: false`; keep the snapshot fixed.
Identical chat/stream bodies alternate A/B order; `--responses N` adds N Responses cases.
The cap is checked before sending and counts HTTP requests, not internal fallback attempts.
Read `results.json` / `report.html` in a new private output directory; review before sharing.
- `match`: both succeed, not identical text; `llmux-only fail` / `omniroute-only fail`: only that side fails.
- `both fail`: neither side succeeds in all cases; model verdicts require every case to succeed.
- Single sample, not a speed ranking: all-result p50 includes errors; successful subsets can differ.
- TTFT measures first content; streams require `[DONE]`. HTTP 200 with an error is not success.
- Missing llmux attempts means fallback unknown ≠ false; attempts >1 proves multiple attempts.
- Routing headers are evidence, not a complete trace; error classes do not prove error provenance.
Learnings: API and dashboard ports differ—validate authenticated `/v1/models` first.
Stored client keys may be encrypted; extract/decrypt readonly, server-side, into private files.
Imported names can retain wrong upstream IDs or container-local URLs: import success ≠ usable routing.
Run the comparison harness tests with `cargo test --locked -p llmux-bench compare_gateways`.

## Live reliability scenarios

Run `cargo xtask bench live-reliability --offline` against local fake providers,
or pass `--config /private/llmux.toml` to exercise its real API-key providers.
The release gateway must already be built (`cargo build --release --locked -p llmux-server`);
`--binary PATH` selects another binary. Optional `--primary HOST`, `--fallback HOST`,
and `--bad-key-hosts all|none|HOST,HOST` select targets. Each scenario starts a fresh
gateway and injects faults through a loopback proxy. Keys stay in the source
secret files; reports redact known secrets and bearer tokens. `--out DIRECTORY`
(default `live-reliability`) writes `report.json` and `report.md`; failures or
fewer than two healthy targets produce a nonzero exit status. Tests use only
offline providers.

## Mock-upstream load benchmark

With Cargo, run:

```sh
cargo xtask bench mock-upstream
```

The command builds the release gateway and the `llmux-testkit` Axum mock, starts and stops them
on ephemeral loopback ports with dummy API keys, and prints Markdown tables
with direct, via-gateway, and via-minus-direct results. Use `--requests`,
`--concurrency`, and `--workers` to tune the run, or `--upstream-delay-ms` to
inject a fixed delay before every mock response. Defaults: no artificial delay, 4,096 timed
requests per route and mode, 64 concurrent clients/held streams, and two Tokio
workers per server process.

- **Latency and throughput:** Each client warms its HTTP/1.1 connection with
  four requests, then runs a share of the timed requests. p99 is the nearest-rank
  end-to-end completion time, reported separately for JSON and SSE. Throughput
  divides completed requests by elapsed wall time. SSE p99 time to first token
  measures from request start to the first complete content-bearing event, not
  the role-only event. The mock sends eight content chunks and `[DONE]`.
  These are short-response, single-host measurements and the load generator
  can limit throughput.
- **1,000 RPS JSON target:** An independent arrival schedule offers one request
  per millisecond, without waiting for previous responses. Latency is measured
  from each scheduled arrival through completion, so client queueing is
  included when workers lag. One untimed direct/gateway warm-up pair is
  discarded before nine timed pairs alternate the run order. With default
  settings the fixed-rate workload takes about 82 seconds to schedule. Use
  `--fixed-rate-rounds` to change the number of timed pairs (at least two;
  odd counts select an observed pair as the median). The report shows each
  round's gateway-minus-direct p99, the range of those differences, and
  separate direct and gateway p99 medians. The median of the paired
  differences, not the difference of the route medians, is compared to the
  design's **< 1 ms** target. The verdict is advisory, not a CI gate; a wide
  range signals noisy measurements.
- **Memory:** On Linux with readable `/proc/<pid>/smaps_rollup`, in fresh
  processes primed with one JSON request, capture idle proportional set size
  (PSS), open the configured number of streams, and hold them after their
  first content event. Report the median of five PSS samples minus idle PSS,
  divided by the number of held streams. Direct measures the mock process;
  via-gateway sums the mock and gateway PSS. The difference is added
  userspace memory per stream at that concurrency, including connection and
  allocator overhead, but excluding the client and kernel socket buffers.
  Other platforms still run the latency and throughput measurements and print
  `n/a` for this row.

For a bench-only allocation census of the routed request path, run:

```sh
cargo xtask bench copy-census
```

The census uses in-process loopback servers and a process-wide benchmark
allocator. It reports gross allocator requests and bytes for paired direct and
via-gateway batches, plus isolated admission-parse and provider-build cases.
Allocator bytes are not memcpy counts; use the static copy-point analysis with
these numbers when attributing costs.