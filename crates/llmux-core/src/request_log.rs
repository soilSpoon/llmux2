//! Durable per-request records: one JSON object per line, for nightly analysis.

use crate::GatewayError;
use futures_util::Stream;
use llmux_types::{AuthMaterial, BoxStream, ErrorKind, SseEvent, TrafficClass, UpstreamError};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Barrier,
    },
    task::{Context, Poll},
    thread::{self, JoinHandle},
    time::SystemTime,
};

/// Records waiting for the writer thread; a stalled filesystem drops rather
/// than blocks the runtime.
const QUEUE_CAPACITY: usize = 4096;

#[derive(Clone, Serialize)]
pub struct QuotaRemaining {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrent: Option<u32>,
}

/// Provider-reported token accounting. Every field is optional: providers do
/// not all report the same counters, and a missing counter is not a zero.
#[derive(Clone, Default, Serialize)]
pub struct TokenUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
}

impl TokenUsage {
    fn merge(&mut self, newer: TokenUsage) {
        for (current, newer) in [
            (&mut self.input_tokens, newer.input_tokens),
            (&mut self.output_tokens, newer.output_tokens),
            (&mut self.cached_input_tokens, newer.cached_input_tokens),
            (
                &mut self.cache_creation_input_tokens,
                newer.cache_creation_input_tokens,
            ),
        ] {
            if newer.is_some() {
                *current = newer;
            }
        }
    }

    /// Total tokens a usage report bills: input plus output. The cache
    /// counters are already inside `input_tokens` where a provider reports
    /// both, so they are a fallback for a report that has only them, never
    /// an addition. `None` when no counter was reported at all.
    pub fn total_tokens(&self) -> Option<u64> {
        let input = self.input_tokens.or_else(|| {
            self.cached_input_tokens
                .zip(self.cache_creation_input_tokens)
                .and_then(|(cached, created)| cached.checked_add(created))
        });
        Some(input?.saturating_add(self.output_tokens.unwrap_or(0)))
    }
}

fn number(value: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| value.get(*key)?.as_u64())
}

fn parse_usage_object(usage: &serde_json::Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    let cache_read = number(usage, &["cache_read_input_tokens"]);
    let cache_creation = number(usage, &["cache_creation_input_tokens"]);
    // `input_tokens` means total input, cache reads and writes included, as
    // OpenAI's `prompt_tokens` does. Anthropic's own `input_tokens` excludes
    // its cache counters, so add them back; otherwise the same upstream usage
    // would log a different input count per client wire format.
    let input_tokens = number(usage, &["input_tokens"])
        .map(|input| {
            input
                .saturating_add(cache_read.unwrap_or_default())
                .saturating_add(cache_creation.unwrap_or_default())
        })
        .or_else(|| number(usage, &["prompt_tokens"]));
    let parsed = TokenUsage {
        input_tokens,
        output_tokens: number(usage, &["output_tokens", "completion_tokens"]),
        cached_input_tokens: cache_read
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
                    .and_then(serde_json::Value::as_u64)
            })
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
                    .and_then(serde_json::Value::as_u64)
            }),
        cache_creation_input_tokens: cache_creation,
    };
    (parsed.input_tokens.is_some()
        || parsed.output_tokens.is_some()
        || parsed.cached_input_tokens.is_some()
        || parsed.cache_creation_input_tokens.is_some())
    .then_some(parsed)
}

/// Extracts token accounting without retaining prompts or response content.
/// Handles the OpenAI-compatible usage object directly, Anthropic's nested
/// `message.usage` form used by `message_start` stream events, and the
/// Responses API's nested `response.usage` completion form.
pub fn usage_from_json(value: &serde_json::Value) -> Option<TokenUsage> {
    value
        .get("usage")
        .and_then(parse_usage_object)
        .or_else(|| {
            value
                .get("message")
                .and_then(|message| message.get("usage"))
                .and_then(parse_usage_object)
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("usage"))
                .and_then(parse_usage_object)
        })
}

pub fn usage_from_body(body: &[u8]) -> Option<TokenUsage> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .as_ref()
        .and_then(usage_from_json)
}

/// Owned metadata needed to write a stream's request record after the stream
/// finishes. It intentionally contains only routing metadata and numeric usage.
pub struct PendingStreamRecord {
    pub log: Arc<RequestLog>,
    pub ts_ms: u64,
    pub request_id: Box<str>,
    pub model: Box<str>,
    pub deployment: Option<Box<str>>,
    pub provider: Option<Box<str>>,
    pub upstream_model: Option<Box<str>>,
    pub client_key: Option<Box<str>>,
    pub image_count: u32,
    pub upstream_request_id: Option<Box<str>>,
    pub attempts: usize,
    pub legs: Vec<AttemptLeg>,
    pub latency_ms: u64,
    pub candidate_selection: Option<CandidateSelection>,
    pub quota_remaining: Option<QuotaRemaining>,
    /// Settles the serving leg's spend ledger against the stream's usage
    /// once it is known: replaces the admission estimate with the cents
    /// the upstream reported.
    pub settle: Option<crate::limits::SettleHook>,
}

impl PendingStreamRecord {
    /// `settled` is the usage the spend ledger may settle on: `None` until
    /// the stream stated completion, so a stream cut short keeps its
    /// admission estimate. `usage` is what the stream reported and is
    /// recorded either way: the log describes what was observed.
    fn finish(self, settled: Option<&TokenUsage>, usage: Option<&TokenUsage>) {
        if let (Some(settle), Some(usage)) = (self.settle, settled) {
            settle(usage);
        }
        self.log.record(&RequestRecord {
            ts_ms: self.ts_ms,
            request_id: &self.request_id,
            model: &self.model,
            deployment: self.deployment.as_deref(),
            provider: self.provider.as_deref(),
            upstream_model: self.upstream_model.as_deref(),
            client_key: self.client_key.as_deref(),
            image_count: self.image_count,
            upstream_request_id: self.upstream_request_id.as_deref(),
            attempts: self.attempts,
            legs: self.legs,
            latency_ms: self.latency_ms,
            outcome: "routed",
            error_kind: None,
            last_upstream_error_kind: None,
            build_error: None,
            candidate_selection: self.candidate_selection,
            quota_remaining: self.quota_remaining,
            usage,
        });
    }
}

/// Pass-through stream that captures numeric usage fields and writes the
/// request record on end-of-stream, the first upstream stream error, or drop.
pub struct UsageCaptureStream {
    inner: BoxStream<'static, Result<SseEvent, UpstreamError>>,
    pending: Option<PendingStreamRecord>,
    usage: Option<TokenUsage>,
    /// Whether a completion marker was seen. Usage that arrives before it
    /// is preliminary (Anthropic's `message_start` opens with an output
    /// count of zero), and must not replace the admission estimate: a
    /// stream cut short after generating output keeps its reservation.
    finished: bool,
}

impl UsageCaptureStream {
    pub fn new(
        inner: BoxStream<'static, Result<SseEvent, UpstreamError>>,
        pending: PendingStreamRecord,
    ) -> Self {
        Self {
            inner,
            pending: Some(pending),
            usage: None,
            finished: false,
        }
    }

    fn finish(&mut self) {
        if let Some(pending) = self.pending.take() {
            let settled = self.finished.then_some(self.usage.as_ref()).flatten();
            pending.finish(settled, self.usage.as_ref());
        }
    }
}

/// Whether an event states that the response finished: a chat chunk's
/// `finish_reason`, Anthropic's `message_delta`/`message_stop`, or the
/// Responses API's terminal event. Usage is final only once this is seen.
fn states_completion(value: &serde_json::Value) -> bool {
    let finish_reason = value
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("finish_reason"))
        .is_some_and(|reason| !reason.is_null());
    let terminal = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "message_delta" | "message_stop" | "response.completed" | "response.incomplete"
            )
        });
    finish_reason || terminal
}

/// Records an event's usage and completion marker for a settling stream.
fn observe_event(usage: &mut Option<TokenUsage>, finished: &mut bool, event: &SseEvent) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
        return;
    };
    if states_completion(&value) {
        *finished = true;
    }
    if let Some(newer) = usage_from_json(&value) {
        usage.get_or_insert_with(TokenUsage::default).merge(newer);
    }
}

impl Stream for UsageCaptureStream {
    type Item = Result<SseEvent, UpstreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let poll = this.inner.as_mut().poll_next(cx);
        match &poll {
            Poll::Ready(Some(Ok(event))) => {
                observe_event(&mut this.usage, &mut this.finished, event);
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => this.finish(),
            Poll::Pending => {}
        }
        poll
    }
}

impl Drop for UsageCaptureStream {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Pass-through stream that only settles the serving leg's spend ledger
/// once the stream's usage is known. Installed when request logging is
/// off, so a stream still replaces its admission estimate with the usage
/// the upstream reported.
pub struct SettleStream {
    inner: BoxStream<'static, Result<SseEvent, UpstreamError>>,
    settle: Option<crate::limits::SettleHook>,
    usage: Option<TokenUsage>,
    /// Same completion requirement as [`UsageCaptureStream::finished`].
    finished: bool,
}

impl SettleStream {
    pub fn new(
        inner: BoxStream<'static, Result<SseEvent, UpstreamError>>,
        settle: Option<crate::limits::SettleHook>,
    ) -> Self {
        Self {
            inner,
            settle,
            usage: None,
            finished: false,
        }
    }

    fn finish(&mut self) {
        if let (Some(settle), true) = (self.settle.take(), self.finished) {
            if let Some(usage) = self.usage.as_ref() {
                settle(usage);
            }
        }
    }
}

impl Stream for SettleStream {
    type Item = Result<SseEvent, UpstreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let poll = this.inner.as_mut().poll_next(cx);
        match &poll {
            Poll::Ready(Some(Ok(event))) => {
                observe_event(&mut this.usage, &mut this.finished, event);
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => this.finish(),
            Poll::Pending => {}
        }
        poll
    }
}

impl Drop for SettleStream {
    fn drop(&mut self) {
        self.finish();
    }
}

/// One upstream send: the deployment and provider it hit, and `routed` when it
/// served the response or the failure kind when it did not.
#[derive(Serialize)]
pub struct AttemptLeg {
    pub deployment: Box<str>,
    pub provider: Box<str>,
    /// Provider-native model id sent upstream on this attempt. It can differ
    /// from the requested canonical model only through an explicit config rule.
    pub upstream_model: Box<str>,
    pub outcome: &'static str,
    /// Exact upstream HTTP status when this leg received one. Local provider
    /// invocations and sends that never received a response omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// More specific additive detail for outcomes whose kind is intentionally
    /// broad for backward compatibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<&'static str>,
    /// Structured summary of a non-2xx upstream body: status, the body's
    /// `error.code`/`error.type`, and the first bytes of its message. Keys,
    /// prompts and the full body are never kept; secret-looking fragments in
    /// the message are masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<UpstreamErrorSummary>,
}

/// Bounded, key-free summary of one upstream error body for the request log.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UpstreamErrorSummary {
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Box<str>>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<Box<str>>,
    /// First [`UPSTREAM_ERROR_BODY_HEAD_CHARS`] printable characters of the
    /// body, with secret-looking fragments masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_head: Option<Box<str>>,
}

pub const UPSTREAM_ERROR_BODY_HEAD_CHARS: usize = 200;

impl UpstreamErrorSummary {
    pub fn from_error(error: &UpstreamError, secrets: &[&str]) -> Option<Self> {
        let (status, body) = match error {
            UpstreamError::BadRequest { status, body }
            | UpstreamError::ModelNotFound { status, body }
            | UpstreamError::Server { status, body } => (status.as_u16(), Some(body)),
            UpstreamError::RateLimited { .. }
            | UpstreamError::QuotaExhausted { .. }
            | UpstreamError::DeploymentQuotaExhausted { .. }
            | UpstreamError::BalanceSpent { .. }
            | UpstreamError::NotProvisioned
            | UpstreamError::ClientVersion
            | UpstreamError::Auth { .. }
            | UpstreamError::ContextLength
            | UpstreamError::Timeout
            | UpstreamError::Connect
            | UpstreamError::StreamBroken { .. } => return None,
        };
        let body = body.filter(|body| !body.is_empty())?;
        let text = String::from_utf8_lossy(body);
        // Only the provider's structured `error` object is read for code and
        // type; a non-JSON body (an HTML block page) yields just the head.
        let details = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .map(|value| {
                value
                    .get("error")
                    .filter(|error| error.is_object())
                    .cloned()
                    .unwrap_or(value)
            });
        let field = |name: &str| {
            details
                .as_ref()
                .and_then(|details| details.get(name))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| mask_secret_fragments(value, secrets).into_boxed_str())
        };
        // The head keeps the body's own text, so a secret the body carries
        // JSON-escaped is masked in that spelling, not after decoding.
        let head: String = mask_secrets_in_json(&text, secrets)
            .chars()
            .take(UPSTREAM_ERROR_BODY_HEAD_CHARS)
            .collect();
        Some(Self {
            status,
            code: field("code"),
            r#type: field("type"),
            body_head: (!head.is_empty()).then(|| head.into_boxed_str()),
        })
    }
}

/// Replaces anything that looks like a credential or secret reference in
/// log-bound text: `Bearer <token>`, `sk-…` keys, `file:`/`env:` references,
/// and the actual credential material of the leg that answered, when the
/// upstream echoed it back without a recognized prefix. Everything after a
/// marker up to the first whitespace is replaced. A marker only counts at a
/// word boundary, so `profile:` or `task-` are left alone.
pub fn mask_secret_fragments(text: &str, secrets: &[&str]) -> String {
    let mut out = mask_markers(text);
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        if !out.contains(secret) {
            continue;
        }
        out = out.replace(secret, "<masked>");
    }
    out
}

/// [`mask_secret_fragments`] for text that is JSON, such as an upstream
/// error body: a secret in it may be written plain or with JSON string
/// escapes (`\\`, `\"`, `\n`, `\uXXXX` in either hex case, a surrogate
/// pair), so the plain replace alone misses it. Each place where the text,
/// read as a JSON string, spells a secret is replaced as a whole; the
/// text is not decoded, so the rest of the body keeps its bytes.
///
/// The text may also not be JSON (an HTML block page), where a backslash
/// is a literal character: after the escaped spellings are replaced, the
/// plain secret is replaced too. A secret whose escaped spelling ends in
/// `\\` would otherwise survive a plain replace that runs first, since
/// the replace would cut the escape in half.
pub fn mask_secrets_in_json(text: &str, secrets: &[&str]) -> String {
    let mut out = mask_markers(text);
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        out = mask_one_secret_in_json(&out, secret);
        // The text may not be JSON, where a backslash of the secret is a
        // literal character that the JSON reading above does not match.
        out = out.replace(secret, "<masked>");
    }
    out
}

fn mask_one_secret_in_json(text: &str, secret: &str) -> String {
    let wanted: Vec<char> = secret.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut rest_start = 0;
    let mut at = 0;
    while at < text.len() {
        let Some(end) = json_escaped_span_end(&text[at..], &wanted) else {
            // Step over one whole character so `at` stays a char boundary.
            at += text[at..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        out.push_str(&text[rest_start..at]);
        out.push_str("<masked>");
        at += end;
        rest_start = at;
    }
    out.push_str(&text[rest_start..]);
    out
}

/// When `text` starts with `wanted` written as JSON string content, plain
/// or escaped, returns the byte length of that spelling.
fn json_escaped_span_end(text: &str, wanted: &[char]) -> Option<usize> {
    let mut rest = text;
    for wanted in wanted {
        let (ch, len) = json_char_at(rest)?;
        if ch != *wanted {
            return None;
        }
        rest = &rest[len..];
    }
    Some(text.len() - rest.len())
}

/// The character that JSON string content starting at `text[0]` denotes,
/// and the byte length of its spelling: a plain character, a short escape
/// such as `\n`, a `\uXXXX` escape in either hex case, or a surrogate pair.
fn json_char_at(text: &str) -> Option<(char, usize)> {
    let first = text.chars().next()?;
    if first != '\\' {
        return Some((first, first.len_utf8()));
    }
    let escaped = text.chars().nth(1)?;
    let short = match escaped {
        '"' => '"',
        '\\' => '\\',
        '/' => '/',
        'b' => '\u{0008}',
        'f' => '\u{000c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'u' => return json_unicode_escape(text),
        _ => return None,
    };
    Some((short, 2))
}

fn json_unicode_escape(text: &str) -> Option<(char, usize)> {
    let unit = |at: usize| -> Option<u32> {
        let hex = text.get(at..at + 4)?;
        u32::from_str_radix(hex, 16).ok()
    };
    let first = unit(2)?;
    let scalar = match char::from_u32(first) {
        Some(ch) => ch,
        None if (0xd800..0xdc00).contains(&first) => {
            let low = unit(8)?;
            if !(0xdc00..0xe000).contains(&low) {
                return None;
            }
            char::from_u32(0x10000 + ((first - 0xd800) << 10) + (low - 0xdc00))?
        }
        None => return None,
    };
    let len = if scalar.len_utf8() == 4 { 12 } else { 6 };
    Some((scalar, len))
}

fn mask_markers(text: &str) -> String {
    const MARKERS: [(&str, usize); 3] = [("sk-", 3), ("file:", 5), ("env:", 4)];
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest_start = 0;
    let mut scan = 0;
    while scan < text.len() {
        let at = match lower[scan..].find(['b', 's', 'f', 'e']) {
            Some(at) => scan + at,
            None => break,
        };
        // A marker must start a word: the character before it is not a
        // letter, digit, `-` or `_`.
        let at_word_start = at == 0
            || !text[..at]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
        if !at_word_start {
            scan = at + 1;
            continue;
        }
        // `Bearer` is not a secret itself; what follows it, after any run
        // of whitespace (a space, several, or a tab), is.
        let token_start = if lower[at..].starts_with("bearer") {
            let after = at + "bearer".len();
            let skipped = text[after..]
                .chars()
                .take_while(|ch| ch.is_whitespace())
                .map(char::len_utf8)
                .sum::<usize>();
            if skipped == 0 {
                scan = at + 1;
                continue;
            }
            after + skipped
        } else {
            match MARKERS
                .iter()
                .find(|(marker, _)| lower[at..].starts_with(marker))
            {
                Some((marker, _)) => at + marker.len(),
                None => {
                    scan = at + 1;
                    continue;
                }
            }
        };
        let token_len = text[token_start..]
            .chars()
            .take_while(|ch| ch.is_ascii_graphic())
            .map(char::len_utf8)
            .sum::<usize>();
        if token_len == 0 {
            scan = token_start;
            continue;
        }
        out.push_str(&text[rest_start..token_start]);
        out.push_str("<masked>");
        rest_start = token_start + token_len;
        scan = rest_start;
    }
    out.push_str(&text[rest_start..]);
    out
}

/// The secret values of a credential, for redaction from log-bound text.
///
/// A header value of the form `<scheme> <token>` (for example
/// `Authorization: Bearer <key>`) lists both the whole value and the bare
/// token: an upstream that echoes the key without its scheme in an error
/// body must not survive redaction. The scheme word itself is not a secret.
pub fn auth_secrets(material: &AuthMaterial) -> Vec<&str> {
    let mut secrets = Vec::new();
    match material {
        AuthMaterial::Bearer(token) => secrets.push(token.as_ref()),
        AuthMaterial::Header { value, .. } => header_secret(&mut secrets, value),
        AuthMaterial::Headers(entries) => {
            for (_, value) in entries {
                header_secret(&mut secrets, value);
            }
        }
        AuthMaterial::None => {}
    }
    secrets
}

/// The secrets of sensitive header values that were sent on the wire, for
/// redaction from log-bound text: the values a deployment carries in its
/// `headers` (an `Authorization` or key header on an `auth = "none"` leg),
/// as distinct from a named credential's `AuthMaterial`.
pub fn header_secrets(values: &[http::HeaderValue]) -> Vec<&str> {
    let mut secrets = Vec::new();
    for value in values {
        header_secret(&mut secrets, value);
    }
    secrets
}

/// A header value of the form `<scheme> <token>` (for example
/// `Authorization: Bearer <key>`) lists both the whole value and the bare
/// token: an upstream that echoes the key without its scheme in an error
/// body must not survive redaction. The scheme word itself is not a secret.
fn header_secret<'a>(secrets: &mut Vec<&'a str>, value: &'a http::HeaderValue) {
    let Ok(value) = value.to_str() else {
        return;
    };
    if value.is_empty() {
        return;
    }
    secrets.push(value);
    // `<scheme> <token>`: the token runs to the end of the value.
    if let Some((scheme, token)) = value.split_once(' ') {
        if !scheme.is_empty() && !token.is_empty() {
            secrets.push(token);
        }
    }
}

#[derive(Default, Serialize)]
pub struct CandidateSelection {
    pub total: usize,
    pub considered: usize,
    pub max_attempts: usize,
    pub free_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub skip_reasons: BTreeMap<&'static str, u64>,
}

#[derive(Serialize)]
pub struct RequestRecord<'a> {
    pub ts_ms: u64,
    pub request_id: &'a str,
    pub model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'a str>,
    /// Provider-native model id of the final attempt. `model` remains the
    /// client-requested canonical name; compare the two to observe approved
    /// substitutions in operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<&'a str>,
    /// Fingerprint of the gateway client key; never the key itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_key: Option<&'a str>,
    /// Image inputs in the inbound request body.
    pub image_count: u32,
    /// Provider-side request id (e.g. Anthropic `msg_`/`req_`, OpenAI `x-request-id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_request_id: Option<&'a str>,
    pub attempts: usize,
    /// Every upstream send, in order — the legs a failover otherwise hides.
    pub legs: Vec<AttemptLeg>,
    pub latency_ms: u64,
    pub outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<&'a str>,
    /// Last upstream failure kind seen by a failed request, even when the
    /// aggregate routing error hides it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_upstream_error_kind: Option<&'a str>,
    /// Why the upstream request could not be built when `error_kind` is
    /// `internal` and no leg was sent: a credential that could not produce
    /// auth material, a malformed upstream URI, or a request the adapter
    /// could not convert.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_error: Option<&'a str>,
    /// Candidate-selection accounting for this request. Present once the
    /// router has resolved a model and entered candidate selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_selection: Option<CandidateSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_remaining: Option<QuotaRemaining>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<&'a TokenUsage>,
}

pub struct RequestLog {
    traffic_classes: HashMap<Arc<str>, TrafficClass>,
    /// `None` once the queue is disconnected for drain-on-drop.
    tx: Option<SyncSender<Vec<u8>>>,
    dropped: AtomicU64,
    writer: Option<JoinHandle<()>>,
}

impl RequestLog {
    /// Opens the file and starts its writer thread. The caller's runtime never
    /// touches the filesystem after this.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_traffic_classes(path, HashMap::new())
    }

    /// Opens the log with server-derived accounting classes keyed by client-key
    /// fingerprint. Callers cannot assert or alter these classes.
    pub fn open_with_traffic_classes(
        path: &Path,
        traffic_classes: HashMap<Arc<str>, TrafficClass>,
    ) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self::spawn_writer(file, None, traffic_classes))
    }

    /// Test seam: the writer parks on `gate` before draining, so tests can fill
    /// the bounded queue deterministically.
    #[cfg(test)]
    fn open_gated(path: &Path, gate: Arc<Barrier>) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self::spawn_writer(file, Some(gate), HashMap::new()))
    }

    fn spawn_writer(
        mut file: std::fs::File,
        gate: Option<Arc<Barrier>>,
        traffic_classes: HashMap<Arc<str>, TrafficClass>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_CAPACITY);
        let writer = thread::spawn(move || {
            if let Some(gate) = gate {
                gate.wait();
            }
            while let Ok(line) = rx.recv() {
                if let Err(err) = file.write_all(&line).and_then(|()| file.flush()) {
                    eprintln!("llmux: request log write failed: {err}");
                }
            }
        });
        Self {
            traffic_classes,
            tx: Some(tx),
            dropped: AtomicU64::new(0),
            writer: Some(writer),
        }
    }

    /// Serializes the record and queues it for the writer thread; never blocks
    /// on filesystem I/O. A full queue drops the record — logging is
    /// best-effort and never worth stalling routing for — with a rate-limited
    /// warning so the operator can see the loss.
    pub fn record(&self, record: &RequestRecord<'_>) {
        #[derive(Serialize)]
        struct Attributed<'a, 'b> {
            #[serde(flatten)]
            record: &'a RequestRecord<'b>,
            #[serde(skip_serializing_if = "Option::is_none")]
            traffic_class: Option<&'static str>,
        }

        let traffic_class = record.client_key.map(|fingerprint| {
            self.traffic_classes
                .get(fingerprint)
                .copied()
                .unwrap_or_default()
                .as_str()
        });
        let attributed = Attributed {
            record,
            traffic_class,
        };
        let Ok(mut line) = serde_json::to_vec(&attributed) else {
            return;
        };
        line.push(b'\n');
        let Some(tx) = &self.tx else {
            return;
        };
        if tx.try_send(line).is_err() {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped.is_multiple_of(256) {
                eprintln!("llmux: request log unavailable; dropped {dropped} records");
            }
        }
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        // Disconnect first so the writer drains queued records and exits, then
        // join it: a dropped log must leave everything queued on disk.
        drop(self.tx.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// Stable snake_case names for nightly analysis: they double as the API's
/// error kind vocabulary.
pub fn error_kind(error: &GatewayError) -> &'static str {
    match error {
        GatewayError::UnknownModel => "unknown_model",
        GatewayError::UnsupportedStream => "unsupported_stream",
        GatewayError::InvalidRequest => "invalid_request",
        GatewayError::ContextLengthExceeded { .. } => "context_length_exceeded",
        GatewayError::AllCandidatesExhausted { .. } => "all_candidates_exhausted",
        GatewayError::Internal => "internal",
        GatewayError::Client(err) => upstream_error_kind(err),
    }
}

/// Why a deployment's request build failed, for `build_error` on the record.
/// A build failure sends nothing upstream, so it leaves no leg and would
/// otherwise be indistinguishable from a gateway bug under `internal`.
pub fn build_error_kind(error: &llmux_types::BuildError) -> &'static str {
    use llmux_types::BuildError as E;
    match error {
        E::UnsupportedFormat => "unsupported_format",
        E::UnsupportedConversion => "unsupported_conversion",
        E::ProviderContractViolation => "provider_contract_violation",
        E::InvalidBody => "invalid_body",
        E::InvalidRequest(_) => "invalid_request",
        E::InvalidUri(_) => "invalid_uri",
        E::InvalidAuth => "invalid_auth",
    }
}

/// The same vocabulary for an upstream error seen mid-attempt.
pub fn upstream_error_detail(error: &llmux_types::UpstreamError) -> Option<&'static str> {
    match error {
        llmux_types::UpstreamError::ModelNotFound { .. } => Some("model_not_found"),
        // The outcome kind is intentionally broad; the detail keeps the
        // client-version refusal distinguishable from a plan without API
        // access for nightly analysis.
        llmux_types::UpstreamError::ClientVersion => Some("client_version"),
        _ => None,
    }
}

pub fn upstream_error_kind(error: &llmux_types::UpstreamError) -> &'static str {
    match error.kind() {
        ErrorKind::RateLimited => "rate_limited",
        ErrorKind::QuotaExhausted => "quota_exhausted",
        ErrorKind::NotProvisioned => "not_provisioned",
        ErrorKind::ClientVersion => "not_provisioned",
        ErrorKind::Auth => "auth",
        ErrorKind::BadRequest => "bad_request",
        ErrorKind::ContextLength => "context_length",
        ErrorKind::ServerError => "server_error",
        ErrorKind::Timeout => "timeout",
        ErrorKind::ConnectError => "connect_error",
        ErrorKind::StreamBroken => "stream_broken",
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_tokens_adds_input_and_output_without_double_counting_cache() {
        let full = TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: Some(60),
            cache_creation_input_tokens: Some(10),
        };
        // The cache counters sit inside the input count: 120, not 190.
        assert_eq!(full.total_tokens(), Some(120));
        // A report with only cache counters (Anthropic style, no plain
        // input) sums them as the input.
        let cache_only = TokenUsage {
            input_tokens: None,
            output_tokens: Some(5),
            cached_input_tokens: Some(60),
            cache_creation_input_tokens: Some(10),
        };
        assert_eq!(cache_only.total_tokens(), Some(75));
        // Nothing reported: no number, so a ledger is not charged a fake 0.
        assert_eq!(TokenUsage::default().total_tokens(), None);
        let output_only = TokenUsage {
            output_tokens: Some(7),
            ..Default::default()
        };
        assert_eq!(output_only.total_tokens(), None);
    }

    #[test]
    fn bearer_is_masked_after_a_tab_or_several_spaces_and_only_at_a_word_start() {
        // The scheme word is not the secret; whatever follows it, after any
        // run of whitespace, is. A tab is as good as a separator for that.
        assert_eq!(
            mask_secret_fragments("Bearer\tfile:/run/secrets/key", &[]),
            "Bearer\t<masked>"
        );
        assert_eq!(
            mask_secret_fragments("Bearer  sk-abcdef", &[]),
            "Bearer  <masked>"
        );
        // Not a scheme word: `rebearer` and `xbearer` keep their text.
        assert_eq!(
            mask_secret_fragments("rebearer token xbearer value", &[]),
            "rebearer token xbearer value"
        );
        // A lone `Bearer` with nothing after it is left alone.
        assert_eq!(mask_secret_fragments("Bearer", &[]), "Bearer");
        assert_eq!(mask_secret_fragments("Bearer ", &[]), "Bearer ");
        assert_eq!(
            mask_secret_fragments("Bearer   ", &[]),
            "Bearer   ",
            "a scheme with nothing after it masks nothing"
        );
        assert_eq!(
            mask_secret_fragments("Bearer  file:/run/secrets/key", &[]),
            "Bearer  <masked>",
            "the scheme's own marker is not masked a second time"
        );
    }

    #[test]
    fn upstream_error_summary_keeps_status_code_type_and_body_head_without_keys() {
        // A non-2xx upstream body is summarised into the leg record so the
        // operator can tell auth from quota from client-version refusals
        // without replaying the request. The full body is never stored.
        let body = r#"{"error":{"message":"Bearer file:/run/secrets/upstream-key is not a valid key. Refusing request.","type":"invalid_request_error","code":"invalid_api_key"},"request_id":"req_9"}"#;
        let error = UpstreamError::BadRequest {
            status: http::StatusCode::UNAUTHORIZED,
            body: bytes::Bytes::from_static(body.as_bytes()),
        };
        let summary = UpstreamErrorSummary::from_error(&error, &[])
            .expect("a body-bearing error yields a summary");
        assert_eq!(summary.status, 401);
        assert_eq!(summary.code.as_deref(), Some("invalid_api_key"));
        assert_eq!(summary.r#type.as_deref(), Some("invalid_request_error"));
        assert!(
            summary
                .body_head
                .as_deref()
                .is_some_and(|head| { !head.contains("file:/run/secrets/upstream-key") }),
            "a secret reference inside a body must be masked"
        );
        // A leg record with the summary serialises the fields and no key.
        let leg = AttemptLeg {
            deployment: "dep".into(),
            provider: "openai_compat".into(),
            upstream_model: "up".into(),
            outcome: "auth",
            status: Some(401),
            error_detail: None,
            error_summary: Some(summary),
        };
        let json = serde_json::to_value(&leg).unwrap();
        assert_eq!(json["error_summary"]["status"], 401);
        assert_eq!(json["error_summary"]["code"], "invalid_api_key");
        assert_eq!(json["error_summary"]["type"], "invalid_request_error");
        assert!(!json.to_string().contains("file:/run/secrets/upstream-key"));
    }

    /// A credential sent as `Authorization: <scheme> <token>` lists both the
    /// whole header value and the bare token: an upstream that echoes the
    /// key without its scheme in an error body must not survive redaction.
    #[test]
    fn header_auth_secrets_include_the_bare_token_after_a_scheme() {
        let material = AuthMaterial::Header {
            name: http::header::AUTHORIZATION,
            value: http::HeaderValue::from_str("Bearer sk-live-RED-TOKEN-123").unwrap(),
        };
        let secrets = auth_secrets(&material);
        assert!(
            secrets.contains(&"sk-live-RED-TOKEN-123"),
            "the bare token is a secret: {secrets:?}"
        );
        assert!(
            secrets.contains(&"Bearer sk-live-RED-TOKEN-123"),
            "the whole header value stays a secret: {secrets:?}"
        );
    }

    #[test]
    fn upstream_error_summary_masks_a_bare_key_an_upstream_echoes() {
        // The leg's credential is a preformatted header value. The upstream
        // echoes only the key, without its scheme, in a 400 body.
        let key = "live-RED-BARE-KEY-456";
        let body = format!(
            r#"{{"error":{{"message":"Incorrect API key: {key}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#
        );
        let error = UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body: bytes::Bytes::from(body),
        };
        let material = AuthMaterial::Header {
            name: http::header::AUTHORIZATION,
            value: http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
        };
        let summary = UpstreamErrorSummary::from_error(&error, &auth_secrets(&material))
            .expect("a body-bearing error yields a summary");
        let head = summary.body_head.as_deref().unwrap_or_default();
        assert!(
            !head.contains(key) && !summary.code.as_deref().unwrap_or("").contains(key),
            "the bare key must not survive in the logged summary: {head}"
        );
        assert!(
            head.contains("<masked>"),
            "the key is replaced by the mask marker: {head}"
        );
        // Control: a body that carries no secret is kept verbatim.
        let plain = UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body: bytes::Bytes::from_static(
                br#"{"error":{"message":"max_tokens must be positive","type":"invalid_request_error"}}"#,
            ),
        };
        let summary = UpstreamErrorSummary::from_error(&plain, &auth_secrets(&material)).unwrap();
        assert_eq!(
            summary.body_head.as_deref(),
            Some(
                r#"{"error":{"message":"max_tokens must be positive","type":"invalid_request_error"}}"#
            )
        );
    }

    /// The canonical JSON string spelling of `secret`, as serde_json writes
    /// it between the quotes.
    fn json_escaped(secret: &str) -> String {
        serde_json::to_string(secret)
            .expect("a string always serialises")
            .trim_matches('"')
            .to_string()
    }

    /// The fields of the summary, each tagged with its name.
    fn summary_fields(summary: &UpstreamErrorSummary) -> [(&'static str, &str); 3] {
        [
            (
                "body_head",
                summary.body_head.as_deref().unwrap_or_default(),
            ),
            ("code", summary.code.as_deref().unwrap_or_default()),
            ("type", summary.r#type.as_deref().unwrap_or_default()),
        ]
    }

    /// Fails when a summary field carries any spelling of the secret. The
    /// message names the field and the spelling's label only, never the
    /// secret.
    fn assert_no_secret_form<S: AsRef<str>>(
        summary: &UpstreamErrorSummary,
        shapes: &[(&'static str, S)],
        case: &str,
    ) {
        let leaks: Vec<(&'static str, &'static str)> = summary_fields(summary)
            .into_iter()
            .flat_map(|(field, value)| {
                shapes
                    .iter()
                    .filter(|(_, shape)| value.contains(shape.as_ref()))
                    .map(move |(label, _)| (field, *label))
            })
            .collect();
        assert!(leaks.is_empty(), "secret form present in {case}: {leaks:?}");
    }

    /// One upstream 400 body whose `message`, `type` and `code` fields all
    /// carry `body_secret`, written by serde_json so the escaping is the one
    /// a real upstream produces.
    fn echoing_error(body_secret: &str) -> UpstreamError {
        let body = serde_json::to_vec(&serde_json::json!({
            "error": {
                "message": format!("Incorrect API key: {body_secret}"),
                "type": format!("invalid_{body_secret}_request"),
                "code": format!("invalid_{body_secret}_key"),
            }
        }))
        .unwrap();
        UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body: bytes::Bytes::from(body),
        }
    }

    fn raw_body(error: &UpstreamError) -> &[u8] {
        match error {
            UpstreamError::BadRequest { body, .. } => body,
            other => panic!("a bad request, got {other:?}"),
        }
    }

    fn summary_of(error: &UpstreamError, secret: &str) -> UpstreamErrorSummary {
        UpstreamErrorSummary::from_error(error, &[secret])
            .expect("a body-bearing error yields a summary")
    }

    #[test]
    fn mask_secrets_in_json_covers_every_string_escape_and_leaves_other_text() {
        // Each JSON string escape spelling of one secret, in isolation.
        let cases = [
            ("plain", "k-RED-42", r#""k-RED-42""#),
            ("backslash", "k\\RED-42", r#""k\\RED-42""#),
            ("quote", "k\"RED-42", r#""k\"RED-42""#),
            ("newline-short", "k\nRED-42", r#""k\nRED-42""#),
            ("newline-unicode", "k\nRED-42", r#""k\u000ARED-42""#),
            ("tab-unicode-upper", "k\tRED-42", r#""k\u0009RED-42""#),
            ("mixed", "k\nR\\ED-42", r#""k\u000aR\\ED-42""#),
            (
                "surrogate-pair",
                "k\u{1f600}RED-42",
                r#""k\ud83d\ude00RED-42""#,
            ),
        ];
        for (case, secret, text) in cases {
            assert_eq!(
                mask_secrets_in_json(text, &[secret]),
                r#""<masked>""#,
                "{case}"
            );
        }
        // Text that does not spell the secret is kept byte for byte, and a
        // `\u` run that is not a JSON escape is left alone.
        assert_eq!(
            mask_secrets_in_json(r#"{"a":"\u004","b":"k\u0052ED-43"}"#, &["k\u{52}ED-42"]),
            r#"{"a":"\u004","b":"k\u0052ED-43"}"#
        );
        // Masking does not depend on a previous secret leaving the text
        // aligned: two secrets in one body are both replaced.
        assert_eq!(
            mask_secrets_in_json(r#"{"x":"a\\b","y":"c"d"}"#, &[r#"a\b"#, r#"c"d"#]),
            r#"{"x":"<masked>","y":"<masked>"}"#
        );
    }

    #[test]
    fn mask_secrets_in_json_masks_the_plain_and_the_escaped_spelling_of_a_backslash_ended_secret() {
        // A secret that ends in a backslash: its JSON-escaped spelling ends
        // in `\\`, so a plain replace that ran first would match the `a\`
        // prefix of `a\\` and cut the escape in half, leaving the second
        // backslash in the text. The escaped spelling is replaced first,
        // then the plain one; both orders of the two spellings in one body
        // are covered.
        let secret = "a\\";
        for (case, body, expected) in [
            (
                "escaped then plain",
                r"Rejected a\\ then a\ end",
                "Rejected <masked> then <masked> end",
            ),
            (
                "plain then escaped",
                r"Rejected a\ then a\\ end",
                "Rejected <masked> then <masked> end",
            ),
        ] {
            assert_eq!(mask_secrets_in_json(body, &[secret]), expected, "{case}");
        }
    }

    #[test]
    fn upstream_error_summary_masks_a_secret_that_json_escaping_splits() {
        // A secret with a character that JSON escapes reaches the body as
        // two characters (a backslash and a letter), so the plain secret is
        // no longer a substring of the body text and a plain replace leaves
        // the credential in the summary. Every spelling of the escape is
        // checked: the short form and the `\uXXXX` form in either hex case.
        struct Case {
            name: &'static str,
            secret: &'static str,
            /// Labels and spellings of the secret beyond the plain one.
            escaped: Vec<(&'static str, String)>,
        }
        let case_for = |name, secret| Case {
            name,
            secret,
            escaped: vec![("json-escaped", json_escaped(secret))],
        };
        let cases = [
            case_for("backslash", "opaque\\token-RED"),
            case_for("double-quote", "opaque\"token-RED"),
            Case {
                escaped: vec![
                    ("json-escaped", json_escaped("opaque\ntoken-RED")),
                    ("unicode-escape-lower", "\\u000a".to_string()),
                    ("unicode-escape-upper", "\\u000A".to_string()),
                ],
                ..case_for("newline", "opaque\ntoken-RED")
            },
        ];
        for Case {
            name: case_name,
            secret,
            mut escaped,
        } in cases
        {
            let mut shapes: Vec<(&str, String)> = vec![("plain", secret.to_string())];
            shapes.append(&mut escaped);
            let summary = summary_of(&echoing_error(secret), secret);
            assert_no_secret_form(&summary, &shapes, case_name);
            assert!(
                summary
                    .body_head
                    .as_deref()
                    .is_some_and(|head| head.contains("<masked>")),
                "the secret is replaced by the mask marker in {case_name}"
            );
        }
    }

    #[test]
    fn upstream_error_summary_masks_a_backslash_secret_in_a_plain_text_body() {
        // A non-JSON body yields just the head, and its text is not JSON
        // string content: a backslash in the body is a literal backslash,
        // not the start of an escape. A secret holding one is printed
        // plainly by the upstream and must be replaced as the plain text it
        // is.
        let secret = "opaque\\token-RED";
        let error = UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body: bytes::Bytes::from_static(br"Rejected key opaque\token-RED"),
        };
        let mut shapes: Vec<(&str, String)> = vec![("plain", secret.to_string())];
        shapes.push(("json-escaped", json_escaped(secret)));
        let summary = summary_of(&error, secret);
        assert_no_secret_form(&summary, &shapes, "plain-text body");
        assert!(
            summary.body_head.as_deref() == Some("Rejected key <masked>"),
            "the plain secret is replaced by the mask marker in a plain-text body"
        );
    }

    #[test]
    fn upstream_error_summary_masks_a_backslash_secret_in_an_html_body() {
        // An HTML block page is the other non-JSON body that reaches the
        // head; the credential it echoes is plain text too.
        let secret = "opaque\\token-RED";
        let error = UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body: bytes::Bytes::from_static(
                br"<html><body><h1>403</h1><p>key opaque\token-RED is blocked</p></body></html>",
            ),
        };
        let mut shapes: Vec<(&str, String)> = vec![("plain", secret.to_string())];
        shapes.push(("json-escaped", json_escaped(secret)));
        let summary = summary_of(&error, secret);
        assert_no_secret_form(&summary, &shapes, "HTML body");
        assert!(
            summary
                .body_head
                .as_deref()
                .is_some_and(|head| head.contains("key <masked> is blocked")),
            "the plain secret is replaced by the mask marker in an HTML body"
        );
    }

    #[test]
    fn upstream_error_summary_masks_a_secret_the_body_spells_as_unicode_escapes() {
        // `\u0041` decodes to `A`: a body may spell any character of the
        // secret as a `\uXXXX` escape, in either hex case. The body is
        // written by hand because serde_json never escapes a plain ASCII
        // character.
        let secret = "Ab1";
        let body = bytes::Bytes::from_static(
            br#"{"error":{"message":"key \u0041b1 rejected","type":"invalid_request_error","code":"\u0041b1"}}"#,
        );
        let error = UpstreamError::BadRequest {
            status: http::StatusCode::BAD_REQUEST,
            body,
        };
        let summary = summary_of(&error, secret);
        assert_no_secret_form(
            &summary,
            &[("plain", secret), ("unicode-escape", "\\u0041b1")],
            "unicode-escaped body",
        );
        assert_eq!(summary.code.as_deref(), Some("<masked>"));
        assert_eq!(
            summary.body_head.as_deref(),
            Some(
                r#"{"error":{"message":"key <masked> rejected","type":"invalid_request_error","code":"<masked>"}}"#
            )
        );
    }

    #[test]
    fn upstream_error_summary_masking_stays_inside_the_summary() {
        // Masking rewrites the summary only: the error the caller holds,
        // and so the raw body it can still read, keeps its text.
        let secret = "opaque\\token-RED";
        let error = echoing_error(secret);
        let escaped = json_escaped(secret);
        let _summary = summary_of(&error, secret);
        let raw = String::from_utf8_lossy(raw_body(&error));
        assert!(
            raw.contains(&escaped) && !raw.contains("<masked>"),
            "the raw body is left as it was, escaped spelling included"
        );

        // The head stays bounded, and a secret that crosses the end of the
        // head is masked in what the head shows of it.
        let long = "Abc123-RED-".repeat(30);
        let summary = summary_of(&echoing_error(&long), &long);
        let head = summary.body_head.as_deref().unwrap_or_default();
        assert!(head.chars().count() <= UPSTREAM_ERROR_BODY_HEAD_CHARS);
        assert!(
            !head.contains("Abc123-RED"),
            "secret form present in the long-secret head"
        );
    }

    #[test]
    fn records_append_one_json_line_each() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        let log = RequestLog::open(&path).unwrap();
        for i in 0..3 {
            log.record(&RequestRecord {
                ts_ms: now_ms(),
                request_id: "req-1",
                model: "shared",
                deployment: Some("dep"),
                provider: Some("openai_compat"),
                upstream_model: Some("upstream"),
                client_key: Some("key_ab12"),
                image_count: 2,
                upstream_request_id: Some("msg_01Xy"),
                attempts: i + 1,
                legs: vec![
                    AttemptLeg {
                        deployment: "dep-a".into(),
                        provider: "openai_compat".into(),
                        upstream_model: "upstream".into(),
                        outcome: "rate_limited",
                        status: None,
                        error_detail: None,
                        error_summary: None,
                    },
                    AttemptLeg {
                        deployment: "dep".into(),
                        provider: "openai_compat".into(),
                        upstream_model: "upstream".into(),
                        outcome: "routed",
                        status: None,
                        error_detail: None,
                        error_summary: None,
                    },
                ],
                latency_ms: 42,
                outcome: "routed",
                error_kind: None,
                last_upstream_error_kind: None,
                build_error: None,
                candidate_selection: None,
                usage: None,
                quota_remaining: Some(QuotaRemaining {
                    rpm: Some(9),
                    concurrent: None,
                }),
            });
        }
        drop(log);
        let lines: Vec<_> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines.len(), 3);
        for (i, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(parsed["attempts"], i + 1);
            assert_eq!(parsed["outcome"], "routed");
            assert_eq!(parsed["quota_remaining"]["rpm"], 9);
            assert!(parsed.get("error_kind").is_none());
            assert_eq!(
                parsed["legs"],
                serde_json::json!([
                    {"deployment": "dep-a", "provider": "openai_compat", "upstream_model": "upstream", "outcome": "rate_limited"},
                    {"deployment": "dep", "provider": "openai_compat", "upstream_model": "upstream", "outcome": "routed"},
                ])
            );
        }
    }

    #[test]
    fn anthropic_input_tokens_mean_the_same_for_every_client_format() {
        // One Anthropic upstream usage, as a Messages client receives it and
        // as the Chat Completions conversion hands it to a chat client.
        let native = usage_from_body(
            br#"{"usage":{"input_tokens":10,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":4}}"#,
        );
        let converted = usage_from_body(
            br#"{"usage":{"prompt_tokens":15,"completion_tokens":4,"total_tokens":19,"prompt_tokens_details":{"cached_tokens":2},"cache_creation_input_tokens":3}}"#,
        );
        let expected = serde_json::json!({
            "input_tokens": 15,
            "output_tokens": 4,
            "cached_input_tokens": 2,
            "cache_creation_input_tokens": 3,
        });
        assert_eq!(serde_json::to_value(native).unwrap(), expected);
        assert_eq!(serde_json::to_value(converted).unwrap(), expected);
    }

    #[test]
    fn failure_records_keep_nullable_fields_absent() {
        let dir = tempfile::tempdir().unwrap();
        let log = RequestLog::open(&dir.path().join("requests.jsonl")).unwrap();
        log.record(&RequestRecord {
            ts_ms: now_ms(),
            request_id: "req-2",
            model: "shared",
            deployment: None,
            provider: None,
            upstream_model: None,
            client_key: None,
            image_count: 0,
            upstream_request_id: None,
            attempts: 4,
            legs: Vec::new(),
            latency_ms: 1000,
            outcome: "error",
            error_kind: Some("rate_limited"),
            last_upstream_error_kind: None,
            build_error: None,
            candidate_selection: None,
            usage: None,
            quota_remaining: None,
        });
        drop(log);
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("requests.jsonl")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["error_kind"], "rate_limited");
        assert!(parsed.get("deployment").is_none());
        assert!(parsed.get("quota_remaining").is_none());
        assert!(parsed.get("client_key").is_none());
        assert!(parsed.get("upstream_request_id").is_none());
        assert_eq!(parsed["image_count"], 0);
    }

    #[test]
    fn saturated_queue_drops_records_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        let gate = Arc::new(Barrier::new(2));
        let log = Arc::new(RequestLog::open_gated(&path, gate.clone()).unwrap());
        let record = |request_id: &'static str| RequestRecord {
            ts_ms: now_ms(),
            request_id,
            model: "shared",
            deployment: None,
            provider: None,
            upstream_model: None,
            client_key: None,
            image_count: 0,
            upstream_request_id: None,
            attempts: 1,
            legs: Vec::new(),
            latency_ms: 1,
            outcome: "routed",
            error_kind: None,
            last_upstream_error_kind: None,
            build_error: None,
            candidate_selection: None,
            usage: None,
            quota_remaining: None,
        };
        // The writer is parked on the barrier, so these fill the bounded queue.
        for _ in 0..QUEUE_CAPACITY {
            log.record(&record("accepted"));
        }
        assert_eq!(log.dropped.load(Ordering::Relaxed), 0);
        // One more submission must return while the writer is still parked.
        let (done_tx, done_rx) = mpsc::channel();
        let overflow = thread::spawn({
            let log = Arc::clone(&log);
            move || {
                log.record(&record("overflow"));
                let _ = done_tx.send(());
            }
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("record() blocked on a full queue");
        overflow.join().unwrap();
        assert_eq!(log.dropped.load(Ordering::Relaxed), 1);
        gate.wait();
        drop(log);
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), QUEUE_CAPACITY);
        assert!(!body.contains("overflow"));
    }
}
