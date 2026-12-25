use crate::{messages, responses, sse};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use http::{
    header::{self, HeaderMap, HeaderName, HeaderValue},
    Method, Request, Response, StatusCode, Uri,
};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use llmux_types::{
    provider, AuthError, AuthMaterial, BoxStream, BuildError, ChatRequestField, CredentialSource,
    Deployment, GatewayRequest, GatewayResponse, InboundFormat, LimitObservation, ProviderAdapter,
    ProviderKind, SseEvent, Support, UpstreamError,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::Range,
    sync::Arc,
    time::{Duration, SystemTime},
};

const MAX_COMPLETE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Provider reset hints are authoritative and can span months; `quota_max`
/// in the cooldown policy applies the real bound. This cap only keeps the
/// f64 duration maths finite.
const MAX_RESET_HINT: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// Which rate-limit family a 429 belongs to, to pick the matching reset header.
enum Scope {
    Requests,
    Tokens,
    Unknown,
}

#[derive(Deserialize)]
struct RawChatMetadata<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(default)]
    stream: Option<bool>,
}

struct OpenAiChatMetadata<'a> {
    model: Cow<'a, str>,
    #[allow(dead_code)] // read by tests; production code only needs the model
    stream: bool,
}

/// Request fields the gateway reads before routing, parsed in one pass.
pub struct RequestMetadata<'a> {
    pub model: Cow<'a, str>,
    pub stream: bool,
    pub temperature: Option<&'a RawValue>,
    /// Bytes of strings and object keys in prompt fields, excluding `data:` URLs.
    pub prompt_bytes: u64,
    /// The output limit the inbound format forwards: Responses `max_output_tokens`,
    /// Chat `max_completion_tokens` else `max_tokens`, Anthropic `max_tokens`.
    pub max_output_tokens: Option<u32>,
    /// The caller explicitly asked for JSON or schema-shaped output.
    pub structured_output: bool,
    pub has_gateway_routing_fields: bool,
}

#[derive(Deserialize)]
struct RawRequestMetadata<'a, M> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default, borrow)]
    temperature: Option<&'a RawValue>,
    #[serde(default, borrow)]
    max_completion_tokens: Option<&'a RawValue>,
    #[serde(default, borrow)]
    max_tokens: Option<&'a RawValue>,
    #[serde(default, borrow)]
    max_output_tokens: Option<&'a RawValue>,
    #[serde(default, borrow)]
    response_format: Option<&'a RawValue>,
    #[serde(default, borrow)]
    text: Option<&'a RawValue>,
    #[serde(default)]
    messages: M,
    #[serde(default)]
    input: TextBytes,
    #[serde(default)]
    instructions: TextBytes,
    #[serde(default)]
    system: TextBytes,
    #[serde(default)]
    tools: TextBytes,
    #[serde(default, deserialize_with = "field_present")]
    min_discount_percent: bool,
    #[serde(default, deserialize_with = "field_present")]
    zdr: bool,
    #[serde(default, deserialize_with = "field_present")]
    ranking: bool,
}

fn field_present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

fn structured_type(value: &serde_json::Value) -> bool {
    matches!(
        value.get("type").and_then(serde_json::Value::as_str),
        Some("json_object" | "json_schema")
    )
}

fn raw_structured_type(raw: Option<&RawValue>) -> bool {
    raw.and_then(|value| serde_json::from_str::<serde_json::Value>(value.get()).ok())
        .is_some_and(|value| structured_type(&value))
}

fn raw_responses_structured_type(raw: Option<&RawValue>) -> bool {
    raw.and_then(|value| serde_json::from_str::<serde_json::Value>(value.get()).ok())
        .and_then(|value| value.get("format").cloned())
        .is_some_and(|format| structured_type(&format))
}

impl<'a> RequestMetadata<'a> {
    pub fn parse(body: &'a [u8], format: InboundFormat) -> Result<Self, BuildError> {
        if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(BuildError::InvalidBody);
        }
        if format == InboundFormat::AnthropicMessages {
            Self::parse_with::<NativeMessagesText>(body, format)
        } else {
            Self::parse_with::<TextBytes>(body, format)
        }
    }

    fn parse_with<M: Deserialize<'a> + Default + Into<TextBytes>>(
        body: &'a [u8],
        format: InboundFormat,
    ) -> Result<Self, BuildError> {
        let raw: RawRequestMetadata<'_, M> =
            serde_json::from_slice(body).map_err(|_| BuildError::InvalidBody)?;
        let model = serde_json::from_str::<BorrowedModel<'_>>(raw.model.get())
            .map_err(|_| BuildError::InvalidBody)?
            .0;
        if model.is_empty() {
            return Err(BuildError::InvalidBody);
        }
        let tokens = |value: Option<&RawValue>| value.and_then(|v| v.get().parse::<u32>().ok());
        let structured_output =
            raw_structured_type(raw.response_format) || raw_responses_structured_type(raw.text);
        Ok(Self {
            model,
            stream: raw.stream.unwrap_or_default(),
            temperature: raw.temperature,
            prompt_bytes: [
                raw.messages.into(),
                raw.input,
                raw.instructions,
                raw.system,
                raw.tools,
            ]
            .iter()
            .map(|text| text.0)
            .sum(),
            max_output_tokens: match format {
                InboundFormat::OpenAiResponses => tokens(raw.max_output_tokens),
                InboundFormat::OpenAiChat => {
                    tokens(raw.max_completion_tokens).or_else(|| tokens(raw.max_tokens))
                }
                InboundFormat::AnthropicMessages => tokens(raw.max_tokens),
            },
            structured_output,
            has_gateway_routing_fields: raw.min_discount_percent || raw.zdr || raw.ranking,
        })
    }
}

#[derive(Default)]
struct NativeMessagesText(TextBytes);

impl From<NativeMessagesText> for TextBytes {
    fn from(value: NativeMessagesText) -> Self {
        value.0
    }
}

impl<'de> Deserialize<'de> for NativeMessagesText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let bytes = if let Ok(messages) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) {
            messages.into_iter().try_fold(0, |sum, message| {
                native_message_bytes(message).map(|n| sum + n)
            })
        } else {
            text_bytes(raw)
        };
        bytes
            .map(|bytes| Self(TextBytes(bytes)))
            .map_err(serde::de::Error::custom)
    }
}

type RawFields<'a> = BTreeMap<String, &'a RawValue>;

fn text_bytes(raw: &RawValue) -> serde_json::Result<u64> {
    serde_json::from_str::<TextBytes>(raw.get()).map(|value| value.0)
}

fn field_is(fields: &RawFields<'_>, key: &str, expected: &str) -> bool {
    fields
        .get(key)
        .and_then(|value| serde_json::from_str::<Cow<'_, str>>(value.get()).ok())
        .is_some_and(|value| value == expected)
}

pub(crate) fn native_message_bytes(raw: &RawValue) -> serde_json::Result<u64> {
    let Ok(message) = serde_json::from_str::<RawFields<'_>>(raw.get()) else {
        return text_bytes(raw);
    };
    message.into_iter().try_fold(0, |sum, (key, value)| {
        let bytes = if key == "content" {
            native_content_bytes(value, true)?
        } else {
            text_bytes(value)?
        };
        Ok(sum + key.len() as u64 + bytes)
    })
}

fn native_content_bytes(raw: &RawValue, allow_tool_result: bool) -> serde_json::Result<u64> {
    let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
        return text_bytes(raw);
    };
    blocks.into_iter().try_fold(0, |sum, block| {
        native_block_bytes(block, allow_tool_result).map(|n| sum + n)
    })
}

fn native_block_bytes(raw: &RawValue, allow_tool_result: bool) -> serde_json::Result<u64> {
    let Ok(block) = serde_json::from_str::<RawFields<'_>>(raw.get()) else {
        return text_bytes(raw);
    };
    if allow_tool_result && field_is(&block, "type", "tool_result") {
        return block.into_iter().try_fold(0, |sum, (key, value)| {
            let bytes = if key == "content" {
                native_content_bytes(value, false)?
            } else {
                text_bytes(value)?
            };
            Ok(sum + key.len() as u64 + bytes)
        });
    }
    if !(field_is(&block, "type", "image") || field_is(&block, "type", "document")) {
        return text_bytes(raw);
    }
    let Some(source) = block
        .get("source")
        .and_then(|raw| serde_json::from_str::<RawFields<'_>>(raw.get()).ok())
        .filter(|source| field_is(source, "type", "base64"))
    else {
        return text_bytes(raw);
    };
    let source_bytes = source.into_iter().try_fold(0, |sum, (key, value)| {
        Ok::<_, serde_json::Error>(
            sum + key.len() as u64 + if key == "data" { 0 } else { text_bytes(value)? },
        )
    })?;
    block.into_iter().try_fold(0, |sum, (key, value)| {
        Ok(sum
            + key.len() as u64
            + if key == "source" {
                source_bytes
            } else {
                text_bytes(value)?
            })
    })
}

fn is_base64_data_url(text: &str) -> bool {
    text.strip_prefix("data:")
        .and_then(|rest| rest.split_once(',').map(|(media, _)| media))
        .is_some_and(|media| media.len() < 256 && media.ends_with(";base64"))
}

/// Sums string and key lengths of any JSON value without allocating.
#[derive(Default)]
pub(crate) struct TextBytes(pub(crate) u64);

impl<'de> Deserialize<'de> for TextBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = TextBytes;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E>(self, v: &str) -> Result<TextBytes, E> {
                Ok(TextBytes(if is_base64_data_url(v) {
                    0
                } else {
                    v.len() as u64
                }))
            }

            fn visit_bool<E>(self, _: bool) -> Result<TextBytes, E> {
                Ok(TextBytes(0))
            }

            fn visit_i64<E>(self, _: i64) -> Result<TextBytes, E> {
                Ok(TextBytes(0))
            }

            fn visit_u64<E>(self, _: u64) -> Result<TextBytes, E> {
                Ok(TextBytes(0))
            }

            fn visit_f64<E>(self, _: f64) -> Result<TextBytes, E> {
                Ok(TextBytes(0))
            }

            fn visit_unit<E>(self) -> Result<TextBytes, E> {
                Ok(TextBytes(0))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<TextBytes, A::Error> {
                let mut total = 0;
                while let Some(TextBytes(n)) = seq.next_element()? {
                    total += n;
                }
                Ok(TextBytes(total))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<TextBytes, A::Error> {
                let mut total = 0;
                while let Some((TextBytes(k), TextBytes(v))) = map.next_entry()? {
                    total += k + v;
                }
                Ok(TextBytes(total))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl<'a> OpenAiChatMetadata<'a> {
    #[cfg(test)]
    fn parse(body: &'a [u8]) -> Result<Self, BuildError> {
        Self::parse_with_range(body).map(|(metadata, _)| metadata)
    }

    fn parse_with_range(body: &'a [u8]) -> Result<(Self, Range<usize>), BuildError> {
        if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(BuildError::InvalidBody);
        }
        let raw: RawChatMetadata<'_> =
            serde_json::from_slice(body).map_err(|_| BuildError::InvalidBody)?;
        let value = raw.model.get();
        let start = value.as_ptr() as usize - body.as_ptr() as usize;
        let model = serde_json::from_str::<BorrowedModel<'_>>(value)
            .map_err(|_| BuildError::InvalidBody)?
            .0;
        if model.is_empty() {
            return Err(BuildError::InvalidBody);
        }
        Ok((
            Self {
                model,
                stream: raw.stream.unwrap_or_default(),
            },
            start..start + value.len(),
        ))
    }
}

#[derive(Deserialize)]
struct BorrowedModel<'a>(#[serde(borrow)] Cow<'a, str>);

pub(crate) fn rewrite_model(body: &Bytes, model: &str) -> Result<Bytes, BuildError> {
    let (metadata, range) = OpenAiChatMetadata::parse_with_range(body)?;
    if metadata.model == model {
        return Ok(body.clone());
    }
    let replacement = serde_json::to_string(model).map_err(|_| BuildError::InvalidBody)?;
    let mut rewritten = BytesMut::with_capacity(body.len() - range.len() + replacement.len());
    rewritten.extend_from_slice(&body[..range.start]);
    rewritten.extend_from_slice(replacement.as_bytes());
    rewritten.extend_from_slice(&body[range.end..]);
    Ok(rewritten.freeze())
}

/// Client-controlled spend knobs — paid model fallbacks (`models`), billed
/// addons (`plugins`, `web_search_options`), provider/tier overrides
/// (`provider`, `service_tier`) and fallback routing (`route`, the whole
/// nested `extra_body` object) — can cost money even when the rewritten
/// `model` is free, so every leg that spends no money (free, included and
/// owned-subscription) drops them on top of the deployment's configured
/// strips. An owned subscription is flat-rate capacity reached by free-only
/// keys and an included leg is already paid for by its plan; these knobs
/// would spend outside either.
const FREE_STRIP_FIELDS: &[ChatRequestField] = &[
    ChatRequestField::Models,
    ChatRequestField::Plugins,
    ChatRequestField::Provider,
    ChatRequestField::ServiceTier,
    ChatRequestField::WebSearchOptions,
    ChatRequestField::ExtraBody,
    ChatRequestField::Route,
];

fn strip_fields(dep: &Deployment) -> Cow<'_, [ChatRequestField]> {
    if dep.billing.spends_money() {
        return Cow::Borrowed(&dep.strip_request_fields[..]);
    }
    let mut strip = dep.strip_request_fields.to_vec();
    for field in FREE_STRIP_FIELDS {
        if !strip.contains(field) {
            strip.push(*field);
        }
    }
    Cow::Owned(strip)
}

pub(crate) fn strip_request_fields(
    body: Bytes,
    strip: &[ChatRequestField],
) -> Result<Bytes, BuildError> {
    if strip.is_empty() {
        return Ok(body);
    }
    let mut fields: RawFields<'_> =
        serde_json::from_slice(&body).map_err(|_| BuildError::InvalidBody)?;
    let mut changed = false;
    let mut reasoning = None;
    for field in strip {
        let key = match field {
            ChatRequestField::Seed => "seed",
            ChatRequestField::User => "user",
            ChatRequestField::SafetyIdentifier => "safety_identifier",
            ChatRequestField::Logprobs => "logprobs",
            ChatRequestField::TopLogprobs => "top_logprobs",
            ChatRequestField::Temperature => "temperature",
            ChatRequestField::TopP => "top_p",
            ChatRequestField::TopK => "top_k",
            ChatRequestField::Models => "models",
            ChatRequestField::Plugins => "plugins",
            ChatRequestField::Provider => "provider",
            ChatRequestField::ServiceTier => "service_tier",
            ChatRequestField::WebSearchOptions => "web_search_options",
            ChatRequestField::ExtraBody => "extra_body",
            ChatRequestField::Route => "route",
            ChatRequestField::ReasoningEffort => {
                if let Some(mut object) = fields
                    .get("reasoning")
                    .and_then(|value| serde_json::from_str::<RawFields<'_>>(value.get()).ok())
                {
                    if object.remove("effort").is_some() {
                        fields.remove("reasoning");
                        changed = true;
                        if !object.is_empty() {
                            reasoning = Some(
                                serde_json::value::to_raw_value(&object)
                                    .map_err(|_| BuildError::InvalidBody)?,
                            );
                        }
                    }
                }
                continue;
            }
        };
        changed |= fields.remove(key).is_some();
    }
    if let Some(value) = &reasoning {
        fields.insert("reasoning".into(), value.as_ref());
    }
    if changed {
        serde_json::to_vec(&fields)
            .map(Bytes::from)
            .map_err(|_| BuildError::InvalidBody)
    } else {
        Ok(body)
    }
}

pub struct StaticKey(AuthMaterial);

impl StaticKey {
    pub fn bearer(key: &str) -> Result<Self, BuildError> {
        Self::header(header::AUTHORIZATION, &format!("Bearer {key}"))
    }

    /// Sends `value` verbatim in `name`, e.g. Anthropic's `x-api-key`.
    pub fn header(name: HeaderName, value: &str) -> Result<Self, BuildError> {
        reject_unresolved_secret_reference(value)?;
        let mut value = HeaderValue::from_str(value).map_err(|_| BuildError::InvalidAuth)?;
        value.set_sensitive(true);
        Ok(Self(AuthMaterial::Header { name, value }))
    }
}

#[async_trait]
impl CredentialSource for StaticKey {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        Ok(self.0.clone())
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        Err(AuthError::RefreshFailed)
    }
}

pub struct OpenAiCompat {
    kind: ProviderKind,
    /// Tracks a client version the provider insists on (DeepAI Code's lane
    /// header). `None` for every other OpenAI-compatible provider.
    version_tracker: Option<Arc<dyn llmux_types::ClientVersionTracker>>,
}

impl OpenAiCompat {
    pub fn new(kind: impl Into<Arc<str>>) -> Self {
        Self {
            kind: ProviderKind(kind.into()),
            version_tracker: None,
        }
    }

    /// The same adapter, stamping the tracker's observed value under the
    /// tracker's header on every request in place of the deployment's own
    /// value for that header.
    pub fn with_version_tracker(
        kind: impl Into<Arc<str>>,
        tracker: Arc<dyn llmux_types::ClientVersionTracker>,
    ) -> Self {
        Self {
            kind: ProviderKind(kind.into()),
            version_tracker: Some(tracker),
        }
    }

    fn forwards_end_user(&self) -> bool {
        matches!(
            self.kind.0.as_ref(),
            provider::OPENAI | provider::OPENAI_COMPAT
        )
    }
}

fn apply_user_field(body: Bytes, user: &str) -> Result<Bytes, BuildError> {
    let mut value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| BuildError::InvalidBody)?;
    value
        .as_object_mut()
        .ok_or(BuildError::InvalidBody)?
        .insert("user".into(), serde_json::json!(user));
    serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|_| BuildError::InvalidBody)
}

/// `base` joined with an endpoint suffix like `/chat/completions`.
pub(crate) fn endpoint_uri(base: &Uri, suffix: &str) -> Result<Uri, BuildError> {
    let mut parts = base.clone().into_parts();
    let path = format!("{}{}", base.path().trim_end_matches('/'), suffix);
    parts.path_and_query = Some(path.parse()?);
    Uri::from_parts(parts).map_err(|err| BuildError::InvalidRequest(err.into()))
}

/// Insert the credential's headers: `bearer_name: <prefix><token>` for Bearer,
/// the stored name/value for Header and Headers, nothing for None.
pub(crate) fn apply_auth(
    headers: &mut HeaderMap,
    auth: &AuthMaterial,
    bearer_name: HeaderName,
    bearer_prefix: &str,
) -> Result<(), BuildError> {
    match auth {
        AuthMaterial::Bearer(token) => {
            reject_unresolved_secret_reference(token)?;
            let mut value = HeaderValue::from_str(&format!("{bearer_prefix}{token}"))
                .map_err(|_| BuildError::InvalidAuth)?;
            value.set_sensitive(true);
            headers.insert(bearer_name, value);
        }
        AuthMaterial::Header { name, value } => {
            if let Ok(text) = value.to_str() {
                reject_unresolved_secret_reference(text)?;
            }
            let mut value = value.clone();
            value.set_sensitive(true);
            headers.insert(name.clone(), value);
        }
        // Values keep the sensitivity the credential source marked them with:
        // a token is sensitive, a timestamp or signature over public client
        // identifiers is not.
        AuthMaterial::Headers(list) => {
            for (name, value) in list {
                headers.insert(name.clone(), value.clone());
            }
        }
        AuthMaterial::None => {}
    }
    Ok(())
}

/// Refuses a credential that still looks like a config secret reference
/// (`file:/path`, `env:NAME`) instead of a resolved secret. The config
/// loader resolves those references; a value that reaches an Authorization
/// or api-key header unresolved is a configuration error, and sending it
/// would surface upstream as a misleading 401. A `Bearer ` prefix is
/// tolerated so the check also covers a pre-formatted header value.
pub(crate) fn reject_unresolved_secret_reference(value: &str) -> Result<(), BuildError> {
    let trimmed = value.trim_start();
    // The scheme is matched without regard to case or to the whitespace
    // after it: `BEARER  file:/x` and `Bearer\tfile:/x` must not slip past
    // a check that only strips the one usual spelling.
    let after_scheme = trimmed
        .get(..6)
        .filter(|head| head.eq_ignore_ascii_case("bearer"))
        .map(|_| &trimmed[6..])
        .unwrap_or(trimmed)
        .trim_start();
    let lower = after_scheme.to_ascii_lowercase();
    if lower.starts_with("file:") || lower.starts_with("env:") {
        return Err(BuildError::InvalidAuth);
    }
    Ok(())
}

/// OpenAI-family rate-limit header names.
pub(crate) const LIMIT_REMAINING_REQUESTS: &str = "x-ratelimit-remaining-requests";
pub(crate) const LIMIT_REMAINING_TOKENS: &str = "x-ratelimit-remaining-tokens";
pub(crate) const LIMIT_RESET_REQUESTS: &str = "x-ratelimit-reset-requests";
pub(crate) const LIMIT_RESET_TOKENS: &str = "x-ratelimit-reset-tokens";
/// IETF-style single-window names (AI Horde). `reset` arrives as unix-epoch
/// seconds; `x-ratelimit-limit` names the window size and is not consumed today.
const GENERIC_REMAINING: &str = "x-ratelimit-remaining";
const GENERIC_RESET: &str = "x-ratelimit-reset";

/// Fixed codes the Alibaba Model Studio error-code reference documents for
/// HTTP 400 responses. Input spelling must match exactly; unknown, missing,
/// malformed, or oversized values collapse to `unknown` rather than entering
/// the log.
fn documented_dashscope_400_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_format" => "invalid_format",
        "invalid_sampling_config" => "invalid_sampling_config",
        "invalid_request" => "invalid_request",
        "context_length_exceeded" => "context_length_exceeded",
        "InvalidParameter" => "InvalidParameter",
        "InternalError.Algo.InvalidParameter" => "InternalError.Algo.InvalidParameter",
        "invalid_request_error" => "invalid_request_error",
        "InvalidParameter.NotSupportEnableThinking" => "InvalidParameter.NotSupportEnableThinking",
        "invalid_value" => "invalid_value",
        "BadRequest.EmptyInput" => "BadRequest.EmptyInput",
        "BadRequest.EmptyParameters" => "BadRequest.EmptyParameters",
        "BadRequest.EmptyModel" => "BadRequest.EmptyModel",
        "BadRequest.IllegalInput" => "BadRequest.IllegalInput",
        _ => return None,
    })
}

/// Which documented error-code table applies to a deployment's host. The table
/// decides which structured field carries the code and which values are
/// recognized; a host outside this list gets no code rather than a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentedErrorTable {
    /// Alibaba Model Studio OpenAI-compatible endpoint (`error.code`).
    DashScope,
    /// Groq (`error.type`), which publishes `invalid_request_error` and no
    /// request-level `code`.
    Groq,
    /// Dahl inference (`error.type`), same documented shape as Groq.
    Dahl,
    /// DeepSeek's official host (`error.type`).
    DeepSeek,
    /// Numes (`error.code`, `not_found` on 404 when no endpoint serves the model).
    Numes,
}

fn documented_error_table(dep: &Deployment) -> Option<DocumentedErrorTable> {
    if dashscope_openai_compatible_path(dep) {
        return Some(DocumentedErrorTable::DashScope);
    }
    let host = dep.base_url.host()?;
    Some(match host {
        "api.groq.com" => DocumentedErrorTable::Groq,
        "inference.dahl.global" => DocumentedErrorTable::Dahl,
        "api.deepseek.com" => DocumentedErrorTable::DeepSeek,
        "api.numes.ai" => DocumentedErrorTable::Numes,
        _ => return None,
    })
}

/// The documented request-level codes for a table. These are the fixed values
/// each provider's error reference publishes; everything else is `unknown`.
fn documented_code_for(table: DocumentedErrorTable, code: &str) -> Option<&'static str> {
    match table {
        DocumentedErrorTable::DashScope => documented_dashscope_400_code(code),
        DocumentedErrorTable::Groq | DocumentedErrorTable::Dahl => {
            documented_openai_style_type_code(code)
        }
        DocumentedErrorTable::DeepSeek => documented_deepseek_code(code),
        DocumentedErrorTable::Numes => documented_numes_code(code),
    }
}

/// `error.type` values Groq's and Dahl's error references publish. Both send
/// the machine-readable kind in `type`; a request-level `code` is not part of
/// their documented 400 shape, so only `type` is read for them.
fn documented_openai_style_type_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_request_error" => "invalid_request_error",
        "validation_error" => "validation_error",
        _ => return None,
    })
}

/// DeepSeek error codes published on its official host.
fn documented_deepseek_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_request_error" => "invalid_request_error",
        "invalid_format" => "invalid_format",
        "model_not_found" => "model_not_found",
        "content_filter" => "content_filter",
        _ => return None,
    })
}

/// Numes documents `not_found` (404, no endpoint serves the model) and the
/// OpenAI-style request kinds.
fn documented_numes_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "not_found" => "not_found",
        "invalid_request_error" => "invalid_request_error",
        _ => return None,
    })
}

fn dashscope_openai_compatible_path(dep: &Deployment) -> bool {
    let path = dep.base_url.path().trim_end_matches('/');
    if !(path == "/compatible-mode/v1" || path.ends_with("/compatible-mode/v1")) {
        return false;
    }
    let Some(host) = dep.base_url.host() else {
        return false;
    };
    if matches!(
        host,
        "dashscope-intl.aliyuncs.com" | "dashscope.aliyuncs.com"
    ) {
        return true;
    }
    // Loopback acceptance is a test-only affordance: it lets the full request-log
    // wiring be exercised against a local fixture. It is compiled out of
    // production builds (the `test-dashscope-loopback` feature is enabled only by
    // test/dev builds), so a real non-DashScope local provider never gets a
    // DashScope error code attached to its attempts.
    #[cfg(feature = "test-dashscope-loopback")]
    {
        matches!(host, "localhost" | "127.0.0.1" | "::1")
    }
    #[cfg(not(feature = "test-dashscope-loopback"))]
    {
        false
    }
}

/// Extracts only the allowlisted structured code for a documented provider's
/// HTTP 400/404. The return value is always present for that host/status pair:
/// absence of evidence is itself recorded as the bounded `unknown` marker.
fn documented_provider_error_code(dep: &Deployment, error: &UpstreamError) -> Option<&'static str> {
    let table = documented_error_table(dep)?;
    let (status, body) = match error {
        UpstreamError::BadRequest { status, body }
        | UpstreamError::ModelNotFound { status, body }
        | UpstreamError::ProviderRejected { status, body } => (status, body),
        _ => return None,
    };
    if !matches!(*status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
        return None;
    }
    const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
    const MAX_CODE_BYTES: usize = 128;
    let read_code = |value: &serde_json::Value| -> Option<String> {
        let error = value.get("error")?;
        let raw = match table {
            // DashScope and Numes document `code`; a body that carries the
            // documented value in `type` instead (OpenAI-compatible shape)
            // is read too, so a request-level code is never mistaken for an
            // undocumented refusal.
            DocumentedErrorTable::DashScope | DocumentedErrorTable::Numes => error
                .get("code")
                .filter(|code| code.is_string())
                .or_else(|| error.get("type")),
            // Groq, Dahl and DeepSeek document the kind in `type`. A body
            // that also carries an undocumented `code` must not hide it, so
            // the documented field is read first and `code` only as the
            // fallback (DeepSeek repeats the kind in both).
            DocumentedErrorTable::Groq
            | DocumentedErrorTable::Dahl
            | DocumentedErrorTable::DeepSeek => error
                .get("type")
                .filter(|kind| kind.is_string())
                .or_else(|| error.get("code")),
        };
        raw.and_then(serde_json::Value::as_str).map(str::to_owned)
    };
    let code = (body.len() <= MAX_ERROR_BODY_BYTES)
        .then(|| serde_json::from_slice::<serde_json::Value>(body).ok())
        .flatten()
        .and_then(|value| read_code(&value))
        .filter(|code| {
            code.len() <= MAX_CODE_BYTES
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        });
    Some(
        code.as_deref()
            .and_then(|code| documented_code_for(table, code))
            .unwrap_or("unknown"),
    )
}

/// Split a 400 into "the buyer's request is wrong" and "this deployment
/// refuses the request". A host with a documented error table (see
/// [`documented_error_table`]) decides by code: a documented request-level
/// code (`invalid_request_error`, `InvalidParameter`, …) is the buyer's and
/// ends the request; any other 400 on that host is the deployment's own
/// refusal, so the next candidate is tried. A host without a table keeps
/// its 400 terminal, as before: an unknown provider's 400 may well be the
/// buyer's, and failing over on it would hide a real defect.
fn refine_rejection(dep: &Deployment, error: UpstreamError) -> UpstreamError {
    let UpstreamError::BadRequest { status, body } = &error else {
        return error;
    };
    if *status != StatusCode::BAD_REQUEST || documented_error_table(dep).is_none() {
        return error;
    }
    match documented_provider_error_code(dep, &error) {
        // The table knows this code: a request-level defect the buyer must fix.
        Some(code) if code != "unknown" => error,
        _ => UpstreamError::ProviderRejected {
            status: *status,
            body: body.clone(),
        },
    }
}

#[async_trait]
impl ProviderAdapter for OpenAiCompat {
    fn kind(&self) -> &ProviderKind {
        &self.kind
    }

    fn version_tracker(&self) -> Option<Arc<dyn llmux_types::ClientVersionTracker>> {
        self.version_tracker.clone()
    }

    fn with_version_tracker(
        self: Arc<Self>,
        tracker: Arc<dyn llmux_types::ClientVersionTracker>,
    ) -> Arc<dyn ProviderAdapter> {
        Arc::new(Self::with_version_tracker(self.kind.0.clone(), tracker))
    }

    fn supports(&self, inbound: InboundFormat) -> Support {
        match inbound {
            InboundFormat::OpenAiChat => Support::Passthrough,
            InboundFormat::OpenAiResponses | InboundFormat::AnthropicMessages => Support::Convert,
        }
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError> {
        if self.supports(req.format) == Support::No {
            return Err(BuildError::UnsupportedFormat);
        }
        let body = match req.format {
            InboundFormat::OpenAiResponses => {
                responses::request(&req.body, crate::upstream_model(req, dep))?
            }
            InboundFormat::AnthropicMessages => {
                messages::request(&req.body, crate::upstream_model(req, dep))?
            }
            InboundFormat::OpenAiChat => rewrite_model(&req.body, crate::upstream_model(req, dep))?,
        };
        let body = if self.forwards_end_user() {
            match req.end_user.as_deref() {
                Some(user) => apply_user_field(body, user)?,
                None => body,
            }
        } else {
            body
        };
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(endpoint_uri(&dep.base_url, "/chat/completions")?)
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::ACCEPT,
                if req.stream {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .body(strip_request_fields(body, &strip_fields(dep))?)?;

        request.headers_mut().extend(dep.headers.clone());
        llmux_types::default_user_agent(request.headers_mut());
        // The tracked client version, when one is observed, is the value the
        // provider currently accepts; the deployment header is only the
        // fallback for a tracker that has never seen a value.
        if let Some(tracker) = self.version_tracker.as_ref() {
            if let Some(value) = tracker.current() {
                if let (Ok(name), Ok(value)) = (
                    http::header::HeaderName::from_bytes(tracker.header().as_bytes()),
                    HeaderValue::from_str(&value),
                ) {
                    request.headers_mut().insert(name, value);
                }
            }
            // The check-in and proof headers, when a check-in state exists.
            // The slot is wired; the values come from the check-in procedure
            // once it is analysed, so an empty list adds nothing.
            for (name, value) in tracker.checkin_headers() {
                if let (Ok(name), Ok(value)) = (
                    http::header::HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(&value),
                ) {
                    request.headers_mut().insert(name, value);
                }
            }
        }
        apply_auth(
            request.headers_mut(),
            auth,
            header::AUTHORIZATION,
            "Bearer ",
        )?;
        Ok(request)
    }

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        resp: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError> {
        let (parts, body) = resp.into_parts();
        let status = parts.status;
        if !status.is_success() {
            let body = collect_error(body).await;
            return Err(refine_rejection(
                dep,
                classify_error(status, &parts.headers, body, SystemTime::now()),
            ));
        }

        if req.stream {
            let is_sse = sse::is_event_stream(&parts.headers);
            if !is_sse {
                // The upstream answered 200; this is the gateway's own
                // refusal, not an upstream 5xx, so it is not a 502 the
                // free leg's 5xx park would count.
                return Err(UpstreamError::NonSseStream);
            }
            let stream = without_stream_errors(parts.headers.clone(), sse::decode(body));
            if req.format == InboundFormat::AnthropicMessages {
                return Ok(GatewayResponse::Stream(messages::stream(stream)));
            }
            Ok(GatewayResponse::Stream(
                if req.format == InboundFormat::OpenAiResponses {
                    responses::stream(stream)
                } else if let Some(include_usage) = sse::requested_usage(&req.body) {
                    sse::with_chat_usage(stream, include_usage)
                } else {
                    stream
                },
            ))
        } else {
            let body = collect(body).await?;
            if let Some(error) = embedded_error(&body, &parts.headers, SystemTime::now(), None) {
                return Err(error);
            }
            let body = match req.format {
                InboundFormat::OpenAiResponses => {
                    responses::complete(&body).map_err(|()| bad_gateway())?
                }
                InboundFormat::AnthropicMessages => messages::complete(&body)?,
                InboundFormat::OpenAiChat => body,
            };
            let mut headers = parts.headers;
            if req.format != InboundFormat::OpenAiChat {
                headers.remove(header::CONTENT_LENGTH);
            }
            Ok(GatewayResponse::Complete {
                status,
                headers,
                body,
            })
        }
    }

    fn provider_error_code(&self, dep: &Deployment, error: &UpstreamError) -> Option<&'static str> {
        documented_provider_error_code(dep, error)
    }

    /// This adapter reports `DeploymentQuotaExhausted` only for a
    /// provider-structured code that names one upstream model's allowance
    /// (Alibaba's `AllocationQuota.FreeTierOnly`, DeepAI's `theos_insufficient`).
    /// That allowance belongs to the exact supply unit the route identity
    /// names, so every alias of it parks together. The scope is read from the
    /// route identity (`pins_upstream_model`) and this adapter's own provider
    /// kind, never from a provider, model or endpoint list.
    fn deployment_quota_parks_supply_unit(&self, dep: &Deployment) -> bool {
        dep.provider == self.kind && llmux_types::pins_upstream_model(dep)
    }

    fn observe_limits(&self, headers: &HeaderMap) -> Option<LimitObservation> {
        let count = |name| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u32>().ok())
        };
        let remaining_requests =
            count(LIMIT_REMAINING_REQUESTS).or_else(|| count(GENERIC_REMAINING));
        let remaining_tokens = count(LIMIT_REMAINING_TOKENS);
        let reset_requests = header_text(headers, LIMIT_RESET_REQUESTS)
            .and_then(parse_duration)
            .or_else(|| {
                header_text(headers, GENERIC_RESET)
                    .and_then(|value| parse_reset_value(value, SystemTime::now()))
            });
        let reset_tokens = header_text(headers, LIMIT_RESET_TOKENS).and_then(parse_duration);
        if remaining_requests.is_none()
            && remaining_tokens.is_none()
            && reset_requests.is_none()
            && reset_tokens.is_none()
        {
            return None;
        }
        Some(LimitObservation {
            remaining_requests,
            remaining_tokens,
            reset_requests,
            reset_tokens,
        })
    }
}

pub(crate) async fn collect(body: Incoming) -> Result<Bytes, UpstreamError> {
    Limited::new(body, MAX_COMPLETE_BYTES)
        .collect()
        .await
        .map(|buf| buf.to_bytes())
        .map_err(|_| bad_gateway())
}

pub(crate) async fn collect_error<B: hyper::body::Body<Data = Bytes> + Unpin>(
    mut body: B,
) -> Bytes {
    let mut bytes = BytesMut::new();
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    while bytes.len() < MAX_ERROR_BYTES {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    let len = data.len().min(MAX_ERROR_BYTES - bytes.len());
                    bytes.extend_from_slice(&data[..len]);
                }
            }
            _ => break,
        }
    }
    bytes.freeze()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn parse_duration(mut value: &str) -> Option<Duration> {
    let mut seconds = 0.0_f64;
    if value.is_empty() {
        return None;
    }
    while !value.is_empty() {
        let end = value.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let number = value[..end].parse::<f64>().ok()?;
        value = &value[end..];
        let (unit, scale) = if value.starts_with("ms") {
            (2, 0.001)
        } else {
            (
                1,
                match value.as_bytes().first()? {
                    b's' => 1.0,
                    b'm' => 60.0,
                    b'h' => 3600.0,
                    b'd' => 86400.0,
                    _ => return None,
                },
            )
        };
        seconds += number * scale;
        value = &value[unit..];
    }
    Some(Duration::from_secs_f64(
        seconds.min(MAX_RESET_HINT.as_secs_f64()),
    ))
}

/// Generic `x-ratelimit-reset` value: a plain integer at or above the epoch
/// bound is a unix timestamp (AI Horde); below it the integer is
/// delta-seconds, and non-integer values use the duration grammar.
fn parse_reset_value(value: &str, now: SystemTime) -> Option<Duration> {
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        let secs: u64 = value.parse().ok()?;
        let wait = if secs >= 1_000_000_000 {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(secs))?
                .duration_since(now)
                .unwrap_or_default()
        } else {
            Duration::from_secs(secs)
        };
        return Some(wait.min(MAX_RESET_HINT));
    }
    parse_duration(value)
}

fn error_details(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .map(|value| match value {
            // Google's OpenAI-compatible endpoint wraps errors in a one-element array.
            serde_json::Value::Array(mut items) if !items.is_empty() => items.swap_remove(0),
            value => value,
        })
        .and_then(|mut value| value.get_mut("error").map(serde_json::Value::take))
        .unwrap_or_default()
}

pub(crate) fn is_model_not_found(status: StatusCode, details: &serde_json::Value) -> bool {
    matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND)
        && details["code"].as_str() == Some("model_not_found")
}

pub(crate) fn classify_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: Bytes,
    now: SystemTime,
) -> UpstreamError {
    let details = error_details(&body);
    classify_error_details(status, headers, body, now, &details, None)
}

/// Classify an error frame that arrived after the response headers.
///
/// `received` is when those headers arrived. Header hints (`Retry-After`,
/// `retry-after-ms`, `x-ratelimit-reset*`) are stated against that instant, so
/// they are measured from it; hints the body carries are measured from the
/// frame. Either way the resolved wait is what is left at `now`.
pub(crate) fn classify_stream_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: Bytes,
    now: SystemTime,
    received: SystemTime,
) -> UpstreamError {
    let details = error_details(&body);
    classify_error_details(status, headers, body, now, &details, Some(received))
}

fn gemini_quota(details: &serde_json::Value) -> (bool, Option<Duration>) {
    let mut daily = false;
    let mut wait = None;
    for detail in details["details"].as_array().into_iter().flatten() {
        match detail["@type"].as_str() {
            Some("type.googleapis.com/google.rpc.QuotaFailure") => {
                daily |= detail["violations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|violation| {
                        ["quotaId", "quotaMetric"].iter().any(|field| {
                            violation[field].as_str().is_some_and(|name| {
                                let name: String = name
                                    .chars()
                                    .filter(char::is_ascii_alphanumeric)
                                    .map(|c| c.to_ascii_lowercase())
                                    .collect();
                                name.contains("perday")
                            })
                        })
                    });
            }
            Some("type.googleapis.com/google.rpc.RetryInfo") => {
                wait = wait.max(detail["retryDelay"].as_str().and_then(gemini_retry_delay));
            }
            _ => {}
        }
    }
    (daily, wait)
}

fn gemini_retry_delay(value: &str) -> Option<Duration> {
    let value = value.strip_suffix('s')?;
    let (seconds, nanos) = match value.split_once('.') {
        Some((seconds, fraction)) => {
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|c| c.is_ascii_digit())
            {
                return None;
            }
            (
                seconds,
                fraction.parse::<u32>().ok()? * 10u32.pow(9 - fraction.len() as u32),
            )
        }
        None => (value, 0),
    };
    if seconds.is_empty() || !seconds.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let duration = Duration::new(seconds.parse().ok()?, nanos);
    (!duration.is_zero()).then_some(duration.min(MAX_RESET_HINT))
}

/// DeepAI Code's refusal codes: a retry with the same key, lane or
/// address cannot change the answer, so the leg parks for a person. The
/// daily balance codes (`theos_exhausted`, `theos_insufficient`) are not
/// here: they park on the balance's own refresh hint (#243), which a retry
/// does not shorten either.
fn deepai_refusal(marker: &str) -> bool {
    matches!(
        marker,
        "machine_required" | "check_in_refused" | "machine_bound" | "network_bound"
    )
}

fn classify_error_details(
    status: StatusCode,
    headers: &HeaderMap,
    body: Bytes,
    now: SystemTime,
    details: &serde_json::Value,
    late: Option<SystemTime>,
) -> UpstreamError {
    // A late frame's header hints count from when the headers arrived.
    let hint_now = late.unwrap_or(now);
    let elapsed = now.duration_since(hint_now).unwrap_or_default();
    // An absolute value parsed against `hint_now` names the same instant, so
    // subtracting the elapsed time leaves the true remainder. A family whose
    // window already ended is skipped in favour of a later one that still
    // runs, and leaves zero only when no family has anything left: zero means
    // free to retry now, while no hint at all would start a fresh backoff.
    let header_hint = |waits: [Option<Duration>; 4]| {
        // A direct error keeps the original precedence, zero included: an
        // explicit `Retry-After: 0` means retry now, not "look at another
        // header". Only a late frame treats zero as an expired window.
        if late.is_none() {
            return waits.into_iter().flatten().next();
        }
        let mut expired = false;
        for wait in waits.into_iter().flatten() {
            let left = wait.saturating_sub(elapsed);
            if !left.is_zero() {
                return Some(left);
            }
            expired = true;
        }
        expired.then_some(Duration::ZERO)
    };
    let code = details
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let kind = details
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let message = details
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let scoped_requests = header_text(headers, LIMIT_REMAINING_REQUESTS);
    let scope = if scoped_requests == Some("0")
        || (scoped_requests.is_none() && header_text(headers, GENERIC_REMAINING) == Some("0"))
    {
        Scope::Requests
    } else if header_text(headers, LIMIT_REMAINING_TOKENS) == Some("0")
        || message.contains("tokens per")
        || kind.contains("tokens")
        || code.contains("tokens")
    {
        Scope::Tokens
    } else if message.contains("requests per")
        || kind.contains("requests")
        || code.contains("requests")
    {
        Scope::Requests
    } else {
        Scope::Unknown
    };
    let (daily, gemini_wait) = if status == StatusCode::TOO_MANY_REQUESTS {
        gemini_quota(details)
    } else {
        (false, None)
    };
    // A free allowance that will not convert to paid answers 429
    // `free_allowance_used` (Revenue Analyst WO-70). The allowance is spent,
    // so the leg is exhausted, not briefly limited, and must not stay a retry
    // candidate. Codes arrive in snake, kebab, or prose spelling.
    // Runcrate carries the weekly allowance reset in error.free_tier.resets_at.
    // That exact provider timestamp is authoritative; without it the documented
    // weekly boundary below is the fallback.
    let free_allowance = [code, kind, message.as_str()]
        .iter()
        .any(|marker| normalized_code(marker).contains("free_allowance_used"));
    let free_allowance_reset = if free_allowance {
        free_tier_reset_at(details, now)
    } else {
        None
    };
    let wait_raw = free_allowance_reset.or(gemini_wait).or_else(|| {
        header_hint([
            retry_after_cap(headers, hint_now),
            header_text(headers, "retry-after-ms")
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| Duration::from_secs_f64((n / 1000.0).min(MAX_RESET_HINT.as_secs_f64()))),
            match scope {
                Scope::Requests => {
                    header_text(headers, LIMIT_RESET_REQUESTS).and_then(parse_duration)
                }
                Scope::Tokens => header_text(headers, LIMIT_RESET_TOKENS).and_then(parse_duration),
                Scope::Unknown => None,
            },
            header_text(headers, GENERIC_RESET)
                .and_then(|value| parse_reset_value(value, hint_now)),
        ])
    });
    // For Runcrate's weekly allowance, only the exact free_tier.resets_at
    // timestamp is quota evidence. Generic retry hints belong to transient
    // throttling and must not shorten the weekly boundary.
    // 100milionseek answers a spent daily free quota with 429
    // `daily_quota_exceeded` and no reset hint; the quota refills at 00:00 UTC.
    // Only a standard `Retry-After` states that window's end: generic
    // throttle hints describe a per-minute limit and must not shorten the
    // daily park.
    let daily_quota = [code, kind]
        .iter()
        .any(|marker| normalized_code(marker).contains("daily_quota_exceeded"));
    let wait_raw = if free_allowance {
        free_allowance_reset
    } else if daily_quota {
        retry_after_cap(headers, hint_now).map(|wait| wait.saturating_sub(elapsed))
    } else {
        wait_raw
    };
    let wait = wait_raw.map(|wait| wait.min(MAX_RETRY));
    let quota = [code, kind].iter().any(|marker| {
        matches!(
            *marker,
            "insufficient_quota"
                | "quota_exceeded"
                | "quota_exhausted"
                | "billing_hard_limit_reached"
                | "billing_not_active"
                | "insufficient_balance"
                | "credit_balance_too_low"
                | "credits_exhausted"
        )
    });
    // Alibaba Model Studio (DashScope) reports a prepaid account in arrears
    // as a 400 whose code or message says `Arrearage`. It is account state,
    // not a malformed request: the credential is parked until the balance is
    // settled, which for a free-tier daily grant is 00:00 UTC.
    // A message counts only when it states the account condition: the word
    // at the start of the message or right after a colon, not as an echoed
    // parameter name (`Unsupported parameter: 'arrearage'`).
    let arrearage = [code, kind]
        .iter()
        .any(|marker| marker.eq_ignore_ascii_case("arrearage"))
        || message.split(':').any(|part| {
            // The first part is the start of the message; every later part
            // is what follows a colon.
            part.split_whitespace().next().is_some_and(|word| {
                word.trim_end_matches([',', '.', ';'])
                    .eq_ignore_ascii_case("arrearage")
            })
        });
    // OpenCode Zen rewrites the original upstream code into a `[code]` label
    // at the start of the message. That label is quota evidence, not a throttle.
    let free_usage_limit = [code, kind, message.as_str()]
        .iter()
        .any(|marker| normalized_code(marker).contains("freeusagelimiterror"));
    // Cloudflare Workers AI reports errors in a top-level `errors[]` array —
    // codes 4006/3036 or the "daily free allocation" phrasing mean the
    // account's daily neuron allocation is spent until 00:00 UTC.
    let cf_daily = status == StatusCode::TOO_MANY_REQUESTS
        && cloudflare_error(&body).is_some_and(|(code, message)| {
            matches!(code, 3036 | 4006) || message.contains("daily free allocation")
        });
    // Morph's account-wide Ultra daily allowance refills at UTC midnight.
    let ultra_daily = [code, kind].contains(&"ultra_daily_budget_exceeded");
    // The ChatGPT Codex backend reports a spent 5-hour or weekly plan window
    // as `usage_limit_reached`, with the window's end in `resets_at` (unix
    // seconds). A reset in the past or beyond the hint cap is not trusted.
    let usage_limit = [code, kind].contains(&"usage_limit_reached");
    let usage_reset = if usage_limit {
        details["resets_at"]
            .as_u64()
            .map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .filter(|reset| {
                reset
                    .duration_since(now)
                    .is_ok_and(|wait| !wait.is_zero() && wait <= MAX_RESET_HINT)
            })
    } else {
        None
    };
    // Monthly-plan providers say so in the message.
    let monthly = message.contains("monthly quota");
    // A plan without an API allowance can never serve: this leg is parked
    // until the config reloads rather than retried as a transient limit.
    let not_provisioned =
        [code, kind].contains(&"no_api_allowance") || message.contains("no api allowance");
    // OrcaRouter's free tier stamps every rejection with the same
    // `code=free_rate_limited` and puts the real cause in `metadata.reason`;
    // the message is localized, so only that structured field is stable
    // (docs.orcarouter.ai/routing/free-models). The guard on the envelope code
    // keeps another provider's `metadata.reason` on the generic path.
    let free_reason = (normalized_code(code) == "free_rate_limited")
        .then(|| {
            details
                .pointer("/metadata/reason")?
                .as_str()
                .map(normalized_code)
        })
        .flatten();
    // A service code in a top-level `{"code":N}` envelope, where there is no
    // `error` object to read it from.
    let envelope_code = serde_json::from_slice::<serde_json::Value>(&body[..])
        .ok()
        .filter(|_| details.is_null())
        .and_then(|value| value.get("code").and_then(serde_json::Value::as_i64));
    match status.as_u16() {
        _ if not_provisioned => UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN,
        },
        // A 402 whose code or message says the balance is spent (not a
        // quota window) is `BalanceSpent`, and the free-limit ledger parks
        // the credential (G6): "subscription" (case-insensitive, anywhere
        // in the body) means the model needs a subscription and no
        // re-check will revive it; any other balance 402 is re-checked
        // after `server.ledger_recheck_secs`. Every other 402 (a plan's
        // quota, a free-usage or daily allowance, a spend limit) keeps the
        // quota cooldown with its reset hint.
        402 if spent_balance_402(code, kind, &message)
            || llmux_types::subscription_only_402(&body) =>
        {
            UpstreamError::BalanceSpent {
                subscription_only: llmux_types::subscription_only_402(&body),
                body: body.clone(),
            }
        }
        402 => UpstreamError::QuotaExhausted {
            reset_at: quota_reset(now, cf_daily, monthly, wait_raw),
            body: body.clone(),
        },
        429 if quota
            || free_allowance
            || free_usage_limit
            || daily
            || cf_daily
            || monthly
            || ultra_daily
            || daily_quota =>
        {
            UpstreamError::QuotaExhausted {
                reset_at: quota_reset(now, cf_daily || ultra_daily, monthly, wait_raw)
                    .or_else(|| free_allowance.then(|| next_utc_monday(now)))
                    .or_else(|| daily_quota.then(|| next_utc_midnight(now))),
                body: body.clone(),
            }
        }
        // Alibaba Cloud Model Studio (DashScope): `AllocationQuota.FreeTierOnly`
        // means this model's free allowance is spent and the account is set
        // to "free quota only", so the model is refused, not the key. Each
        // model has its own allowance, so only the leg that answered parks;
        // the console may show a fresh allowance later (a new grant), and
        // the leg then recovers by the ordinary cooldown.
        _status
            if matches!(code, "AllocationQuota.FreeTierOnly")
                || matches!(kind, "AllocationQuota.FreeTierOnly") =>
        {
            UpstreamError::DeploymentQuotaExhausted {
                reset_at: quota_reset(now, false, false, wait_raw),
                body: body.clone(),
            }
        }
        429 if usage_limit => UpstreamError::QuotaExhausted {
            reset_at: usage_reset.or_else(|| quota_reset(now, false, false, wait_raw)),
            body: body.clone(),
        },
        429 if free_reason.as_deref() == Some("err_free_rate") => {
            // Only the free window's own end parks the credential: the body's
            // `retry_after_seconds` or the standard `Retry-After`. Generic
            // reset headers describe a per-minute throttle, so they must not
            // turn a transient limit into a credential-wide quarantine.
            match orca_free_wait(details).or_else(|| {
                retry_after_cap(headers, hint_now).map(|wait| wait.saturating_sub(elapsed))
            }) {
                // The stated seconds end the window that tripped, so this is a
                // spent window rather than a throttle: `cooldown.max` must not
                // shorten it and retry while the window is still closed.
                Some(wait) => UpstreamError::QuotaExhausted {
                    reset_at: now.checked_add(wait),
                    body: body.clone(),
                },
                // No window end means free capacity is saturated upstream, not
                // that our window is full: stay a deployment-local limit, but
                // keep a generic reset hint rather than discarding it.
                None => UpstreamError::RateLimited { retry_after: wait },
            }
        }
        // `retryable: false` — the workspace is not eligible for free access,
        // so retrying the same request on this leg fails identically. Park the
        // leg only; the credential keeps serving sibling quotas and paid legs.
        429 if free_reason.as_deref() == Some("err_free_access_denied") => {
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN,
            }
        }
        429 => UpstreamError::RateLimited { retry_after: wait },
        // The provider refuses this client's protocol or app version (426,
        // DeepAI Code's `lane_version_unsupported`). The key is valid and the
        // lane header belongs to the deployment, so this is never an auth
        // failure: the executor refreshes the leg's version tracker once and
        // parks the leg when the refusal persists. Matching the code on
        // 401/403 as well keeps a status change from disabling the key.
        status
            if status == StatusCode::UPGRADE_REQUIRED
                || matches!(code, "lane_version_unsupported")
                || matches!(kind, "lane_version_unsupported") =>
        {
            UpstreamError::ClientVersion
        }
        // An account in arrears is quota state whatever status carries it.
        // Some gateways answer 401 or 403 with the Arrearage code; read
        // before the status-only auth arms, which would disable the key
        // instead of parking it until the balance settles.
        401 | 403 if arrearage => UpstreamError::QuotaExhausted {
            reset_at: quota_reset(now, false, false, wait_raw)
                .or_else(|| Some(next_utc_midnight(now))),
            body: body.clone(),
        },
        // DeepAI Code refuses a client it cannot attest: `machine_required`
        // and `check_in_refused`. The key is valid and no lane value repairs
        // it. The check-in and proof headers are not implemented yet, so the
        // leg parks with no retry and the key untouched, and the detail names
        // what is missing so the park is not read as a plan refusal.
        _status
            if matches!(code, "machine_required" | "check_in_refused")
                || matches!(kind, "machine_required" | "check_in_refused") =>
        {
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::CHECKIN_PROOF_REQUIRED,
            }
        }
        // DeepAI Code refuses a client it places on a network it does not
        // serve, or one bound to another machine or network: `machine_bound`,
        // `network_bound`, and the 401 `not_available` (the provider classed
        // this server's address as VPN or proxy traffic). No check-in or
        // proof header repairs that, so the leg parks until someone decides,
        // with no retry and the key untouched.
        _status
            if deepai_refusal(code)
                || deepai_refusal(kind)
                || (status == StatusCode::UNAUTHORIZED
                    && matches!(code, "not_available" | "not_available_region")) =>
        {
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN,
            }
        }
        401 => UpstreamError::Auth { refreshable: true },
        // DeepAI Code reports its daily metered balance on the system lane as a
        // 403 `theos_*` refusal. A fully spent balance belongs to the
        // credential; an insufficiency is priced at the requesting deployment,
        // so it does not prove sibling deployments are empty.
        403 if matches!(code, "theos_exhausted") || matches!(kind, "theos_exhausted") => {
            UpstreamError::QuotaExhausted {
                reset_at: theos_refresh_at(details, now)
                    .or_else(|| quota_reset(now, false, false, wait_raw)),
                body: body.clone(),
            }
        }
        403 if matches!(code, "theos_insufficient") || matches!(kind, "theos_insufficient") => {
            UpstreamError::DeploymentQuotaExhausted {
                reset_at: theos_refresh_at(details, now)
                    .or_else(|| quota_reset(now, false, false, wait_raw)),
                body: body.clone(),
            }
        }
        403 if matches!(code, "rate_limit_exceeded") || matches!(kind, "rate_limit_exceeded") => {
            UpstreamError::RateLimited { retry_after: wait }
        }
        // Raon uses 403 `model_not_allowed` both for an unknown model id and
        // for a key whose plan does not provision that model. Either way the
        // credential itself is authenticated; treating it as an auth failure
        // would hide a deployment/model mismatch and disable the key.
        403 if matches!(code, "model_not_allowed") || matches!(kind, "model_not_allowed") => {
            UpstreamError::ModelNotFound { status, body }
        }
        // AutoClaw's gateway puts its service code in a top-level envelope
        // `{"code":N}` rather than an `error` object: 810000 is a spent credit
        // balance (a quota), 810001 a rate limit, and 410004/410005 an account
        // that is banned or deleted (never refreshable). The other 8200xx
        // codes keep the generic 403 handling.
        403 if envelope_code == Some(810_000) => UpstreamError::QuotaExhausted {
            reset_at: quota_reset(now, false, false, wait_raw),
            body: body.clone(),
        },
        403 if envelope_code == Some(810_001) => UpstreamError::RateLimited { retry_after: wait },
        403 if matches!(envelope_code, Some(410_004 | 410_005)) => {
            UpstreamError::Auth { refreshable: false }
        }
        // The markup is transient upstream noise and is not handed to the
        // account-trip scan: its "rule violation" and "terms" words are not
        // the provider speaking about this account.
        403 if body.trim_ascii_start().starts_with(b"<") => UpstreamError::Server {
            status,
            body: Bytes::new(),
        },
        403 => UpstreamError::Auth { refreshable: false },
        408 => UpstreamError::Timeout,
        400 if message.contains("pass a valid api key")
            || message.contains("api key not valid")
            || details.to_string().contains("API_KEY_INVALID") =>
        {
            UpstreamError::Auth { refreshable: false }
        }
        // Account arrears is quota state, not a malformed request.
        400..=499 if arrearage => UpstreamError::QuotaExhausted {
            reset_at: quota_reset(now, false, false, wait_raw)
                .or_else(|| Some(next_utc_midnight(now))),
            body: body.clone(),
        },
        400 | 413 | 422
            if code == "context_length_exceeded"
                || kind == "context_length_exceeded"
                || message.contains("maximum context length")
                || message.contains("too many tokens")
                || message.contains("context window exceeded") =>
        {
            UpstreamError::ContextLength
        }
        _ if is_model_not_found(status, details) => UpstreamError::ModelNotFound { status, body },
        // HTTP 410 Gone: the provider retired this model. NVIDIA answered
        // exactly this (an RFC 7807 body saying the model "has reached its
        // end of life") for `mistralai/mistral-large-4-1t-a52b` on
        // 2026-12-16. The credential and the buyer's request are fine, so it
        // is a fact about the model, like a missing id: the leg is
        // incompatible and the request fails over. Read as a plain 4xx it
        // ended the buyer's request on a dead leg.
        410 => UpstreamError::ModelNotFound { status, body },
        // A 404 that is not a model lookup, or a 422, is the deployment
        // refusing this request: its path or request shape is not served
        // there. The buyer's request is well-formed (the same body is
        // acceptable elsewhere), so the leg is skipped and the next
        // candidate is tried instead of ending the request.
        422 | 404 => UpstreamError::ProviderRejected { status, body },
        500..=599 => UpstreamError::Server { status, body },
        400..=499 => UpstreamError::BadRequest { status, body },
        _ => bad_gateway(),
    }
}

/// Error codes and types arrive as snake_case, kebab-case, or prose; fold them
/// into one lowercase snake form so a single signature covers every spelling.
fn normalized_code(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// DeepAI Code's `/theos` balance payload names the next refill `refresh_at`.
/// When an error repeats that timestamp, honor it exactly; generic retry hints
/// remain only a fallback. Implausibly distant timestamps are not trusted.
fn theos_refresh_at(details: &serde_json::Value, now: SystemTime) -> Option<SystemTime> {
    let value = details.get("refresh_at")?.as_str()?;
    let reset = SystemTime::from(
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?,
    );
    match reset.duration_since(now) {
        Ok(wait) if wait <= MAX_RESET_HINT => Some(reset),
        Ok(_) => None,
        Err(_) => Some(now),
    }
}

/// Runcrate's dashboard/API error schema nests free-tier metadata under the
/// error object. Honor its exact RFC3339 reset when the upstream includes it.
fn free_tier_reset_at(details: &serde_json::Value, now: SystemTime) -> Option<Duration> {
    let value = details.get("free_tier")?.get("resets_at")?.as_str()?;
    let reset =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    match SystemTime::from(reset).duration_since(now) {
        Ok(wait) => Some(wait.min(MAX_RESET_HINT)),
        Err(_) => Some(Duration::ZERO),
    }
}

/// OrcaRouter carries the seconds left in the free window that tripped in
/// `error.metadata.retry_after_seconds`. Only a positive number is a window
/// end; a missing, zero, or non-numeric value means no hint was given.
fn orca_free_wait(details: &serde_json::Value) -> Option<Duration> {
    let value = details.pointer("/metadata/retry_after_seconds")?;
    let seconds = match value.as_u64() {
        Some(seconds) => seconds,
        None => value.as_f64().filter(|value| value.is_finite())?.ceil() as u64,
    };
    (seconds > 0).then(|| Duration::from_secs(seconds).min(MAX_RESET_HINT))
}

/// Runcrate's free allowance resets every Monday at 00:00 UTC. Start from the
/// next calendar day so an exhaustion after Monday's boundary waits a week.
fn next_utc_monday(now: SystemTime) -> SystemTime {
    let mut date = time::OffsetDateTime::from(now).date();
    for _ in 0..7 {
        date = date.next_day().unwrap_or(date);
        if date.weekday() == time::Weekday::Monday {
            break;
        }
    }
    SystemTime::from(date.midnight().assume_utc())
}

/// The first entry of a Cloudflare-style `{"errors":[{"code":N,"message":M}]}`
/// top-level array — an error envelope with no `error` object.
fn cloudflare_error(body: &[u8]) -> Option<(i64, String)> {
    let first = serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("errors")?
        .as_array()?
        .first()?
        .clone();
    let code = first.get("code")?.as_i64()?;
    let message = first
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    Some((code, message))
}

/// Provider-reported resets are authoritative and outrank generic retry hints:
/// a daily quota resets at the next 00:00 UTC, a monthly quota on the first
/// day of the next month at 00:00 UTC.
/// Whether a 402 reports a spent balance (which the free-limit ledger
/// re-checks) rather than a quota window (the plan's or free tier's
/// allowance, which refills and keeps the cooldown). Only an explicit
/// balance code or message counts, so a 402 that names a quota, a usage or
/// free allowance, or a spend limit stays on the quota path.
fn spent_balance_402(code: &str, kind: &str, message: &str) -> bool {
    const BALANCE_CODES: [&str; 5] = [
        "insufficient_balance",
        "credit_balance_too_low",
        "credits_exhausted",
        "insufficient_credits",
        "balance_depleted",
    ];
    // Providers spell the same code in any letter case; the classifier
    // lower-cases only the message, so compare folded copies here and leave
    // the caller's `code` and `kind` as they are for the other branches.
    let code = code.to_ascii_lowercase();
    let kind = kind.to_ascii_lowercase();
    BALANCE_CODES.contains(&code.as_str())
        || BALANCE_CODES.contains(&kind.as_str())
        || message.contains("insufficient balance")
        || message.contains("not enough credits")
        || message.contains("balance is too low")
}

fn quota_reset(
    now: SystemTime,
    daily: bool,
    monthly: bool,
    wait: Option<Duration>,
) -> Option<SystemTime> {
    if daily {
        return Some(next_utc_midnight(now));
    }
    if monthly {
        return Some(next_month(now));
    }
    wait.and_then(|wait| now.checked_add(wait))
}

fn next_utc_midnight(now: SystemTime) -> SystemTime {
    let today = time::OffsetDateTime::from(now).date();
    let tomorrow = today.next_day().unwrap_or(today);
    SystemTime::from(tomorrow.midnight().assume_utc())
}

fn next_month(now: SystemTime) -> SystemTime {
    let date = time::OffsetDateTime::from(now).date();
    let (year, month) = if date.month() == time::Month::December {
        (date.year() + 1, time::Month::January)
    } else {
        (date.year(), date.month().next())
    };
    let first = time::Date::from_calendar_date(year, month, 1).unwrap_or(date);
    SystemTime::from(first.midnight().assume_utc())
}

#[derive(Deserialize)]
struct ResponseEnvelope<'a> {
    #[serde(borrow)]
    error: Option<&'a RawValue>,
    #[serde(borrow)]
    choices: Option<&'a RawValue>,
}

fn embedded_error(
    body: &Bytes,
    headers: &HeaderMap,
    now: SystemTime,
    received: Option<SystemTime>,
) -> Option<UpstreamError> {
    // Normal completions only pay for a byte scan; suspect envelopes borrow raw fields.
    if memchr::memmem::find(body, b"\"error\"").is_none() && !body.contains(&b'\\') {
        return None;
    }
    let envelope: ResponseEnvelope<'_> = serde_json::from_slice(body).ok()?;
    if envelope.choices.is_some() || !envelope.error?.get().starts_with('{') {
        return None;
    }
    let bounded = body.slice(..body.len().min(MAX_ERROR_BYTES));
    let details = error_details(body);
    let status = ["status", "status_code", "code"]
        .iter()
        .find_map(|key| {
            let value = details.get(*key)?;
            let number = value
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .or_else(|| value.as_str()?.parse().ok())?;
            StatusCode::from_u16(number)
                .ok()
                .filter(|s| s.is_client_error() || s.is_server_error())
        })
        .unwrap_or_else(|| {
            let code = details
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let kind = details
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            // No explicit status in the body: a limit marker makes this a
            // 429 so the leg cools down and recovers, instead of a 400 that
            // leaves it selected. An explicit 5xx `overloaded_error` (Anthropic
            // 529) keeps its server-error meaning: it is upstream capacity,
            // not a limit on this leg.
            if [code, kind].iter().any(|v| {
                v.contains("quota")
                    || v.contains("rate_limit")
                    || v.contains("billing")
                    || v.contains("balance")
                    || v.contains("credits")
                    || v.to_ascii_lowercase().contains("overload")
            }) {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::BAD_REQUEST
            }
        });
    Some(classify_error_details(
        status, headers, bounded, now, &details, received,
    ))
}

fn without_stream_errors(
    headers: HeaderMap,
    stream: BoxStream<'static, Result<SseEvent, UpstreamError>>,
) -> BoxStream<'static, Result<SseEvent, UpstreamError>> {
    without_stream_errors_at(headers, stream, SystemTime::now())
}

/// `without_stream_errors` with the instant the response headers arrived,
/// which the retry hints are measured from.
fn without_stream_errors_at(
    headers: HeaderMap,
    mut stream: BoxStream<'static, Result<SseEvent, UpstreamError>>,
    received: SystemTime,
) -> BoxStream<'static, Result<SseEvent, UpstreamError>> {
    Box::pin(async_stream::try_stream! {
        while let Some(event) = stream.next().await {
            let event = event?;
            let now = SystemTime::now();
            // The headers arrived at `received`; hint headers count from then.
            if let Some(error) = stream_frame_error(&event.data, &headers, now, Some(received)) {
                Err(error)?;
            }
            yield event;
        }
    })
}

/// An SSE data frame with an `error` object and no non-empty `choices`.
///
/// Classification matches [`embedded_error`]: a 429 payload is rate limited
/// (including a `Retry-After` hint from the response headers), a quota marker
/// is quota exhausted, and an explicit client status stays terminal. A frame
/// with no classifiable client status is a server error so the attempt can
/// fail over instead of committing an empty 200.
fn stream_frame_error(
    data: &str,
    headers: &HeaderMap,
    now: SystemTime,
    received: Option<SystemTime>,
) -> Option<UpstreamError> {
    if data == sse::DONE {
        return None;
    }
    let bytes = data.as_bytes();
    if memchr::memmem::find(bytes, b"error").is_none() && !bytes.contains(&b'\\') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(data).ok()?;
    if value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|choices| !choices.is_empty())
    {
        return None;
    }
    let error = value.get("error")?;
    if !error.is_object() {
        return None;
    }
    let body = Bytes::from(serde_json::to_vec(&serde_json::json!({"error": error})).ok()?);
    let classified = embedded_error(&body, headers, now, received).unwrap_or_else(bad_gateway);
    Some(match classified {
        UpstreamError::BadRequest { status, .. }
            if status == StatusCode::BAD_REQUEST && explicit_error_status(error).is_none() =>
        {
            bad_gateway()
        }
        other => other,
    })
}

fn explicit_error_status(error: &serde_json::Value) -> Option<StatusCode> {
    ["status", "status_code", "code"].iter().find_map(|key| {
        let value = error.get(*key)?;
        let number = value
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .or_else(|| value.as_str()?.parse().ok())?;
        StatusCode::from_u16(number)
            .ok()
            .filter(|status| status.is_client_error() || status.is_server_error())
    })
}

pub(crate) fn bad_gateway() -> UpstreamError {
    UpstreamError::Server {
        status: StatusCode::BAD_GATEWAY,
        body: Bytes::new(),
    }
}

pub(crate) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    retry_after_cap(headers, now).map(|wait| wait.min(MAX_RETRY))
}

/// The raw provider reset hint, capped only by `MAX_RESET_HINT` so quota
/// paths see the full reported window; `quota_max` bounds it downstream.
fn retry_after_cap(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)).min(MAX_RESET_HINT));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(
        date.duration_since(now)
            .unwrap_or_default()
            .min(MAX_RESET_HINT),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn converts_anthropic_messages_json_and_stream_for_openai_chat() {
        use futures_util::StreamExt;
        use http_body_util::Full;
        use hyper_util::{client::legacy::Client, rt::TokioExecutor};
        use llmux_testkit::TestServer;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        use serde_json::{json, Value};

        let server = TestServer::start(axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                use axum::response::IntoResponse;
                assert_eq!(body["model"], "chat-model");
                assert_eq!(body["max_tokens"], 64);
                assert_eq!(body["stop"], json!(["end"]));
                assert_eq!(body["messages"][0], json!({"role":"system","content":"Be brief"}));
                assert_eq!(body["messages"][1], json!({"role":"user","content":"Hello"}));
                assert_eq!(body["tools"][0]["function"]["name"], "lookup");
                assert_eq!(body["tool_choice"]["function"]["name"], "lookup");
                if body["stream"] == true {
                    assert_eq!(body["stream_options"]["include_usage"], true);
                    (
                        [(header::CONTENT_TYPE,"text/event-stream")],
                        concat!(
                            "data: {\"id\":\"chat-1\",\"model\":\"chat-model\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                            "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
                            "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\"}}]}}]}\n\n",
                            "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\n",
                            "data: [DONE]\n\n",
                        ),
                    ).into_response()
                } else {
                    axum::Json(json!({
                        "id":"chat-1","model":"chat-model",
                        "choices":[{"message":{"content":"Hi","tool_calls":[{"id":"call_1","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],
                        "usage":{"prompt_tokens":3,"completion_tokens":4}
                    })).into_response()
                }
            }),
        )).await.unwrap();
        let adapter = OpenAiCompat::new("openai_compat");
        assert_eq!(
            adapter.supports(InboundFormat::AnthropicMessages),
            Support::Convert
        );
        let deployment = Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: format!("{}/v1", server.url()).parse().unwrap(),
            upstream_model: "chat-model".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        let client = Client::builder(TokioExecutor::new()).build_http();
        for stream in [false, true] {
            let req = GatewayRequest {
                format: InboundFormat::AnthropicMessages,
                model: "alias".into(),
                stream,
                body: Bytes::from(
                    json!({
                        "model":"alias","stream":stream,"max_tokens":64,"system":"Be brief",
                        "messages":[{"role":"user","content":"Hello"}],"stop_sequences":["end"],
                        "tools":[{"name":"lookup","input_schema":{"type":"object"}}],
                        "tool_choice":{"type":"tool","name":"lookup"}
                    })
                    .to_string(),
                ),
                est_input_tokens: 0,
                anthropic_headers: HeaderMap::new(),
                max_output_tokens: Some(64),
                context_overflow: None,
                request_id: RequestId("r".into()),
                end_user: None,
                client_key: None,
                image_count: 0,
                free_only: false,
                owned_subscription: false,
                probe: false,
            };
            let upstream = adapter
                .build_request(&req, &deployment, &AuthMaterial::None)
                .await
                .unwrap();
            let upstream = client.request(upstream.map(Full::new)).await.unwrap();
            match adapter
                .parse_response(&req, &deployment, upstream)
                .await
                .unwrap()
            {
                GatewayResponse::Complete { body, .. } if !stream => {
                    let message: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        message["content"],
                        json!([
                            {"type":"text","text":"Hi"},
                            {"type":"tool_use","id":"call_1","name":"lookup","input":{}}
                        ])
                    );
                    assert_eq!(message["stop_reason"], "tool_use");
                    assert_eq!(
                        message["usage"],
                        json!({"input_tokens":3,"output_tokens":4})
                    );
                }
                GatewayResponse::Stream(events) if stream => {
                    let mut output = Vec::new();
                    let mut events = events;
                    while let Some(event) = events.next().await {
                        let event = event.unwrap();
                        let value: Value = serde_json::from_str(&event.data).unwrap();
                        assert_eq!(event.event.as_deref(), value["type"].as_str());
                        output.push(value);
                    }
                    let types: Vec<_> = output
                        .iter()
                        .map(|event| event["type"].as_str().unwrap())
                        .collect();
                    assert_eq!(
                        types,
                        [
                            "message_start",
                            "content_block_start",
                            "content_block_delta",
                            "content_block_stop",
                            "content_block_start",
                            "content_block_delta",
                            "content_block_delta",
                            "content_block_stop",
                            "message_delta",
                            "message_stop",
                        ]
                    );
                    assert_eq!(output[2]["delta"]["text"], "Hi");
                    assert_eq!(output[4]["content_block"]["name"], "lookup");
                    assert_eq!(output[5]["delta"]["partial_json"], "{");
                    assert_eq!(output[6]["delta"]["partial_json"], "}");
                    assert_eq!(output[8]["delta"]["stop_reason"], "tool_use");
                    assert_eq!(output[8]["usage"]["output_tokens"], 4);
                }
                _ => panic!("incorrect response format"),
            }
        }
    }

    #[test]
    fn limit_header_names_match_the_upstream_contract() {
        assert_eq!(LIMIT_REMAINING_REQUESTS, "x-ratelimit-remaining-requests");
        assert_eq!(LIMIT_REMAINING_TOKENS, "x-ratelimit-remaining-tokens");
        assert_eq!(LIMIT_RESET_REQUESTS, "x-ratelimit-reset-requests");
        assert_eq!(LIMIT_RESET_TOKENS, "x-ratelimit-reset-tokens");
    }

    fn classify(status: u16, body: &str) -> UpstreamError {
        classify_error(
            StatusCode::from_u16(status).unwrap(),
            &HeaderMap::new(),
            Bytes::copy_from_slice(body.as_bytes()),
            SystemTime::UNIX_EPOCH,
        )
    }

    #[test]
    fn codex_usage_limit_is_a_spent_plan_window_until_its_reset() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        // The ChatGPT Codex backend's shape for a spent 5-hour or weekly window.
        let body = br#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_at":1018000}}"#;
        assert!(matches!(
            classify_error(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new(), Bytes::from_static(body), now),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. }
                if reset == SystemTime::UNIX_EPOCH + Duration::from_secs(1_018_000)
        ));
        // Without a usable reset it is still a spent window, not a throttle;
        // the cooldown policy picks the wait.
        for body in [
            r#"{"error":{"type":"usage_limit_reached","message":"limit"}}"#,
            r#"{"error":{"type":"usage_limit_reached","message":"limit","resets_at":10}}"#,
        ] {
            assert!(
                matches!(
                    classify_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        &HeaderMap::new(),
                        Bytes::copy_from_slice(body.as_bytes()),
                        now
                    ),
                    UpstreamError::QuotaExhausted { reset_at: None, .. }
                ),
                "{body}"
            );
        }
    }

    fn dashscope_log_deployment(base_url: &str) -> Deployment {
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec};
        let adapter = OpenAiCompat::new("openai_compat");
        Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "dashscope".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: base_url.parse().unwrap(),
            upstream_model: "qwen3-coder-flash".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Free,
            balance_consuming: false,
            fallback: false,
        }
    }

    /// A real DashScope-compatible endpoint that returns HTTP 400 with a
    /// documented `error.code` keeps that fixed code on the attempt; a missing or
    /// abnormal code collapses to the bounded `unknown` marker. No raw body text
    /// ever reaches the log.
    #[test]
    fn dashscope_400_on_the_real_host_records_the_allowlisted_code() {
        let adapter = OpenAiCompat::new("openai_compat");
        let dep =
            dashscope_log_deployment("https://dashscope-intl.aliyuncs.com/compatible-mode/v1");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"code":"InvalidParameter","message":"RAW-SECRET-MARKER"}}"#,
            ),
        };
        assert_eq!(
            adapter.provider_error_code(&dep, &error),
            Some("InvalidParameter")
        );

        let unknown = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(br#"{"error":{"message":"missing code RAW-MISSING"}}"#),
        };
        assert_eq!(adapter.provider_error_code(&dep, &unknown), Some("unknown"));
    }

    /// The same HTTP 400 body on a non-DashScope host (an unrelated provider that
    /// merely reuses the path) must not receive any DashScope error code: the
    /// attempt simply has no `provider_error_code`. Loopback is a test-only
    /// positive affordance and is covered by the server integration fixtures.
    #[test]
    fn dashscope_400_on_a_non_dashscope_host_gets_no_code() {
        let adapter = OpenAiCompat::new("openai_compat");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"code":"InvalidParameter","message":"same 400"}}"#,
            ),
        };
        for base_url in [
            "https://api.example.com/compatible-mode/v1",
            "https://openai.compat.example.org/compatible-mode/v1",
        ] {
            let dep = dashscope_log_deployment(base_url);
            assert_eq!(
                adapter.provider_error_code(&dep, &error),
                None,
                "non-DashScope host {base_url} must not get a DashScope code"
            );
        }
    }

    /// Non-DashScope providers that answer with a documented structured code get
    /// the same bounded treatment: a documented code is kept verbatim, a missing
    /// or unrecognized one collapses to `unknown`, and no raw text leaks.
    #[test]
    fn groq_dahl_numes_400_and_404_record_the_documented_code_or_unknown() {
        let adapter = OpenAiCompat::new("openai_compat");
        // Groq documents `type` (not `code`) as the machine-readable field.
        let groq = dashscope_log_deployment("https://api.groq.com/openai/v1");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"message":"messages[1].content must be a string","type":"invalid_request_error"}}"#,
            ),
        };
        assert_eq!(
            adapter.provider_error_code(&groq, &error),
            Some("invalid_request_error")
        );
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(br#"{"error":{"message":"no type RAW-MARKER"}}"#),
        };
        assert_eq!(adapter.provider_error_code(&groq, &error), Some("unknown"));

        // Dahl documents no machine code; its 400 carries only a message.
        let dahl = dashscope_log_deployment("https://inference.dahl.global/v1");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"message":"messages[0].content[1].type has unsupported value \"image_url\"","type":"invalid_request_error"}}"#,
            ),
        };
        assert_eq!(
            adapter.provider_error_code(&dahl, &error),
            Some("invalid_request_error")
        );

        // Numes documents `404 not_found` for a model with no serving endpoint.
        let numes = dashscope_log_deployment("https://api.numes.ai/api/v1");
        let error = UpstreamError::ModelNotFound {
            status: StatusCode::NOT_FOUND,
            body: Bytes::from_static(
                br#"{"error":{"message":"No free endpoint","code":"not_found"}}"#,
            ),
        };
        assert_eq!(
            adapter.provider_error_code(&numes, &error),
            Some("not_found")
        );

        // DeepSeek's official host documents `invalid_request_error` and
        // `invalid format` style codes.
        let deepseek = dashscope_log_deployment("https://api.deepseek.com/v1");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"message":"Invalid request","type":"invalid_request_error","code":"invalid_request_error"}}"#,
            ),
        };
        assert_eq!(
            adapter.provider_error_code(&deepseek, &error),
            Some("invalid_request_error")
        );

        // A status outside 400/404 never gets a code from this hook.
        let error = UpstreamError::Server {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: Bytes::from_static(br#"{"error":{"code":"InvalidParameter"}}"#),
        };
        assert_eq!(adapter.provider_error_code(&groq, &error), None);
    }

    /// A provider whose host is not in the documented table keeps the existing
    /// behavior: no code is attached rather than guessing one.
    #[test]
    fn unknown_host_400_gets_no_code() {
        let adapter = OpenAiCompat::new("openai_compat");
        let error = UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(br#"{"error":{"code":"invalid_request_error"}}"#),
        };
        let dep = dashscope_log_deployment("https://mlz37.example.net/v1");
        assert_eq!(adapter.provider_error_code(&dep, &error), None);
    }

    /// G: a 422 and a 404 without a model-lookup code are the deployment
    /// refusing the request, not the buyer's mistake.
    #[test]
    fn unprocessable_and_plain_404_are_the_deployment_refusing_the_request() {
        let now = SystemTime::UNIX_EPOCH;
        let classify = |status: u16, body: &[u8]| {
            classify_error(
                StatusCode::from_u16(status).unwrap(),
                &HeaderMap::new(),
                Bytes::copy_from_slice(body),
                now,
            )
        };
        assert!(matches!(
            classify(422, br#"{"error":{"code":"invalid_input","message":"input is not valid for this endpoint"}}"#),
            UpstreamError::ProviderRejected {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                ..
            }
        ));
        assert!(matches!(
            classify(404, br#"{"error":{"message":"no such route"}}"#),
            UpstreamError::ProviderRejected {
                status: StatusCode::NOT_FOUND,
                ..
            }
        ));
        // A 404 whose code is a model lookup stays a model-not-found, so the
        // leg is still recorded as not having the model.
        assert!(matches!(
            classify(404, br#"{"error":{"code":"model_not_found"}}"#),
            UpstreamError::ModelNotFound {
                status: StatusCode::NOT_FOUND,
                ..
            }
        ));
    }

    /// The incident this unit answers: the kilo.ai gateway answered a listed
    /// free model with a plain HTTP 404 whose `code` is the number 404, not
    /// the `model_not_found` string. The classifier must keep it the
    /// deployment refusing the request (`provider_rejected`), never a
    /// `model_not_found`: a `model_not_found` writes the permanent `gone`
    /// park, and the leg is only provisionally unable to serve this id.
    #[test]
    fn the_kilo_gateway_function_not_found_404_is_a_refused_request() {
        let now = SystemTime::UNIX_EPOCH;
        let classified = classify_error(
            StatusCode::NOT_FOUND,
            &HeaderMap::new(),
            Bytes::from_static(
                br#"{"status":404,"title":"Not Found","detail":"Function '8c5526a6-8d5f-4f1e-9c2a-7b3e5d1f0a24': Not found for account 'sxpm0VR-9d2e-4c1b'","code":404}"#,
            ),
            now,
        );
        assert!(
            matches!(
                classified,
                UpstreamError::ProviderRejected {
                    status: StatusCode::NOT_FOUND,
                    ..
                }
            ),
            "a numeric 404 code is not a model lookup: {classified:?}"
        );
    }

    /// A provider that retired a model answers HTTP 410 with an RFC 7807
    /// problem body ("has reached its end of life"); NVIDIA answered exactly
    /// this for `mistralai/mistral-large-4-1t-a52b` on 2026-12-16. The
    /// credential and the buyer's request are fine, so it is a fact about
    /// the model like a missing id: the leg is incompatible and the request
    /// fails over. Classified as a plain 4xx (`BadRequest`) it ends the
    /// buyer's request on a dead leg instead.
    #[test]
    fn a_model_retired_at_the_provider_is_a_model_not_found() {
        assert!(matches!(
            classify(
                410,
                r#"{"type":"about:blank","title":"Gone","status":410,"detail":"The model 'mistralai/mistral-large-4-1t-a52b' has reached its end of life on 2026-12-15T09:00:00Z and is no longer available."}"#
            ),
            UpstreamError::ModelNotFound {
                status: StatusCode::GONE,
                ..
            }
        ));
        // A 410 with no body to read names the same fact.
        assert!(matches!(
            classify(410, ""),
            UpstreamError::ModelNotFound {
                status: StatusCode::GONE,
                ..
            }
        ));
    }

    /// G: on a host with a documented error table, a 400 whose code the table
    /// does not list is the deployment refusing the request; a documented
    /// request-level code stays the buyer's and ends the request. A host
    /// without a table keeps every 400 terminal.
    #[test]
    fn refine_rejection_splits_a_400_by_the_documented_code_table() {
        let dashscope =
            dashscope_log_deployment("https://dashscope-intl.aliyuncs.com/compatible-mode/v1");
        let unknown_host = dashscope_log_deployment("https://mlz37.example.net/v1");
        let bad_request = |body: &[u8]| UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::copy_from_slice(body),
        };
        // Not in Alibaba's documented table: Arrearage. (The classifier turns
        // the exact word into a quota error first; a paraphrase lands here.)
        assert!(matches!(
            refine_rejection(
                &dashscope,
                bad_request(br#"{"error":{"code":"SomethingElse","message":"x"}}"#)
            ),
            UpstreamError::ProviderRejected {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        // Documented request-level code: the buyer's request is wrong.
        assert!(matches!(
            refine_rejection(
                &dashscope,
                bad_request(br#"{"error":{"code":"InvalidParameter"}}"#)
            ),
            UpstreamError::BadRequest {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        assert!(matches!(
            refine_rejection(
                &dashscope,
                bad_request(br#"{"error":{"type":"invalid_request_error"}}"#)
            ),
            UpstreamError::BadRequest {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        // A host without a table: no evidence either way, so the 400 stays
        // terminal rather than hiding a real request defect behind a failover.
        assert!(matches!(
            refine_rejection(
                &unknown_host,
                bad_request(br#"{"error":{"code":"whatever"}}"#)
            ),
            UpstreamError::BadRequest {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        // A non-400 is never refined.
        assert!(matches!(
            refine_rejection(&dashscope, UpstreamError::Timeout),
            UpstreamError::Timeout
        ));
    }

    /// Groq, Dahl and DeepSeek document the request-level kind in `type`
    /// (DeepSeek repeats it in `code`). A body that also carries an
    /// undocumented `code` next to the documented `type` must still read as
    /// the documented request-level defect: reading `code` first would record
    /// `unknown` and turn the buyer's own 400 into a failover.
    #[test]
    fn a_documented_type_wins_over_an_undocumented_code_on_the_type_only_hosts() {
        let bad_request = |body: &[u8]| UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::copy_from_slice(body),
        };
        for base_url in [
            "https://api.groq.com/openai/v1",
            "https://inference.dahl.global/v1",
            "https://api.deepseek.com/v1",
        ] {
            let dep = dashscope_log_deployment(base_url);
            let error =
                bad_request(br#"{"error":{"code":"random","type":"invalid_request_error"}}"#);
            assert!(
                matches!(
                    refine_rejection(&dep, error),
                    UpstreamError::BadRequest {
                        status: StatusCode::BAD_REQUEST,
                        ..
                    }
                ),
                "{base_url}: the documented type must keep the 400 terminal"
            );
        }
    }

    /// OrcaRouter's free tier reports every rejection as `code=free_rate_limited`
    /// and puts the distinct cause in `metadata.reason`; the message is
    /// localized, so only that field is stable.
    #[test]
    fn orcarouter_free_window_parks_until_the_stated_reset() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let body = r#"{"error":{"message":"Free model capacity is limited right now.","type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate","retry_after_seconds":28800,"buy_credits_url":"https://orcarouter.ai/billing"}}}"#;
        // A daily window with eight hours left must survive the one-hour
        // backoff cap, or the leg is retried while its window is still full.
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                Bytes::copy_from_slice(body.as_bytes()),
                now
            ),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. }
                if reset == now + Duration::from_secs(28_800)
        ));

        // The same value is also sent as the Retry-After header; when the body
        // omits it the header is still authoritative.
        let body = r#"{"error":{"type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate"}}}"#;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("37"));
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::copy_from_slice(body.as_bytes()),
                now
            ),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. }
                if reset == now + Duration::from_secs(37)
        ));
    }

    #[test]
    fn orcarouter_free_rate_keeps_a_scoped_throttle_transient() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let body = r#"{"error":{"type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate"}}}"#;
        // An exhausted scoped window (`x-ratelimit-reset-requests`) describes a
        // per-minute throttle, not the free window's end, so it must not park
        // the credential. The hint survives on the deployment-local limit.
        let mut headers = HeaderMap::new();
        headers.insert(LIMIT_REMAINING_REQUESTS, HeaderValue::from_static("0"));
        headers.insert(LIMIT_RESET_REQUESTS, HeaderValue::from_static("6m"));
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::copy_from_slice(body.as_bytes()),
                now
            ),
            UpstreamError::RateLimited {
                retry_after: Some(wait)
            } if wait == Duration::from_secs(360)
        ));
    }

    #[test]
    fn orcarouter_late_free_rate_frame_keeps_only_the_remaining_header_wait() {
        let received = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = received + Duration::from_secs(30);
        let body = r#"{"choices":[],"error":{"type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate"}}}"#;
        // `Retry-After` counts from when the headers arrived; 30s are already
        // spent when the error frame lands, so only the remaining 30s may be
        // parked. Restarting the full minute over-parks every peer leg.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        assert!(matches!(
            classify_stream_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::copy_from_slice(body.as_bytes()),
                now,
                received
            ),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. }
                if reset == now + Duration::from_secs(30)
        ));
    }

    #[test]
    fn orcarouter_free_rate_keeps_a_generic_reset_transient() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let body = r#"{"error":{"type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate"}}}"#;
        // The IETF `x-ratelimit-reset` window hint does not end OrcaRouter's
        // free window either; only the body value or `Retry-After` can.
        let mut headers = HeaderMap::new();
        headers.insert(GENERIC_RESET, HeaderValue::from_static("90"));
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::copy_from_slice(body.as_bytes()),
                now
            ),
            UpstreamError::RateLimited {
                retry_after: Some(wait)
            } if wait == Duration::from_secs(90)
        ));
    }

    #[test]
    fn orcarouter_free_saturation_without_a_wait_is_a_transient_limit() {
        let body = r#"{"error":{"type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_rate"}}}"#;
        assert!(matches!(
            classify(429, body),
            UpstreamError::RateLimited { retry_after: None }
        ));
        // A zero or malformed wait carries no window end, so it is the same
        // saturation case rather than an immediate retry.
        for body in [
            r#"{"error":{"code":"free_rate_limited","metadata":{"reason":"err_free_rate","retry_after_seconds":0}}}"#,
            r#"{"error":{"code":"free_rate_limited","metadata":{"reason":"err_free_rate","retry_after_seconds":"37"}}}"#,
        ] {
            assert!(
                matches!(
                    classify(429, body),
                    UpstreamError::RateLimited { retry_after: None }
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn orcarouter_free_access_denial_parks_only_that_leg() {
        // retryable: false — the workspace is not eligible for free access at
        // all, so this leg never serves until the config changes. Parking the
        // leg (not the credential) keeps sibling quotas and paid legs alive.
        let body = r#"{"error":{"message":"Free access denied.","type":"rate_limit_error","code":"free_rate_limited","metadata":{"reason":"err_free_access_denied","retryable":false,"buy_credits_url":"https://orcarouter.ai/billing"}}}"#;
        assert!(matches!(
            classify(429, body),
            UpstreamError::NotProvisioned { .. }
        ));
    }

    #[test]
    fn orcarouter_free_prompt_cap_is_a_non_retryable_bad_request() {
        // A 400, deliberately: the same oversized prompt fails identically
        // forever, so it must not enter the 429 retry path.
        let body = r#"{"error":{"message":"Prompt exceeds the free tier limit.","type":"invalid_request_error","code":"free_rate_limited","metadata":{"reason":"err_free_prompt_cap","retryable":false}}}"#;
        assert!(matches!(
            classify(400, body),
            UpstreamError::BadRequest { status, .. } if status == StatusCode::BAD_REQUEST
        ));
    }

    #[test]
    fn orcarouter_unknown_reason_keeps_generic_429_behaviour() {
        // Only `metadata.reason` decides; an unrecognized value, or another
        // provider that happens to use `metadata.reason`, keeps the generic
        // retry-hint path instead of being parked or denied.
        let body = r#"{"error":{"code":"free_rate_limited","metadata":{"reason":"err_free_something_new"}}}"#;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::copy_from_slice(body.as_bytes()),
                SystemTime::UNIX_EPOCH
            ),
            UpstreamError::RateLimited {
                retry_after: Some(wait)
            } if wait == Duration::from_secs(5)
        ));
        let other = r#"{"error":{"code":"provider_specific","metadata":{"reason":"err_free_rate","retry_after_seconds":60}}}"#;
        assert!(matches!(
            classify(429, other),
            UpstreamError::RateLimited { retry_after: None }
        ));
    }

    #[test]
    fn gemini_quota_details_distinguish_daily_limits_and_prefer_retry_info() {
        let now = SystemTime::UNIX_EPOCH;
        for (quota_id, delay, daily, wait) in [
            (
                "GenerateRequestsPerMinutePerProjectPerModel-FreeTier",
                "3.125s",
                false,
                3125,
            ),
            (
                "GenerateRequestsPerDayPerProjectPerModel-FreeTier",
                "3600s",
                true,
                3_600_000,
            ),
            (
                "GenerateRequestsPerMinutePerProjectPerModel-FreeTier",
                "bad",
                false,
                8000,
            ),
            (
                "GenerateRequestsPerMinutePerProjectPerModel-FreeTier",
                "0s",
                false,
                8000,
            ),
        ] {
            let payload = serde_json::json!([{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[
                {"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":quota_id}]},
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":delay}
            ]}}]);
            let mut headers = HeaderMap::new();
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static("8"));
            let error = classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::from(payload.to_string()),
                now,
            );
            let wait = Duration::from_millis(wait);
            match error {
                UpstreamError::QuotaExhausted { reset_at, .. } if daily => {
                    assert_eq!(reset_at, Some(now + wait))
                }
                UpstreamError::RateLimited { retry_after } if !daily => {
                    assert_eq!(retry_after, Some(wait))
                }
                other => panic!("unexpected error for {quota_id}: {other:?}"),
            }
        }
    }

    #[test]
    fn gemini_invalid_api_key_400_is_a_rejected_credential() {
        for body in [
            r#"[{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}]"#,
            r#"{"error":{"code":400,"message":"Please pass a valid API key","status":"INVALID_ARGUMENT"}}"#,
        ] {
            assert!(matches!(
                classify(400, body),
                UpstreamError::Auth { refreshable: false }
            ));
        }
        assert!(matches!(
            classify(
                400,
                r#"{"error":{"code":400,"message":"Invalid value for temperature","status":"INVALID_ARGUMENT"}}"#
            ),
            UpstreamError::BadRequest { .. }
        ));
    }

    #[test]
    fn waf_html_403_is_transient_not_an_auth_failure() {
        for body in [
            "<!DOCTYPE html>\n<html><title>Attention Required! | Cloudflare</title></html>",
            "  <html>blocked</html>",
        ] {
            assert!(matches!(
                classify(403, body),
                UpstreamError::Server { status, .. } if status == StatusCode::FORBIDDEN
            ));
        }
        for body in [r#"{"error":{"message":"forbidden"}}"#, "Forbidden", ""] {
            assert!(matches!(
                classify(403, body),
                UpstreamError::Auth { refreshable: false }
            ));
        }
        assert!(matches!(
            classify(401, "<html>login</html>"),
            UpstreamError::Auth { refreshable: true }
        ));
    }

    /// AutoClaw's gateway reports its service codes in a top-level
    /// `{"code":N}` envelope on a 403, with no `error` object.
    #[test]
    fn autoclaw_envelope_codes_on_403_classify_without_an_error_object() {
        // 810000: credit spent, a quota with no reported reset time.
        assert!(matches!(
            classify(403, r#"{"code":810000,"msg":"credit exhausted"}"#),
            UpstreamError::QuotaExhausted { reset_at: None, .. }
        ));
        // 410004 / 410005: banned or deleted account, never refreshable.
        for code in [410004, 410005] {
            assert!(matches!(
                classify(403, &format!(r#"{{"code":{code},"msg":"account"}}"#)),
                UpstreamError::Auth { refreshable: false }
            ));
        }
        // 810001 is a rate limit and honors the `retry-after-ms` hint.
        let error = classify_error(
            StatusCode::FORBIDDEN,
            &HeaderMap::from_iter([(
                HeaderName::from_static("retry-after-ms"),
                HeaderValue::from_static("7000"),
            )]),
            Bytes::from_static(br#"{"code":810001,"msg":"slow down"}"#),
            SystemTime::UNIX_EPOCH,
        );
        assert!(matches!(
            error,
            UpstreamError::RateLimited { retry_after: Some(wait) } if wait == Duration::from_secs(7)
        ));
        // Other codes keep the plain 403 handling.
        assert!(matches!(
            classify(403, r#"{"code":820005,"msg":"migration window"}"#),
            UpstreamError::Auth { refreshable: false }
        ));
        // An `error` object still wins over a coincidental top-level code.
        assert!(matches!(
            classify(
                403,
                r#"{"code":810000,"error":{"code":"no_api_allowance"}}"#,
            ),
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN,
            }
        ));
    }

    /// The top-level code is read only when the body has no `error` object.
    /// An `error` code no rule knows still falls to the plain 403 refusal.
    #[test]
    fn autoclaw_envelope_code_is_ignored_when_the_body_has_an_error_object() {
        for code in [810001, 410004] {
            assert!(
                matches!(
                    classify(
                        403,
                        &format!(r#"{{"code":{code},"error":{{"code":"invalid_api_key"}}}}"#),
                    ),
                    UpstreamError::Auth { refreshable: false }
                ),
                "top-level code {code} must not classify a body with an error object"
            );
        }
    }

    #[test]
    fn request_carries_a_default_user_agent_unless_the_deployment_sets_one() {
        use futures_util::FutureExt;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        let adapter = OpenAiCompat::new("openai_compat");
        let mut deployment = Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: "https://example.com/v1".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "m".into(),
            stream: false,
            body: Bytes::from_static(br#"{"model":"m","messages":[]}"#),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let build = |dep: &Deployment| {
            adapter
                .build_request(&req, dep, &AuthMaterial::None)
                .now_or_never()
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            build(&deployment).headers()[header::USER_AGENT],
            concat!("llmux/", env!("CARGO_PKG_VERSION"))
        );
        deployment
            .headers
            .insert(header::USER_AGENT, HeaderValue::from_static("custom/1"));
        assert_eq!(build(&deployment).headers()[header::USER_AGENT], "custom/1");
    }

    /// A tracker that also carries a check-in state, standing in for the
    /// check-in procedure whose values are not analysed yet.
    struct CheckinTracker {
        headers: Vec<(&'static str, String)>,
    }

    #[async_trait]
    impl llmux_types::ClientVersionTracker for CheckinTracker {
        fn header(&self) -> &'static str {
            "x-deepai-code-theos"
        }

        fn current(&self) -> Option<Arc<str>> {
            None
        }

        async fn refresh(&self) -> Result<Option<Arc<str>>, llmux_types::TrackerError> {
            Ok(None)
        }

        fn checkin_headers(&self) -> Vec<(&'static str, String)> {
            self.headers.clone()
        }
    }

    /// The adapter carries the check-in and proof headers a tracker holds,
    /// and nothing when it holds none. The slot is wired here; the values
    /// are the check-in procedure's to supply.
    #[test]
    fn check_in_headers_from_the_tracker_are_sent_with_the_request() {
        use futures_util::FutureExt;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        let tracker = Arc::new(CheckinTracker {
            headers: vec![
                ("x-deepai-code-proof", "proof-value".to_owned()),
                ("x-deepai-code-machine", "machine-value".to_owned()),
            ],
        });
        let adapter = OpenAiCompat::with_version_tracker(provider::DEEPAI_CODE, tracker);
        let deployment = Deployment {
            headers: HeaderMap::new(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: "https://api.deepai.org/deepai_code".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "m".into(),
            stream: false,
            body: Bytes::from_static(br#"{"model":"m","messages":[]}"#),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let auth = AuthMaterial::None;
        let request = adapter
            .build_request(&req, &deployment, &auth)
            .now_or_never()
            .unwrap()
            .unwrap();
        let headers = request.headers();
        assert_eq!(headers["x-deepai-code-proof"], "proof-value");
        assert_eq!(headers["x-deepai-code-machine"], "machine-value");
        assert!(
            !headers.contains_key("x-deepai-code-theos"),
            "no lane, no header"
        );

        // No check-in state: nothing is added, so a deployment header by that
        // name is left as configured.
        let empty = OpenAiCompat::with_version_tracker(
            provider::DEEPAI_CODE,
            Arc::new(CheckinTracker {
                headers: Vec::new(),
            }),
        );
        let request = empty
            .build_request(&req, &deployment, &auth)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert!(!request.headers().contains_key("x-deepai-code-proof"));
    }

    /// A tracker whose observed value the test moves by hand between builds,
    /// standing in for the state file a feed-backed tracker re-reads.
    struct StaticTracker {
        header: &'static str,
        value: std::sync::Mutex<Option<Arc<str>>>,
    }

    #[async_trait]
    impl llmux_types::ClientVersionTracker for StaticTracker {
        fn header(&self) -> &'static str {
            self.header
        }

        fn current(&self) -> Option<Arc<str>> {
            self.value.lock().unwrap().clone()
        }

        async fn refresh(&self) -> Result<Option<Arc<str>>, llmux_types::TrackerError> {
            Ok(self.current())
        }
    }

    #[test]
    fn tracked_client_version_replaces_the_deployment_header_value() {
        use futures_util::FutureExt;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        let tracker = Arc::new(StaticTracker {
            header: "x-deepai-code-theos",
            value: std::sync::Mutex::new(Some("8".into())),
        });
        let adapter = OpenAiCompat::with_version_tracker(provider::DEEPAI_CODE, tracker.clone());
        assert!(adapter.version_tracker().is_some());
        let mut deployment = Deployment {
            headers: HeaderMap::new(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: "https://api.deepai.org/deepai_code".parse().unwrap(),
            upstream_model: "m".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        // The deployment header carries the value the bundle shipped with;
        // the tracker's observed value is what goes on the wire.
        deployment
            .headers
            .insert("x-deepai-code-theos", HeaderValue::from_static("7"));
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "m".into(),
            stream: false,
            body: Bytes::from_static(br#"{"model":"m","messages":[]}"#),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let build = |dep: &Deployment| {
            adapter
                .build_request(&req, dep, &AuthMaterial::None)
                .now_or_never()
                .unwrap()
                .unwrap()
        };
        assert_eq!(build(&deployment).headers()["x-deepai-code-theos"], "8");
        // The observed value changes (new state file): the next build sends it
        // without any code or configuration change.
        *tracker.value.lock().unwrap() = Some("9".into());
        assert_eq!(build(&deployment).headers()["x-deepai-code-theos"], "9");
        // A tracker without an observed value leaves the deployment header.
        *tracker.value.lock().unwrap() = None;
        assert_eq!(build(&deployment).headers()["x-deepai-code-theos"], "7");
    }

    #[test]
    fn classifies_status_even_without_a_valid_body() {
        for body in ["", "not json", r#"{"error":null}"#] {
            assert!(matches!(
                classify(401, body),
                UpstreamError::Auth { refreshable: true }
            ));
            assert!(matches!(
                classify(403, body),
                UpstreamError::Auth { refreshable: false }
            ));
            // A 402 with no readable body is not known to be a spent
            // balance: it keeps the quota cooldown rather than parking the
            // credential through the ledger (fail closed).
            assert!(matches!(
                classify(402, body),
                UpstreamError::QuotaExhausted { .. }
            ));
            assert!(matches!(classify(408, body), UpstreamError::Timeout));
            assert!(matches!(
                classify(429, body),
                UpstreamError::RateLimited { retry_after: None }
            ));
            for status in [500, 503, 529, 599] {
                assert!(
                    matches!(classify(status, body), UpstreamError::Server { status: s, .. } if s.as_u16() == status)
                );
            }
            for status in [400, 413] {
                assert!(
                    matches!(classify(status, body), UpstreamError::BadRequest { status: s, body: b } if s.as_u16() == status && b == body)
                );
            }
            // A 404 or 422 is the deployment refusing the request whatever
            // the body says: the status alone carries that (G).
            for status in [404, 422] {
                assert!(
                    matches!(classify(status, body), UpstreamError::ProviderRejected { status: s, body: b } if s.as_u16() == status && b == body)
                );
            }
            assert!(matches!(
                classify(302, body),
                UpstreamError::Server {
                    status: StatusCode::BAD_GATEWAY,
                    ..
                }
            ));
        }
    }

    #[test]
    fn a_402_is_a_balance_park_unless_the_body_says_subscription() {
        // The two 402 kinds decide revival: a balance 402 is re-checked by
        // the free-limit ledger's timer, a subscription 402 never is.
        let balance = classify(
            402,
            r#"{"error":{"code":"insufficient_balance","message":"Not enough credits"}}"#,
        );
        assert!(
            matches!(
                balance,
                UpstreamError::BalanceSpent {
                    subscription_only: false,
                    ..
                }
            ),
            "{balance:?}"
        );
        for body in [
            r#"{"error":{"code":"model_requires_subscription","message":"This model requires an active subscription"}}"#,
            // Case-insensitive, and the word may sit anywhere in the message.
            r#"{"error":{"message":"Subscribe to a plan to use this model (SUBSCRIPTION required)"}}"#,
            r#"{"error":{"type":"subscription_required"}}"#,
        ] {
            let error = classify(402, body);
            assert!(
                matches!(
                    error,
                    UpstreamError::BalanceSpent {
                        subscription_only: true,
                        ..
                    }
                ),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn a_balance_code_in_any_letter_case_is_a_balance_park() {
        // Providers differ in how they spell the code: the same code may
        // arrive upper-cased or mixed-case, and it is still a spent balance.
        for body in [
            r#"{"error":{"code":"INSUFFICIENT_BALANCE","message":"Payment required"}}"#,
            r#"{"error":{"type":"Insufficient_Credits","message":"Payment required"}}"#,
        ] {
            let error = classify(402, body);
            assert!(
                matches!(
                    error,
                    UpstreamError::BalanceSpent {
                        subscription_only: false,
                        ..
                    }
                ),
                "{body} -> {error:?}"
            );
        }
    }

    #[test]
    fn a_402_that_names_a_quota_window_keeps_the_cooldown() {
        // The plan's allowance (not a balance) refills on a window: the
        // 402 stays a quota exhaustion with its reset hint.
        let now = SystemTime::UNIX_EPOCH;
        for body in [
            r#"{"error":{"code":"insufficient_quota","message":"Monthly quota exceeded. Top up to continue."}}"#,
            r#"{"error":{"code":"spend_limit_exceeded","message":"monthly spend limit reached"}}"#,
            r#"{"error":{"message":"quota"}}"#,
            r#"{"error":{"type":"insufficient_quota"}}"#,
            // OpenCode's free-tier allowance is a daily window, not a balance.
            r#"{"error":{"type":"FreeUsageLimitError","message":"opencode: [FreeUsageLimitError] free usage limit reached"}}"#,
        ] {
            assert!(
                matches!(
                    classify_error(
                        StatusCode::PAYMENT_REQUIRED,
                        &HeaderMap::new(),
                        Bytes::from_static(body.as_bytes()),
                        now
                    ),
                    UpstreamError::QuotaExhausted { .. }
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn recognizes_quota_and_context_markers() {
        for field in ["code", "type"] {
            for marker in [
                "insufficient_quota",
                "quota_exceeded",
                "quota_exhausted",
                "billing_hard_limit_reached",
                "billing_not_active",
                "insufficient_balance",
                "credit_balance_too_low",
                "credits_exhausted",
            ] {
                let body = format!(r#"{{"error":{{"{field}":"{marker}"}}}}"#);
                assert!(
                    matches!(classify(429, &body), UpstreamError::QuotaExhausted { .. }),
                    "{body}"
                );
            }
        }
        for status in [400, 413, 422] {
            for details in [
                r#""code":"context_length_exceeded""#,
                r#""message":"Maximum context length is 4096""#,
                r#""message":"Too many tokens in prompt""#,
            ] {
                assert!(matches!(
                    classify(status, &format!(r#"{{"error":{{{details}}}}}"#)),
                    UpstreamError::ContextLength
                ));
            }
        }
        assert!(matches!(
            classify(400, r#"{"error":{"message":"invalid token"}}"#),
            UpstreamError::BadRequest { .. }
        ));
    }

    #[test]
    fn static_keys_refuse_unresolved_secret_references() {
        // A `file:`/`env:` reference that was never resolved by the config
        // loader must not be sent as a bearer token: it is a config error.
        for key in [
            "file:/run/secrets/key",
            "file:relative/key",
            "env:MY_KEY",
            "FILE:/run/secrets/key",
        ] {
            assert!(
                matches!(StaticKey::bearer(key), Err(BuildError::InvalidAuth)),
                "{key}"
            );
            assert!(
                matches!(
                    StaticKey::header(header::AUTHORIZATION, &format!("Bearer {key}")),
                    Err(BuildError::InvalidAuth)
                ),
                "{key}"
            );
        }
        // A resolved secret that merely contains the word is still accepted.
        assert!(StaticKey::bearer("sk-file:env").is_ok());
        // An empty bearer prefix with a raw reference is refused too.
        assert!(matches!(
            apply_auth(
                &mut HeaderMap::new(),
                &AuthMaterial::Bearer("file:/run/secrets/key".into()),
                header::AUTHORIZATION,
                "Bearer "
            ),
            Err(BuildError::InvalidAuth)
        ));
    }

    #[test]
    fn classifies_client_version_and_arrearage_without_calling_them_auth() {
        // Fixed table rows: 426 is a client-version refusal (the leg is
        // parked, the credential is fine), and Alibaba's 400 `Arrearage` is
        // an account in arrears (credential quota, refills at 00:00 UTC).
        // Neither may be reported as `auth`, which would disable the key.
        let now = SystemTime::UNIX_EPOCH;
        let classify = |status: u16, body: &[u8]| {
            classify_error(
                StatusCode::from_u16(status).unwrap(),
                &HeaderMap::new(),
                Bytes::copy_from_slice(body),
                now,
            )
        };
        let upgrade =
            br#"{"error":{"code":"lane_version_unsupported","message":"please upgrade your app"}}"#;
        assert!(matches!(
            classify(426, upgrade),
            UpstreamError::ClientVersion
        ));
        assert!(!matches!(
            classify(426, upgrade),
            UpstreamError::Auth { .. }
        ));
        for field in ["code", "type"] {
            for marker in ["Arrearage", "arrearage", "ARREARAGE"] {
                let body = format!(r#"{{"error":{{"{field}":"{marker}"}}}}"#);
                assert!(
                    matches!(
                        classify(400, body.as_bytes()),
                        UpstreamError::QuotaExhausted { .. }
                    ),
                    "{body}"
                );
                assert!(!matches!(
                    classify(400, body.as_bytes()),
                    UpstreamError::BadRequest { .. } | UpstreamError::Auth { .. }
                ));
            }
        }
        // A message-only Arrearage still parks the credential.
        assert!(matches!(
            classify(
                400,
                br#"{"error":{"message":"Arrearage: account balance is negative"}}"#
            ),
            UpstreamError::QuotaExhausted { .. }
        ));
        // A plain 401 remains an auth failure.
        assert!(matches!(
            classify(401, br#"{"error":{"code":"invalid_api_key"}}"#),
            UpstreamError::Auth { refreshable: true }
        ));
        // An echoed parameter name is not account state: the request is
        // malformed, and the credential is not parked.
        assert!(matches!(
            classify(
                400,
                br#"{"error":{"code":"invalid_parameter","message":"Unsupported parameter: 'arrearage'"}}"#
            ),
            UpstreamError::BadRequest { .. }
        ));
    }

    /// An account in arrears is quota state whatever status carries it: a
    /// 401 or 403 `Arrearage` body must park the credential until the quota
    /// refills, not disable it as an authentication failure.
    #[test]
    fn arrearage_on_an_auth_status_is_quota_not_auth() {
        let now = SystemTime::UNIX_EPOCH;
        for status in [401, 403] {
            for field in ["code", "type"] {
                for marker in ["Arrearage", "arrearage"] {
                    let body = format!(r#"{{"error":{{"{field}":"{marker}"}}}}"#);
                    let error = classify_error(
                        StatusCode::from_u16(status).unwrap(),
                        &HeaderMap::new(),
                        Bytes::copy_from_slice(body.as_bytes()),
                        now,
                    );
                    assert!(
                        matches!(error, UpstreamError::QuotaExhausted { .. }),
                        "{status} {body}: {error:?}"
                    );
                    assert!(
                        !matches!(error, UpstreamError::Auth { .. }),
                        "{status} {body} must not disable the credential: {error:?}"
                    );
                }
            }
        }
        // A message-only Arrearage on a 403 parks as well.
        assert!(matches!(
            classify_error(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Bytes::from_static(
                    br#"{"error":{"message":"Arrearage: account balance is negative"}}"#
                ),
                now,
            ),
            UpstreamError::QuotaExhausted { .. }
        ));
        // Control: the same statuses without arrears stay auth failures.
        for status in [401, 403] {
            assert!(matches!(
                classify_error(
                    StatusCode::from_u16(status).unwrap(),
                    &HeaderMap::new(),
                    Bytes::from_static(br#"{"error":{"code":"invalid_api_key"}}"#),
                    now,
                ),
                UpstreamError::Auth { .. }
            ));
        }
    }

    #[test]
    fn an_unresolved_reference_hides_behind_no_bearer_spelling() {
        for value in [
            "Bearer file:/run/secret",
            "bearer file:/run/secret",
            "BEARER file:/run/secret",
            "Bearer ENV:KEY",
            "bEaReR env:KEY",
            "Bearer  file:/run/secret",
            "Bearer\tfile:/run/secret",
            "Bearer \t env:KEY",
        ] {
            assert!(
                reject_unresolved_secret_reference(value).is_err(),
                "{value}"
            );
        }
        assert!(reject_unresolved_secret_reference("Bearer sk-live-abc").is_ok());
    }

    #[test]
    fn parses_bounded_durations_and_rejects_malformed_values() {
        for (value, millis) in [
            ("1s", 1000),
            ("6m0s", 360000),
            ("20ms", 20),
            ("1h2m3.5s", 3723500),
            ("0s", 0),
        ] {
            assert_eq!(
                parse_duration(value),
                Some(Duration::from_millis(millis)),
                "{value}"
            );
        }
        for value in ["", "-1s", "NaNs", "1", "1s garbage", "1.2.3s", "1xs"] {
            assert_eq!(parse_duration(value), None, "{value}");
        }
        assert_eq!(
            parse_duration("999999999999999999999999h"),
            Some(MAX_RESET_HINT)
        );
    }

    #[test]
    fn deepai_code_theos_refusals_have_their_own_scopes() {
        let now = SystemTime::UNIX_EPOCH;
        assert!(matches!(
            classify_error(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Bytes::from_static(
                    br#"{"error":{"code":"theos_exhausted","message":"Daily Theos are spent."}}"#
                ),
                now
            ),
            UpstreamError::QuotaExhausted { reset_at: None, .. }
        ));
        // A spent balance still carries the account's refresh hint, so the
        // credential-wide park ends when the upstream says the balance refills
        // instead of waiting for a generic fallback.
        assert!(matches!(
            classify_error(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Bytes::from_static(
                    br#"{"error":{"code":"theos_exhausted","message":"Daily Theos are spent.","refresh_at":"1970-01-01T00:01:40+00:00"}}"#
                ),
                now
            ),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. }
                if reset == now + Duration::from_secs(100)
        ));
        assert!(matches!(
            classify_error(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Bytes::from_static(
                    br#"{"error":{"type":"theos_insufficient","message":"Not enough Theos."}}"#
                ),
                now
            ),
            UpstreamError::DeploymentQuotaExhausted { reset_at: None, .. }
        ));
        assert!(matches!(
            classify_error(
                StatusCode::FORBIDDEN,
                &HeaderMap::new(),
                Bytes::from_static(
                    br#"{"error":{"type":"theos_insufficient","message":"Not enough Theos.","refresh_at":"1970-01-01T00:01:40+00:00"}}"#
                ),
                now
            ),
            UpstreamError::DeploymentQuotaExhausted { reset_at: Some(reset), .. }
                if reset == now + Duration::from_secs(100)
        ));
    }

    /// The 401 `not_available`: the provider classed this server's address
    /// as VPN or proxy traffic. No retry from the same address changes the
    /// answer, so the leg parks and the key stays enabled: a 401 that is
    /// not an auth failure must not disable a key that is valid.
    #[test]
    fn deepai_code_401_not_available_is_a_network_location_refusal_not_an_auth_failure() {
        let now = SystemTime::UNIX_EPOCH;
        let error = classify_error(
            StatusCode::UNAUTHORIZED,
            &HeaderMap::new(),
            Bytes::from_static(
                br#"{"error":{"code":"not_available","message":"Service not available from your network location."}}"#,
            ),
            now,
        );
        assert!(
            matches!(
                error,
                UpstreamError::NotProvisioned {
                    detail: llmux_types::not_provisioned::PLAN
                }
            ),
            "{error:?}"
        );
    }

    /// A refusal DeepAI Code ties to the client's machine or check-in
    /// (`machine_required`, `check_in_refused`) is not repaired by a lane
    /// value. The gateway does not imitate the app's check-in or its proof
    /// headers, so the leg parks for a person to decide: no retry, no
    /// version refresh, and the key stays enabled. It is not an auth
    /// failure, which would disable a key that is valid.
    #[test]
    fn deepai_code_machine_and_check_in_refusals_park_the_leg_without_a_retry() {
        let now = SystemTime::UNIX_EPOCH;
        for status in [StatusCode::FORBIDDEN, StatusCode::UNAUTHORIZED] {
            for (body, detail) in [
                (
                    r#"{"error":{"code":"machine_required","message":"Restart DeepAI Code."}}"#,
                    llmux_types::not_provisioned::CHECKIN_PROOF_REQUIRED,
                ),
                (
                    r#"{"error":{"type":"check_in_refused","message":"Check in again."}}"#,
                    llmux_types::not_provisioned::CHECKIN_PROOF_REQUIRED,
                ),
                (
                    r#"{"error":{"code":"machine_bound","message":"This key is bound to another machine."}}"#,
                    llmux_types::not_provisioned::PLAN,
                ),
                (
                    r#"{"error":{"code":"network_bound","message":"This key is bound to another network."}}"#,
                    llmux_types::not_provisioned::PLAN,
                ),
            ] {
                let error = classify_error(
                    status,
                    &HeaderMap::new(),
                    Bytes::from_static(body.as_bytes()),
                    now,
                );
                // The park is read apart by its detail: a check-in or proof
                // refusal names what the gateway is missing, a machine or
                // network binding stays a plain park.
                assert!(
                    matches!(error, UpstreamError::NotProvisioned { detail: named } if named == detail),
                    "{status} {body}: {error:?}"
                );
            }
        }
    }

    /// DeepAI Code started refusing old client lanes on 2026-12-03 with
    /// 426 `lane_version_unsupported` ("This version of DeepAI Code is no
    /// longer supported. Please update the app."). The production log showed
    /// it as `auth:401` nine times in a row, every time for one free
    /// `claude-haiku-5.5` request, because the refusal landed on the generic
    /// client-error branch. It is not a key problem: the key is fine and the
    /// lane header is a deployment header. It is a client-version refusal:
    /// the executor re-reads the leg's version tracker once and retries, and
    /// parks the leg (never the credential) when the refusal persists.
    #[test]
    fn deepai_code_lane_version_refusal_parks_the_leg_not_the_key() {
        let now = SystemTime::UNIX_EPOCH;
        let body = Bytes::from_static(
            br#"{"error":{"code":"lane_version_unsupported","message":"This version of DeepAI Code is no longer supported. Please update the app."}}"#,
        );
        // The observed status is 426; the code is also matched on 401 and
        // 403 so a status change cannot turn it back into a credential
        // failure.
        for status in [
            StatusCode::UPGRADE_REQUIRED,
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED,
        ] {
            let error = classify_error(status, &HeaderMap::new(), body.clone(), now);
            assert!(
                matches!(error, UpstreamError::ClientVersion),
                "{status}: {error:?}"
            );
        }
        // A 426 without the code is still a client-version refusal.
        assert!(matches!(
            classify_error(
                StatusCode::UPGRADE_REQUIRED,
                &HeaderMap::new(),
                Bytes::from_static(b"{\"error\":{\"message\":\"upgrade required\"}}"),
                now
            ),
            UpstreamError::ClientVersion
        ));
        // The 401 the production log showed is not this refusal: a bare 401
        // stays a refreshable auth failure.
        assert!(matches!(
            classify_error(
                StatusCode::UNAUTHORIZED,
                &HeaderMap::new(),
                Bytes::from_static(b"{\"error\":{\"message\":\"invalid api key\"}}"),
                now
            ),
            UpstreamError::Auth { refreshable: true }
        ));
    }

    #[test]
    fn a_403_rate_limit_error_is_transient_not_a_dead_credential() {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("17"));
        for body in [
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests, retry later."}}"#,
            r#"{"error":{"type":"rate_limit_exceeded","message":"Too many requests, retry later."}}"#,
        ] {
            assert!(
                matches!(
                    classify_error(
                        StatusCode::FORBIDDEN,
                        &headers,
                        Bytes::copy_from_slice(body.as_bytes()),
                        SystemTime::UNIX_EPOCH,
                    ),
                    UpstreamError::RateLimited { retry_after: Some(wait) }
                        if wait == Duration::from_secs(17)
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn rate_limit_scope_and_retry_precedence() {
        let mut headers = HeaderMap::new();
        let now = SystemTime::UNIX_EPOCH;
        let body =
            Bytes::from_static(br#"{"error":{"message":"Rate limit on tokens per minute"}}"#);
        let check = |headers: &HeaderMap, wait| {
            assert!(
                matches!(classify_error(StatusCode::TOO_MANY_REQUESTS, headers, body.clone(), now), UpstreamError::RateLimited { retry_after: w, .. } if w == wait)
            );
        };
        check(&headers, None);
        headers.insert(LIMIT_RESET_TOKENS, HeaderValue::from_static("20ms"));
        check(&headers, Some(Duration::from_millis(20)));
        headers.insert(LIMIT_REMAINING_REQUESTS, HeaderValue::from_static("0"));
        headers.insert(LIMIT_RESET_REQUESTS, HeaderValue::from_static("6m0s"));
        check(&headers, Some(Duration::from_secs(360)));
        headers.insert("retry-after-ms", HeaderValue::from_static("1250"));
        check(&headers, Some(Duration::from_millis(1250)));
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        check(&headers, Some(Duration::from_secs(2)));
        assert!(
            matches!(classify_error(StatusCode::TOO_MANY_REQUESTS, &headers, Bytes::from_static(br#"{"error":{"code":"insufficient_quota"}}"#), now), UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == now + Duration::from_secs(2))
        );
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("bad"));
        headers.insert("retry-after-ms", HeaderValue::from_static("NaN"));
        check(&headers, Some(Duration::from_secs(360)));
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_static("999999999999999999999999"),
        );
        check(&headers, Some(MAX_RETRY));
    }

    #[test]
    fn alibaba_free_tier_only_parks_the_model_leg_not_the_key() {
        // S1/S2: Alibaba refuses a model whose free allowance is spent while
        // the account is on "free quota only". Per model, so the leg parks
        // and the credential's other models keep serving; never a key
        // refusal, never a buyer refusal.
        for status in [403, 429] {
            let error = classify(
                status,
                r#"{"error":{"code":"AllocationQuota.FreeTierOnly","message":"The free tier of the model has been exhausted."}}"#,
            );
            assert!(
                matches!(error, UpstreamError::DeploymentQuotaExhausted { .. }),
                "{status}: {error:?}"
            );
            // The refusal is about one model on one account, and the body
            // is the only evidence the operator gets: it reaches the log.
            let UpstreamError::DeploymentQuotaExhausted { body, .. } = &error else {
                panic!("{status}: not a deployment quota refusal: {error:?}");
            };
            assert!(
                String::from_utf8_lossy(body).contains("free tier of the model has been exhausted"),
                "{status}: the refusal keeps its body, got {body:?}"
            );
        }
    }

    #[test]
    fn a_spent_balance_402_is_classified_for_the_leg_state_record() {
        // #301 classifies a 402 as `BalanceSpent` on main; this PR relies
        // on that and records the leg. The CanTrust shape: a free-marked
        // model answered 402 with a spent balance.
        assert!(matches!(
            classify(
                402,
                r#"{"error":{"code":"insufficient_balance","message":"need 921.87, have 0"}}"#
            ),
            UpstreamError::BalanceSpent {
                subscription_only: false,
                ..
            }
        ));
        // "subscription", any case, anywhere: the model needs a plan this
        // key lacks, not a balance the gateway records as spent.
        for body in [
            r#"{"error":{"message":"This model requires an active subscription."}}"#,
            r#"{"error":{"code":"subscription_required","message":"subscribe to use"}}"#,
            r#"{"error":"Upgrade your Subscription"}"#,
        ] {
            let error = classify(402, body);
            assert!(
                matches!(
                    error,
                    UpstreamError::BalanceSpent {
                        subscription_only: true,
                        ..
                    }
                ),
                "{body:?} -> {error:?}"
            );
        }
    }

    #[test]
    fn quota_reset_hints_longer_than_a_week_survive_parsing() {
        let now = SystemTime::UNIX_EPOCH;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("2592000"));
        // A 402 with a 30-day hint parks for the reported window; the
        // cooldown policy's quota_max — not the generic retry cap — bounds it.
        assert!(matches!(
            classify_error(StatusCode::PAYMENT_REQUIRED, &headers, Bytes::from_static(br#"{"error":{"message":"quota"}}"#), now),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == now + Duration::from_secs(2_592_000)
        ));
        // Proactive reset headers keep their full length too.
        let adapter = OpenAiCompat::new("test");
        let mut headers = HeaderMap::new();
        headers.insert(LIMIT_RESET_REQUESTS, HeaderValue::from_static("30d"));
        assert_eq!(
            adapter.observe_limits(&headers).unwrap().reset_requests,
            Some(Duration::from_secs(30 * 86_400))
        );
    }

    #[test]
    fn generic_rate_limit_headers_feed_observation_and_429_wait() {
        // Test-local names keep this regression compilable on the parent
        // implementation, where the production generic constants do not exist.
        const TEST_GENERIC_REMAINING: &str = "x-ratelimit-remaining";
        const TEST_GENERIC_RESET: &str = "x-ratelimit-reset";
        // IETF-style family (`x-ratelimit-{limit,remaining,reset}`) as sent by
        // AI Horde: `reset` is a unix-epoch second, `remaining` counts the
        // shared request window.
        let adapter = OpenAiCompat::new("test");
        let now = SystemTime::now();
        let epoch_secs = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 60;
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("90"));
        headers.insert(TEST_GENERIC_REMAINING, HeaderValue::from_static("0"));
        headers.insert(
            TEST_GENERIC_RESET,
            HeaderValue::from_str(&epoch_secs.to_string()).unwrap(),
        );
        assert_eq!(
            adapter
                .observe_limits(&headers)
                .map(|observed| observed.remaining_requests),
            Some(Some(0))
        );
        let observed = adapter.observe_limits(&headers).unwrap();
        let wait = observed.reset_requests.unwrap();
        assert!(
            wait > Duration::from_secs(50) && wait <= Duration::from_secs(61),
            "{wait:?}"
        );
        assert_eq!(observed.remaining_tokens, None);

        // A plain integer below the epoch bound is delta-seconds.
        headers.insert(TEST_GENERIC_RESET, HeaderValue::from_static("90"));
        assert_eq!(
            adapter.observe_limits(&headers).unwrap().reset_requests,
            Some(Duration::from_secs(90))
        );

        // An exhausted generic window picks the request scope and resets the
        // 429 wait from the epoch hint.
        let err = classify_error(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Bytes::from_static(br#"{"error":{"message":"rate limited"}}"#),
            now,
        );
        assert!(
            matches!(err, UpstreamError::RateLimited { retry_after: Some(wait), .. } if wait == Duration::from_secs(90)),
            "{err:?}"
        );

        // OpenAI-family headers keep precedence over the generic ones.
        headers.insert(LIMIT_REMAINING_REQUESTS, HeaderValue::from_static("5"));
        headers.insert(LIMIT_RESET_REQUESTS, HeaderValue::from_static("6m0s"));
        let observed = adapter.observe_limits(&headers).unwrap();
        assert_eq!(observed.remaining_requests, Some(5));
        assert_eq!(observed.reset_requests, Some(Duration::from_secs(360)));

        // Mixed families keep scoped classification precedence: an exhausted
        // token window wins over a healthy explicit request counter, and the
        // generic remaining count cannot force request scope as a fallback.
        headers.insert(LIMIT_REMAINING_TOKENS, HeaderValue::from_static("0"));
        headers.insert(LIMIT_RESET_TOKENS, HeaderValue::from_static("20ms"));
        let err = classify_error(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Bytes::from_static(br#"{"error":{"message":"rate limited"}}"#),
            now,
        );
        assert!(
            matches!(err, UpstreamError::RateLimited { retry_after: Some(wait), .. } if wait == Duration::from_millis(20)),
            "{err:?}"
        );

        // A generic reset applies even without a scope marker.
        let mut headers = HeaderMap::new();
        headers.insert(
            TEST_GENERIC_RESET,
            HeaderValue::from_str(&epoch_secs.to_string()).unwrap(),
        );
        let err = classify_error(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Bytes::from_static(br#"{"error":{"message":"rate limited"}}"#),
            now,
        );
        assert!(
            matches!(err, UpstreamError::RateLimited { retry_after: Some(wait), .. } if wait > Duration::from_secs(50) && wait <= Duration::from_secs(61)),
            "{err:?}"
        );
    }

    #[test]
    fn raon_error_envelopes_keep_auth_quota_rate_limit_and_model_access_distinct() {
        let now = SystemTime::UNIX_EPOCH;
        let classify = |status, body: &str| {
            classify_error(status, &HeaderMap::new(), Bytes::from(body.to_owned()), now)
        };
        assert!(matches!(
            classify(
                StatusCode::UNAUTHORIZED,
                r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#
            ),
            UpstreamError::Auth { refreshable: true }
        ));
        assert!(matches!(
            classify(
                StatusCode::PAYMENT_REQUIRED,
                r#"{"error":{"code":"spend_limit_exceeded","message":"monthly spend limit reached"}}"#
            ),
            UpstreamError::QuotaExhausted { .. }
        ));
        assert!(matches!(
            classify(
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#
            ),
            UpstreamError::RateLimited { .. }
        ));
        assert!(matches!(
            classify(
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"model_not_allowed","message":"model is not allowed"}}"#
            ),
            UpstreamError::ModelNotFound { .. }
        ));
        assert!(matches!(
            classify(
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"organization_inactive","message":"organization inactive"}}"#
            ),
            UpstreamError::Auth { refreshable: false }
        ));
    }

    #[test]
    fn cloudflare_daily_quota_is_exhausted_until_utc_midnight() {
        // 2026-01-15T10:30:00Z — the daily neuron allocation resets at 00:00 UTC.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_768_473_000);
        let midnight = time::Date::from_calendar_date(2026, time::Month::January, 16)
            .unwrap()
            .midnight()
            .assume_utc();
        let midnight = SystemTime::from(midnight);
        for (code, message) in [
            // 4006 is what the REST API emits today; 3036 is the documented
            // internal code for the same "account limited" condition.
            (4006, "You have used up your daily free allocation of 10,000 neurons. Please upgrade to Cloudflare's Workers Paid plan if you would like to continue usage."),
            (3036, "You have used up your daily free allocation of 10,000 neurons. Please upgrade to Cloudflare's Workers Paid plan if you would like to continue usage."),
            // The daily-allocation phrasing alone is just as distinctive.
            (1000, "You have used up your daily free allocation of 10,000 neurons"),
        ] {
            let body = format!(
                r#"{{"success":false,"errors":[{{"code":{code},"message":"{message}"}}],"messages":[],"result":null}}"#
            );
            assert!(
                matches!(
                    classify_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        &HeaderMap::new(),
                        Bytes::from(body.clone()),
                        now,
                    ),
                    UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == midnight
                ),
                "{body}"
            );
        }
        // A capacity 429 stays a transient rate limit, not quota exhaustion.
        let capacity = r#"{"success":false,"errors":[{"code":3040,"message":"Capacity temporarily exceeded, please try again."}],"messages":[],"result":null}"#;
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                Bytes::from_static(capacity.as_bytes()),
                now,
            ),
            UpstreamError::RateLimited { .. }
        ));
        // An unrelated `errors[]` envelope keeps the default 429 handling.
        let other = r#"{"errors":[{"code":7003,"message":"User Input Error"}]}"#;
        assert!(matches!(
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                Bytes::from_static(other.as_bytes()),
                now,
            ),
            UpstreamError::RateLimited { retry_after: None }
        ));
    }

    #[test]
    fn daily_quota_exceeded_parks_the_credential_until_the_daily_reset() {
        // 100milionseek answers a spent daily free quota with 429
        // `daily_quota_exceeded` (observed on binary #277, 2026-12-04). The
        // code names a daily quota, so the leg must park until that quota
        // refills instead of retrying as a transient rate limit.
        // 2026-12-04T10:30:00Z — the daily quota refills at 00:00 UTC.
        let now = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::December, 4)
                .unwrap()
                .with_hms(10, 30, 0)
                .unwrap()
                .assume_utc(),
        );
        let midnight = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::December, 5)
                .unwrap()
                .midnight()
                .assume_utc(),
        );
        let body = r#"{"error":{"code":"daily_quota_exceeded","message":"Daily quota exceeded. Please try again tomorrow."}}"#;
        for body in [
            body,
            r#"{"error":{"type":"daily_quota_exceeded","message":"Daily quota exceeded. Please try again tomorrow."}}"#,
            // Case and separators do not change the meaning of the code.
            r#"{"error":{"code":"Daily-Quota-Exceeded"}}"#,
        ] {
            assert!(
                matches!(
                    classify_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        &HeaderMap::new(),
                        Bytes::from(body.as_bytes()),
                        now,
                    ),
                    UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == midnight
                ),
                "{body} must park the credential until UTC midnight, got {:?}",
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                    Bytes::from(body.as_bytes()),
                    now,
                )
            );
        }

        // A provider that states the exact wait is authoritative up to the
        // daily boundary: the same window ends earlier than UTC midnight.
        let daily =
            r#"{"error":{"code":"daily_quota_exceeded","message":"Daily quota exceeded."}}"#;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("3600"));
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &headers,
                    Bytes::from_static(daily.as_bytes()),
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == now + Duration::from_secs(3_600)
            ),
            "a Retry-After shorter than the daily boundary is honored, got {:?}",
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                Bytes::from_static(daily.as_bytes()),
                now,
            )
        );

        // Generic throttle hints (per-minute windows) do not end a daily
        // quota: without a standard `Retry-After` the park still runs to
        // midnight instead of reopening the credential after a second.
        let mut throttle = HeaderMap::new();
        throttle.insert("retry-after-ms", HeaderValue::from_static("1000"));
        throttle.insert("x-ratelimit-reset", HeaderValue::from_static("2"));
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &throttle,
                    Bytes::from_static(daily.as_bytes()),
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == midnight
            ),
            "a generic throttle hint must not shorten the daily park, got {:?}",
            classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &throttle,
                Bytes::from_static(daily.as_bytes()),
                now,
            )
        );

        // `session_limit_reached` is a concurrency cap, not a spent quota: it
        // stays a retryable rate limit.
        let session = r#"{"error":{"code":"session_limit_reached","message":"Too many concurrent sessions. Retry later."}}"#;
        assert!(
            matches!(
                classify(429, session),
                UpstreamError::RateLimited { retry_after: None }
            ),
            "session_limit_reached must stay RateLimited, got {:?}",
            classify(429, session)
        );
    }

    #[test]
    fn morph_ultra_daily_budget_exhaustion_parks_until_utc_midnight() {
        // 2026-11-28T12:39:31Z. The observed response carried Retry-After:
        // 40,829 seconds; this test omits that header so the fixed daily boundary,
        // not the hint, is what proves the reset at 2026-11-29T00:00:00Z.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_869_571);
        let midnight = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_910_400);
        let body = r#"{"error":{"type":"rate_limit_error","code":"ultra_daily_budget_exceeded","message":"You've used today's Ultra allowance ($70 of tokens at list price). It resets at 4:00 PM PT (00:00 UTC), in 11h 21m. Add credits to keep going now..."}}"#;
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                    Bytes::from_static(body.as_bytes()),
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == midnight
            ),
            "morph ultra daily budget exhaustion must park until UTC midnight"
        );

        // An ordinary 429 rate limit remains a transient deployment cooldown
        // and keeps honoring the provider's retry hint.
        let ordinary = r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"Too many requests, retry later."}}"#;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("40829"));
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &headers,
                    Bytes::from_static(ordinary.as_bytes()),
                    now,
                ),
                UpstreamError::RateLimited { retry_after: Some(wait) } if wait == Duration::from_secs(40_829)
            ),
            "ordinary 429 rate limits must stay transient"
        );
    }

    #[test]
    fn a_monthly_quota_error_resets_at_the_next_month_boundary() {
        // 2026-01-15T10:30:00Z → reset 2026-02-01T00:00:00Z.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_768_473_000);
        let next_month = time::Date::from_calendar_date(2026, time::Month::February, 1)
            .unwrap()
            .midnight()
            .assume_utc();
        let next_month = SystemTime::from(next_month);
        for (status, body) in [
            (
                StatusCode::PAYMENT_REQUIRED,
                r#"{"error":{"code":"insufficient_quota","message":"Monthly quota exceeded. Top up to continue."}}"#,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"quota_exceeded","message":"monthly quota exceeded for this plan"}}"#,
            ),
        ] {
            assert!(
                matches!(
                    classify_error(status, &HeaderMap::new(), Bytes::from_static(body.as_bytes()), now),
                    UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == next_month
                ),
                "{status} {body}"
            );
        }
        // A December reset rolls into January of the next year.
        let december = time::Date::from_calendar_date(2026, time::Month::December, 15)
            .unwrap()
            .midnight()
            .assume_utc();
        let january = time::Date::from_calendar_date(2027, time::Month::January, 1)
            .unwrap()
            .midnight()
            .assume_utc();
        assert!(matches!(
            classify_error(
                StatusCode::PAYMENT_REQUIRED,
                &HeaderMap::new(),
                Bytes::from_static(br#"{"error":{"message":"monthly quota exceeded"}}"#),
                SystemTime::from(december),
            ),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == SystemTime::from(january)
        ));
    }

    #[test]
    fn a_missing_plan_allowance_is_not_provisioned_not_throttled() {
        for (status, body) in [
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"no_api_allowance","message":"Your plan has no API allowance for this model."}}"#,
            ),
            (
                StatusCode::PAYMENT_REQUIRED,
                r#"{"error":{"message":"This plan includes no API allowance."}}"#,
            ),
        ] {
            assert!(
                matches!(
                    classify_error(
                        status,
                        &HeaderMap::new(),
                        Bytes::from_static(body.as_bytes()),
                        SystemTime::UNIX_EPOCH
                    ),
                    UpstreamError::NotProvisioned {
                        detail: llmux_types::not_provisioned::PLAN,
                    }
                ),
                "{status} {body}"
            );
        }
        // A plain forbidden response still classifies as an auth failure.
        assert!(matches!(
            classify(403, r#"{"error":{"message":"forbidden"}}"#),
            UpstreamError::Auth { refreshable: false }
        ));
    }

    #[test]
    fn a_spent_free_allowance_429_is_quota_exhaustion_not_a_rate_limit() {
        // Revenue Analyst WO-70: runcrate answers an exhausted free allowance
        // with 429 `free_allowance_used` and does not convert that leg to
        // paid. Rate-limited would keep the dead leg in rotation and fold
        // quota exhaustion into the 429 rate-limit stats.
        for code in [
            "free_allowance_used",
            "FREE_ALLOWANCE_USED",
            "free-allowance-used",
            "free allowance used",
        ] {
            let body =
                format!(r#"{{"error":{{"code":"{code}","message":"upstream refused the call"}}}}"#);
            assert!(
                matches!(classify(429, &body), UpstreamError::QuotaExhausted { .. }),
                "{code} must classify as QuotaExhausted, got {:?}",
                classify(429, &body)
            );
        }
        // Some relays keep the marker only in the message.
        assert!(matches!(
            classify(
                429,
                r#"{"error":{"message":"Free Allowance Used for this model"}}"#
            ),
            UpstreamError::QuotaExhausted { .. }
        ));
    }

    #[test]
    fn an_ordinary_429_rate_limit_wording_stays_rate_limited() {
        for body in [
            r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached for requests"}}"#,
            r#"{"error":{"message":"Too many requests, slow down"}}"#,
        ] {
            assert!(
                matches!(
                    classify(429, body),
                    UpstreamError::RateLimited { retry_after: None }
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn a_spent_free_allowance_429_ignores_generic_retry_hints() {
        let now = SystemTime::UNIX_EPOCH;
        let monday = SystemTime::from(
            time::Date::from_calendar_date(1970, time::Month::January, 5)
                .unwrap()
                .midnight()
                .assume_utc(),
        );
        let body = Bytes::from_static(
            br#"{"error":{"code":"free_allowance_used","message":"free allowance spent"}}"#,
        );
        // Generic retry hints do not shorten or replace the weekly quota
        // boundary. Only error.free_tier.resets_at is exact quota evidence.
        for hint in ["30", "2592000"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static(hint));
            assert!(
                matches!(
                    classify_error(StatusCode::TOO_MANY_REQUESTS, &headers, body.clone(), now),
                    UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == monday
                ),
                "Retry-After {hint} must not preempt the weekly reset"
            );
        }
        assert!(matches!(
            classify_error(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new(), body, now),
            UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == monday
        ));
    }

    #[test]
    fn runcrate_free_allowance_without_hint_parks_until_next_utc_monday() {
        let body = Bytes::from_static(
            br#"{"error":{"code":"free_allowance_used","message":"free allowance spent"}}"#,
        );
        for (now, monday) in [
            // Sunday morning: the next boundary is the following day.
            (
                time::Date::from_calendar_date(2026, time::Month::November, 29)
                    .unwrap()
                    .with_hms(10, 30, 0)
                    .unwrap()
                    .assume_utc(),
                time::Date::from_calendar_date(2026, time::Month::November, 30)
                    .unwrap()
                    .midnight()
                    .assume_utc(),
            ),
            // Monday after the boundary: the next boundary is a week later.
            (
                time::Date::from_calendar_date(2026, time::Month::November, 30)
                    .unwrap()
                    .with_hms(10, 30, 0)
                    .unwrap()
                    .assume_utc(),
                time::Date::from_calendar_date(2026, time::Month::December, 7)
                    .unwrap()
                    .midnight()
                    .assume_utc(),
            ),
        ] {
            assert!(
                matches!(
                    classify_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        &HeaderMap::new(),
                        body.clone(),
                        SystemTime::from(now),
                    ),
                    UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == SystemTime::from(monday)
                ),
                "free_allowance_used must park until the next Monday 00:00 UTC"
            );
        }
    }

    #[test]
    fn runcrate_free_allowance_uses_the_reported_resets_at() {
        let now = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::November, 29)
                .unwrap()
                .with_hms(10, 30, 0)
                .unwrap()
                .assume_utc(),
        );
        let expected = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::December, 1)
                .unwrap()
                .with_hms(15, 0, 0)
                .unwrap()
                .assume_utc(),
        );
        let body = Bytes::from_static(
            br#"{"error":{"code":"free_allowance_used","message":"free allowance spent","free_tier":{"resets_at":"2026-12-01T15:00:00Z"}}}"#,
        );
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                    body,
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == expected
            ),
            "error.free_tier.resets_at must be honored as the provider-reported reset"
        );
    }

    #[test]
    fn runcrate_free_allowance_treats_a_past_resets_at_as_already_reset() {
        let now = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::November, 29)
                .unwrap()
                .with_hms(10, 30, 0)
                .unwrap()
                .assume_utc(),
        );
        let body = Bytes::from_static(
            br#"{"error":{"code":"free_allowance_used","message":"free allowance spent","free_tier":{"resets_at":"2026-11-29T10:29:00Z"}}}"#,
        );
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                    body,
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == now
            ),
            "a past error.free_tier.resets_at means the allowance has already reset"
        );
    }

    #[test]
    fn runcrate_free_allowance_malformed_resets_at_falls_back_to_monday() {
        let now = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::November, 29)
                .unwrap()
                .with_hms(10, 30, 0)
                .unwrap()
                .assume_utc(),
        );
        let monday = SystemTime::from(
            time::Date::from_calendar_date(2026, time::Month::November, 30)
                .unwrap()
                .midnight()
                .assume_utc(),
        );
        let body = Bytes::from_static(
            br#"{"error":{"code":"free_allowance_used","message":"free allowance spent","free_tier":{"resets_at":"not-a-timestamp"}}}"#,
        );
        assert!(
            matches!(
                classify_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                    body,
                    now,
                ),
                UpstreamError::QuotaExhausted { reset_at: Some(reset), .. } if reset == monday
            ),
            "a malformed error.free_tier.resets_at is not exact quota evidence"
        );
    }

    #[tokio::test]
    async fn a_200_answer_to_a_stream_request_that_is_not_sse_is_not_an_upstream_5xx() {
        use axum::{routing::post, Json, Router};
        use http_body_util::Full;
        use hyper_util::{client::legacy::Client, rt::TokioExecutor};
        use llmux_testkit::TestServer;
        use llmux_types::{Billing, DeploymentIdx, ErrorKind, QuotaSpec, RequestId};

        // The upstream is up and answers 200 with ordinary chat JSON to a
        // streaming request.
        let server = TestServer::start(Router::new().route(
            "/v1/chat/completions",
            post(|| async move {
                Json(serde_json::json!({"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}))
            }),
        ))
        .await
        .unwrap();
        let adapter = OpenAiCompat::new(provider::OPENAI_COMPAT);
        let dep = Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "cf".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: format!("{}/v1", server.url()).parse().unwrap(),
            upstream_model: "@cf/meta/llama-3.3-70b".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            priority_boost: None,
            priority_boost_until: None,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Free,
            balance_consuming: false,
            fallback: false,
        };
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "cf".into(),
            stream: true,
            body: Bytes::from_static(br#"{"model":"cf","messages":[],"stream":true}"#),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let request = adapter
            .build_request(&req, &dep, &AuthMaterial::None)
            .await
            .unwrap();
        let response = Client::builder(TokioExecutor::new())
            .build_http()
            .request(request.map(Full::new))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the upstream itself is healthy"
        );
        let err = match adapter.parse_response(&req, &dep, response).await {
            Err(err) => err,
            Ok(_) => panic!("a non-SSE body is not a stream"),
        };
        // The refusal is the gateway's own, named as such: it is not a
        // `Server` 5xx the free leg's 5xx park would count.
        assert!(matches!(err, UpstreamError::NonSseStream), "got {err:?}");
        assert_eq!(err.kind(), ErrorKind::StreamBroken);
    }

    #[tokio::test]
    async fn a_cloudflare_429_over_the_wire_exhausts_credential_quota() {
        use axum::{response::IntoResponse, routing::post, Json, Router};
        use http_body_util::Full;
        use hyper_util::{client::legacy::Client, rt::TokioExecutor};
        use llmux_testkit::TestServer;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        use serde_json::{json, Value};

        let server = TestServer::start(Router::new().route(
            "/v1/chat/completions",
            post(|Json(_body): Json<Value>| async move {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"success":false,"errors":[{"code":4006,"message":"You have used up your daily free allocation of 10,000 neurons."}],"messages":[],"result":null})),
                )
                    .into_response()
            }),
        ))
        .await
        .unwrap();
        let adapter = OpenAiCompat::new(provider::OPENAI_COMPAT);
        let dep = Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "cf".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: format!("{}/v1", server.url()).parse().unwrap(),
            upstream_model: "@cf/meta/llama-3.3-70b".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "cf".into(),
            stream: false,
            body: Bytes::from_static(br#"{"model":"cf","messages":[]}"#),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let request = adapter
            .build_request(&req, &dep, &AuthMaterial::None)
            .await
            .unwrap();
        let response = Client::builder(TokioExecutor::new())
            .build_http()
            .request(request.map(Full::new))
            .await
            .unwrap();
        let Err(UpstreamError::QuotaExhausted {
            reset_at: Some(reset),
            ..
        }) = adapter.parse_response(&req, &dep, response).await
        else {
            panic!("expected a credential quota exhaustion with a reset")
        };
        // The reset lands at the next 00:00 UTC, never sooner.
        let tomorrow = time::OffsetDateTime::from(SystemTime::now())
            .date()
            .next_day()
            .unwrap()
            .midnight()
            .assume_utc();
        assert_eq!(reset, SystemTime::from(tomorrow));
    }

    /// A 200 whose body carries an error object is a failed response. When
    /// that error says the upstream is overloaded (`type` or `code`), the leg
    /// is briefly limited, not permanently broken: the classification must
    /// come out as a transient limit so the core cools the leg down and
    /// retries it later without anyone's hand.
    #[test]
    fn overloaded_error_in_a_200_body_is_a_transient_limit() {
        let now = SystemTime::UNIX_EPOCH;
        let headers = HeaderMap::new();
        fn limited(error: &UpstreamError) -> bool {
            matches!(error, UpstreamError::RateLimited { retry_after: None })
        }
        for (code, kind) in [
            ("empty_answer", "overloaded_error"),
            ("overloaded", "server_error"),
            ("server_error", "OVERLOADED"),
            ("Overloaded_Error", "unknown"),
        ] {
            let raw = format!(r#"{{"error":{{"code":"{code}","type":"{kind}"}}}}"#);
            let body = Bytes::copy_from_slice(raw.as_bytes());
            let error = embedded_error(&body, &headers, now, None).unwrap();
            assert!(limited(&error), "{code}/{kind}: {error:?}");
            let frame = stream_frame_error(&raw, &headers, now, Some(now)).unwrap();
            assert!(limited(&frame), "{code}/{kind}: {frame:?}");
        }
        // The limit honors a `Retry-After` hint like any other 429.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
        let error = embedded_error(
            &Bytes::from_static(br#"{"error":{"code":"empty_answer","type":"overloaded_error"}}"#),
            &headers,
            now,
            None,
        )
        .unwrap();
        assert!(matches!(
            error,
            UpstreamError::RateLimited { retry_after: Some(wait) } if wait == Duration::from_secs(3)
        ));
        // An explicit server status keeps its meaning: Anthropic's 529
        // `overloaded_error` is upstream capacity, not a limit on this leg.
        let mut status_529 = HeaderMap::new();
        status_529.insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
        assert!(matches!(
            classify_error(
                StatusCode::from_u16(529).unwrap(),
                &status_529,
                Bytes::from_static(br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#),
                now,
            ),
            UpstreamError::Server { status, .. } if status.as_u16() == 529
        ));
        // Any other 200 error body keeps its meaning: a quota marker is a
        // spent quota and an unknown error is a bad request.
        assert!(matches!(
            embedded_error(
                &Bytes::from_static(br#"{"error":{"code":"insufficient_quota"}}"#),
                &HeaderMap::new(),
                now,
                None
            ),
            Some(UpstreamError::QuotaExhausted { .. })
        ));
        assert!(matches!(
            embedded_error(
                &Bytes::from_static(br#"{"error":{"code":"weird","type":"thing"}}"#),
                &HeaderMap::new(),
                now,
                None
            ),
            Some(UpstreamError::BadRequest { .. })
        ));
    }

    /// Response → classification → hint, one row per upstream answer. The
    /// core half of the table (outcome, park, recovery) is
    /// `response_outcome_recovery_table` in `llmux-core`.
    #[test]
    fn response_classification_table() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let plain = HeaderMap::new();
        let mut retry_after = HeaderMap::new();
        retry_after.insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
        let orca = |extra: &str| {
            Bytes::from(format!(
                r#"{{"error":{{"message":"free","type":"rate_limit_error","code":"free_rate_limited","metadata":{{"reason":"err_free_rate"{extra}}}}}}}"#
            ))
        };
        let overloaded =
            Bytes::from_static(br#"{"error":{"code":"empty_answer","type":"overloaded_error"}}"#);
        /// What a row expects: the variant and the hint it must carry.
        #[derive(Debug, PartialEq)]
        enum Expected {
            Server(u16),
            QuotaUntil(SystemTime),
            Limited(Option<Duration>),
        }
        let rows: [(&str, StatusCode, &HeaderMap, Bytes, Expected); 8] = [
            (
                "Runcrate 529 Free capacity is full right now",
                StatusCode::from_u16(529).unwrap(),
                &plain,
                Bytes::from_static(br#"{"error":{"message":"Free capacity is full right now"}}"#),
                Expected::Server(529),
            ),
            (
                "OrcaRouter 429 free_rate_limited/err_free_rate, retry_after_seconds 37",
                StatusCode::TOO_MANY_REQUESTS,
                &plain,
                orca(r#","retry_after_seconds":37"#),
                Expected::QuotaUntil(now + Duration::from_secs(37)),
            ),
            (
                "OrcaRouter 429 free_rate_limited/err_free_rate, Retry-After 3",
                StatusCode::TOO_MANY_REQUESTS,
                &retry_after,
                orca(""),
                Expected::QuotaUntil(now + Duration::from_secs(3)),
            ),
            (
                "OrcaRouter 429 free_rate_limited/err_free_rate, no window end",
                StatusCode::TOO_MANY_REQUESTS,
                &plain,
                orca(""),
                Expected::Limited(None),
            ),
            (
                "Google 503 high demand",
                StatusCode::SERVICE_UNAVAILABLE,
                &plain,
                Bytes::from_static(
                    br#"[{"error":{"code":503,"message":"The model is overloaded. Please try again later.","status":"UNAVAILABLE"}}]"#,
                ),
                Expected::Server(503),
            ),
            (
                "Google 503 high demand (AI Studio, measured 12/05)",
                StatusCode::SERVICE_UNAVAILABLE,
                &plain,
                Bytes::from_static(
                    br#"[{"error":{"code":503,"message":"The model is currently experiencing high demand. Please try again later.","status":"UNAVAILABLE"}}]"#,
                ),
                Expected::Server(503),
            ),
            (
                "freemodel 200 empty_answer/overloaded_error",
                StatusCode::OK,
                &plain,
                overloaded.clone(),
                Expected::Limited(None),
            ),
            (
                "freemodel 200 empty_answer/overloaded_error with Retry-After 3",
                StatusCode::OK,
                &retry_after,
                overloaded.clone(),
                Expected::Limited(Some(Duration::from_secs(3))),
            ),
        ];
        /// The row's expectation, read off one classified error.
        fn actual(error: &UpstreamError) -> Expected {
            match error {
                UpstreamError::Server { status, .. } => Expected::Server(status.as_u16()),
                UpstreamError::QuotaExhausted { reset_at, .. } => {
                    Expected::QuotaUntil(reset_at.expect("a stated reset"))
                }
                UpstreamError::RateLimited { retry_after } => Expected::Limited(*retry_after),
                other => panic!("unexpected classification: {other:?}"),
            }
        }
        for (name, status, headers, body, expected) in rows {
            let error = if status == StatusCode::OK {
                embedded_error(&body, headers, now, None).expect("a 200 error body")
            } else {
                classify_error(status, headers, body.clone(), now)
            };
            assert_eq!(actual(&error), expected, "{name}: {error:?}");
            // The SSE frame form of the same answer classifies the same way.
            if status == StatusCode::OK {
                let frame = stream_frame_error(
                    std::str::from_utf8(&body).unwrap(),
                    headers,
                    now,
                    Some(now),
                );
                assert_eq!(
                    frame.as_ref().map(actual),
                    Some(expected),
                    "{name} stream: {frame:?}"
                );
            }
        }
    }

    #[test]
    fn observations_include_resets_without_counts_and_ignore_bad_headers() {
        let adapter = OpenAiCompat::new("test");
        let mut headers = HeaderMap::new();
        assert_eq!(adapter.observe_limits(&headers), None);
        headers.insert(
            LIMIT_REMAINING_REQUESTS,
            HeaderValue::from_static("invalid"),
        );
        headers.insert(LIMIT_RESET_TOKENS, HeaderValue::from_static("invalid"));
        assert_eq!(adapter.observe_limits(&headers), None);
        headers.insert(LIMIT_RESET_REQUESTS, HeaderValue::from_static("1h2m3.5s"));
        assert_eq!(
            adapter.observe_limits(&headers).unwrap().reset_requests,
            Some(Duration::from_millis(3723500))
        );
        headers.insert(LIMIT_REMAINING_REQUESTS, HeaderValue::from_static("0"));
        headers.insert(LIMIT_REMAINING_TOKENS, HeaderValue::from_static("42"));
        headers.insert(LIMIT_RESET_TOKENS, HeaderValue::from_static("20ms"));
        assert_eq!(
            adapter.observe_limits(&headers),
            Some(LimitObservation {
                remaining_requests: Some(0),
                remaining_tokens: Some(42),
                reset_requests: Some(Duration::from_millis(3723500)),
                reset_tokens: Some(Duration::from_millis(20))
            })
        );
    }

    #[test]
    fn large_embedded_errors_keep_details_but_bound_passthrough_bytes() {
        let headers = HeaderMap::new();
        let now = SystemTime::UNIX_EPOCH;
        for (details, expected) in [
            (
                r#""status":429,"code":"rate_limit_exceeded""#,
                llmux_types::ErrorKind::RateLimited,
            ),
            (
                r#""type":"insufficient_quota""#,
                llmux_types::ErrorKind::QuotaExhausted,
            ),
            (
                r#""code":"context_length_exceeded""#,
                llmux_types::ErrorKind::ContextLength,
            ),
            (r#""status":400"#, llmux_types::ErrorKind::BadRequest),
        ] {
            let body = Bytes::from(format!(
                r#"{{"error":{{"padding":"{}",{details}}}}}"#,
                "x".repeat(MAX_ERROR_BYTES)
            ));
            let error = embedded_error(&body, &headers, now, None).unwrap();
            assert_eq!(error.kind(), expected);
            if let UpstreamError::BadRequest { body: stored, .. } = error {
                assert_eq!(stored.len(), MAX_ERROR_BYTES);
                assert_eq!(stored, body.slice(..MAX_ERROR_BYTES));
            }
        }
    }

    #[test]
    fn stream_error_frames_use_embedded_error_classification() {
        let now = SystemTime::UNIX_EPOCH;
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("3"));
        let rate_limited = stream_frame_error(
            r#"{"id":"chatcmpl-keepalive","choices":[],"error":{"message":"rate limit - [429]: RESOURCE_EXHAUSTED","type":"rate_limit_error","code":429}}"#,
            &headers,
            now,
            None,
        )
        .unwrap();
        assert!(
            matches!(rate_limited, UpstreamError::RateLimited { retry_after: Some(wait) } if wait == Duration::from_secs(3))
        );
        assert!(matches!(
            stream_frame_error(
                r#"{"error":{"message":"quota exhausted","type":"insufficient_quota"}}"#,
                &HeaderMap::new(),
                now,
                None,
            )
            .unwrap(),
            UpstreamError::QuotaExhausted { .. }
        ));
        assert!(matches!(
            stream_frame_error(
                r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#,
                &HeaderMap::new(),
                now,
                None,
            )
            .unwrap(),
            UpstreamError::Server {
                status: StatusCode::BAD_GATEWAY,
                ..
            }
        ));
        assert!(matches!(
            stream_frame_error(
                r#"{"error":{"status":400,"message":"bad input","type":"invalid_request_error"}}"#,
                &HeaderMap::new(),
                now,
                None,
            )
            .unwrap(),
            UpstreamError::BadRequest {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        for raw in [
            r#"{"id":"chatcmpl-keepalive","object":"chat.completion.chunk","choices":[]}"#,
            r#"{"choices":[{"delta":{"content":"Hi"}}],"error":{"code":429}}"#,
            "[DONE]",
            r#"{"id":"chunk-1"}"#,
        ] {
            assert!(
                stream_frame_error(raw, &HeaderMap::new(), now, None).is_none(),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn a_stream_retry_after_date_is_measured_when_the_error_arrives() {
        use futures_util::StreamExt;

        // An HTTP-date `Retry-After` is an absolute deadline. A stream that
        // runs for a while before its 429 must park only for what is left of
        // the window, not for the window measured at stream start.
        let reset = SystemTime::now() + Duration::from_secs(6);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&httpdate::fmt_http_date(reset)).unwrap(),
        );
        let mut stream = without_stream_errors(
            headers,
            Box::pin(async_stream::stream! {
                yield Ok(SseEvent {
                    event: None,
                    data: r#"{"choices":[{"delta":{"content":"hi"}}]}"#.to_owned(),
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
                yield Ok(SseEvent {
                    event: None,
                    data: r#"{"choices":[],"error":{"message":"rate limit","type":"rate_limit_error","code":429}}"#.to_owned(),
                });
            }),
        );
        let mut seen = 0;
        let error = loop {
            match stream.next().await {
                Some(Ok(_)) => seen += 1,
                Some(Err(error)) => break error,
                None => panic!("stream ended without the error frame"),
            }
        };
        assert_eq!(seen, 1, "the committed chunk must still reach the client");
        let UpstreamError::RateLimited {
            retry_after: Some(wait),
        } = error
        else {
            panic!("expected the provider's hint, got {error:?}");
        };
        assert!(
            wait < Duration::from_secs(5),
            "parked {wait:?}: the date was measured at stream start, not when the 429 arrived"
        );
    }

    /// The error a late frame produces, with the headers read at `received`.
    async fn late_error(
        headers: HeaderMap,
        received: SystemTime,
        data: &'static str,
    ) -> UpstreamError {
        use futures_util::StreamExt;
        let stream: BoxStream<'static, Result<SseEvent, UpstreamError>> =
            Box::pin(futures_util::stream::iter([Ok(SseEvent {
                event: None,
                data: data.to_owned(),
            })]));
        let mut stream = without_stream_errors_at(headers, stream, received);
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                return error;
            }
        }
        panic!("the frame was not classified as an error");
    }

    const RATE_LIMIT_FRAME: &str =
        r#"{"choices":[],"error":{"message":"rate limit","type":"rate_limit_error","code":429}}"#;

    async fn late_error_wait(headers: HeaderMap, received: SystemTime) -> Option<Duration> {
        match late_error(headers, received, RATE_LIMIT_FRAME).await {
            UpstreamError::RateLimited { retry_after } => retry_after,
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_late_stream_hint_keeps_valid_delta_and_generic_windows() {
        let now = SystemTime::now();
        // `retry-after-ms` is a delta from receipt and still valid.
        let mut millis = HeaderMap::new();
        millis.insert("retry-after-ms", HeaderValue::from_static("5000"));
        let wait = late_error_wait(millis, now).await.unwrap();
        assert!(
            wait >= Duration::from_secs(4) && wait <= Duration::from_secs(5),
            "retry-after-ms hint lost: {wait:?}"
        );
        // A unix-timestamp `x-ratelimit-reset` stays valid until its instant.
        let epoch = (now + Duration::from_secs(30))
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut generic = HeaderMap::new();
        generic.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&epoch.to_string()).unwrap(),
        );
        let wait = late_error_wait(generic, now).await.unwrap();
        assert!(
            wait >= Duration::from_secs(28) && wait <= Duration::from_secs(30),
            "absolute reset hint lost: {wait:?}"
        );
        // A window that already ended is not restarted and does not become a
        // fresh strike backoff: nothing is left to wait for.
        let mut expired = HeaderMap::new();
        expired.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        assert_eq!(
            late_error_wait(expired, now - Duration::from_secs(65)).await,
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn an_immediate_retry_hint_wins_over_a_later_reset() {
        let now = SystemTime::now();
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
        headers.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("40s"),
        );
        let error = classify_error(
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            Bytes::from_static(
                br#"{"error":{"message":"requests per minute exceeded","type":"rate_limit_error"}}"#,
            ),
            now,
        );
        assert!(
            matches!(error, UpstreamError::RateLimited { retry_after: Some(wait) } if wait.is_zero()),
            "an immediate retry hint became a cooldown: {error:?}"
        );
    }

    #[tokio::test]
    async fn an_expired_hint_does_not_mask_a_live_one() {
        let now = SystemTime::now();
        // `Retry-After` has run out, but the scoped request window has not:
        // the live reset must still park the account.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
        headers.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("40s"),
        );
        // The body names the requests scope, which is what selects the scoped
        // reset header.
        let error = late_error(
            headers,
            now - Duration::from_secs(30),
            r#"{"choices":[],"error":{"message":"requests per minute exceeded","type":"rate_limit_error","code":429}}"#,
        )
        .await;
        let UpstreamError::RateLimited {
            retry_after: Some(wait),
        } = error
        else {
            panic!("expected the live reset, got {error:?}");
        };
        assert!(
            wait >= Duration::from_secs(8) && wait <= Duration::from_secs(10),
            "a live reset was masked by an expired hint: {wait:?}"
        );
    }

    #[tokio::test]
    async fn a_late_quota_error_parks_only_for_the_rest_of_the_window() {
        let now = SystemTime::now();
        // The headers asked for 60 s and the quota frame arrives 30 s later: the
        // account may park only for the 30 s that are left.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        let error = late_error(
            headers,
            now - Duration::from_secs(30),
            r#"{"choices":[],"error":{"message":"quota exhausted","type":"insufficient_quota","code":429}}"#,
        )
        .await;
        let UpstreamError::QuotaExhausted {
            reset_at: Some(reset),
            ..
        } = error
        else {
            panic!("expected a quota error with its reset, got {error:?}");
        };
        let wait = reset.duration_since(now).unwrap_or_default();
        assert!(
            wait <= Duration::from_secs(31),
            "quota reset restarted the window: {wait:?} left"
        );
        assert!(wait >= Duration::from_secs(28), "reset too early: {wait:?}");
    }

    #[tokio::test]
    async fn a_late_daily_quota_error_parks_only_for_the_rest_of_the_window() {
        let now = SystemTime::now();
        // The headers asked for 60 s and the `daily_quota_exceeded` frame
        // arrives 30 s later: the credential may park only for the 30 s left,
        // not a fresh 60 s from the frame.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        let error = late_error(
            headers,
            now - Duration::from_secs(30),
            r#"{"choices":[],"error":{"code":"daily_quota_exceeded","message":"Daily quota exceeded.","type":"rate_limit_error"}}"#,
        )
        .await;
        let UpstreamError::QuotaExhausted {
            reset_at: Some(reset),
            ..
        } = error
        else {
            panic!("expected a quota error with its reset, got {error:?}");
        };
        let wait = reset.duration_since(now).unwrap_or_default();
        assert!(
            wait <= Duration::from_secs(31),
            "daily quota reset restarted the window: {wait:?} left"
        );
        assert!(wait >= Duration::from_secs(28), "reset too early: {wait:?}");
    }

    #[tokio::test]
    async fn a_body_retry_delay_is_measured_from_the_frame() {
        let now = SystemTime::now();
        // Gemini's `RetryInfo.retryDelay` lives in the error body, so it counts
        // from the frame and must not be shortened by the time before it.
        let error = late_error(
            HeaderMap::new(),
            now - Duration::from_secs(30),
            r#"{"choices":[],"error":{"message":"rate limit","type":"rate_limit_error","code":429,"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"45s"}]}}"#,
        )
        .await;
        let UpstreamError::RateLimited {
            retry_after: Some(wait),
        } = error
        else {
            panic!("expected the body's delay, got {error:?}");
        };
        assert!(
            wait >= Duration::from_secs(44) && wait <= Duration::from_secs(45),
            "body delay was shortened: {wait:?}"
        );
    }

    #[test]
    fn detects_only_error_envelopes_without_choices() {
        let headers = HeaderMap::new();
        let now = SystemTime::UNIX_EPOCH;
        for raw in [
            "",
            "not json",
            r#"{"choices":[]}"#,
            r#"{"choices":[],"error":{"code":429}}"#,
            r#"{"error":"not an object"}"#,
            r#"{"message":"error"}"#,
        ] {
            assert!(
                embedded_error(&Bytes::copy_from_slice(raw.as_bytes()), &headers, now, None)
                    .is_none()
            );
        }
        for (raw, kind) in [
            (
                r#"{"error":{"code":"insufficient_quota"}}"#,
                llmux_types::ErrorKind::QuotaExhausted,
            ),
            (
                r#"{"error":{"code":429}}"#,
                llmux_types::ErrorKind::RateLimited,
            ),
            (r#"{"error":{"status":401}}"#, llmux_types::ErrorKind::Auth),
            (
                r#"{"error":{"status_code":"529"}}"#,
                llmux_types::ErrorKind::ServerError,
            ),
            (
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                llmux_types::ErrorKind::ContextLength,
            ),
            (
                r#"{"err\u006fr":{"message":"invalid"}}"#,
                llmux_types::ErrorKind::BadRequest,
            ),
        ] {
            assert_eq!(
                embedded_error(&Bytes::copy_from_slice(raw.as_bytes()), &headers, now, None)
                    .unwrap()
                    .kind(),
                kind,
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn error_collection_is_bounded_and_retains_partial_bytes_on_failure() {
        use http_body_util::{Full, StreamBody};
        use hyper::body::Frame;
        let body = Full::new(Bytes::from(vec![b'x'; MAX_ERROR_BYTES + 1]));
        assert_eq!(collect_error(body).await.len(), MAX_ERROR_BYTES);
        let frames = futures_util::stream::iter([
            Ok(Frame::data(Bytes::from_static(b"partial"))),
            Err(std::io::Error::other("read failed")),
        ]);
        assert_eq!(collect_error(StreamBody::new(frames)).await, "partial");
    }

    #[tokio::test]
    async fn stalled_error_body_preserves_status_headers_and_partial_details() {
        use futures_util::{stream, StreamExt};
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        for partial in [
            Bytes::new(),
            Bytes::from_static(br#"{"error":{"code":"insufficient_quota"}}"#),
        ] {
            let frames = stream::once(std::future::ready(Ok::<_, std::io::Error>(Frame::data(
                partial.clone(),
            ))))
            .chain(stream::pending());
            let start = tokio::time::Instant::now();
            let body = tokio::time::timeout(
                ERROR_BODY_TIMEOUT * 3,
                collect_error(StreamBody::new(frames)),
            )
            .await
            .unwrap();
            assert!(start.elapsed() >= ERROR_BODY_TIMEOUT);
            assert_eq!(body, partial);
            let mut headers = HeaderMap::new();
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            let error = classify_error(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                body,
                SystemTime::UNIX_EPOCH,
            );
            if partial.is_empty() {
                assert!(
                    matches!(error, UpstreamError::RateLimited { retry_after: Some(wait), .. } if wait == Duration::from_secs(5))
                );
            } else {
                assert!(matches!(
                    error,
                    UpstreamError::QuotaExhausted {
                        reset_at: Some(_),
                        ..
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn free_billing_legs_drop_client_fallback_models() {
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        let adapter = OpenAiCompat::new("openai_compat");
        let deployment = Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: adapter.kind().clone(),
            credential: "key".into(),
            base_url: "https://openrouter.ai/v1".parse().unwrap(),
            upstream_model: "google/test:free".into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Free,
            balance_consuming: false,
            fallback: false,
        };
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "alias".into(),
            stream: false,
            body: Bytes::from_static(
                br#"{"model":"alias","models":["google/test:free","openai/paid-model"],"plugins":[{"id":"web","engine":"exa"}],"provider":{"only":["PaidProvider"],"allow_fallbacks":true},"service_tier":"priority","web_search_options":{"search_context_size":"high"},"route":"fallback","extra_body":{"models":["google/test:free","openai/paid-model"],"route":"fallback"},"transforms":["middle-out"],"messages":[]}"#,
            ),
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: true,
            owned_subscription: false,
            probe: false,
        };
        let upstream = adapter
            .build_request(&req, &deployment, &AuthMaterial::None)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(upstream.body()).unwrap();
        // Paid fallbacks in `models`, billed addons in `plugins`, and
        // route/provider/tier overrides would spend money on a leg classified
        // free — none reaches upstream.
        assert_eq!(body["model"], "google/test:free");
        for field in [
            "models",
            "plugins",
            "provider",
            "service_tier",
            "web_search_options",
            // An aggregator reads these as the same spend knobs as the
            // fields above, whether top-level or nested in `extra_body`.
            "route",
            "extra_body",
        ] {
            assert!(body.get(field).is_none(), "{field}");
        }
        // Free features like transforms stay.
        assert_eq!(body["transforms"], serde_json::json!(["middle-out"]));
        // An owned-subscription leg is flat-rate capacity behind a free-only
        // key: a paid fallback, addon, provider route, or tier would spend
        // outside the subscription, so it drops the same knobs.
        let owned_dep = Deployment {
            billing: Billing::OwnedSubscription,
            ..deployment
        };
        let upstream = adapter
            .build_request(&req, &owned_dep, &AuthMaterial::None)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(upstream.body()).unwrap();
        assert_eq!(body["model"], "google/test:free");
        for field in [
            "models",
            "plugins",
            "provider",
            "service_tier",
            "web_search_options",
            "route",
            "extra_body",
        ] {
            assert!(body.get(field).is_none(), "owned_subscription {field}");
        }
        assert_eq!(body["transforms"], serde_json::json!(["middle-out"]));
        // A billed leg keeps client fallbacks untouched.
        let billed_dep = Deployment {
            billing: Billing::Billed,
            ..owned_dep
        };
        let upstream = adapter
            .build_request(&req, &billed_dep, &AuthMaterial::None)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(upstream.body()).unwrap();
        assert_eq!(
            body["models"],
            serde_json::json!(["google/test:free", "openai/paid-model"])
        );
        assert_eq!(
            body["plugins"],
            serde_json::json!([{"id": "web", "engine": "exa"}])
        );
        assert_eq!(
            body["provider"],
            serde_json::json!({"only": ["PaidProvider"], "allow_fallbacks": true})
        );
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(
            body["web_search_options"],
            serde_json::json!({"search_context_size": "high"})
        );
        // A billed leg spends the operator's own money by design, so the
        // client's route and extra_body pass through untouched.
        assert_eq!(body["route"], "fallback");
        assert_eq!(
            body["extra_body"],
            serde_json::json!({
                "models": ["google/test:free", "openai/paid-model"],
                "route": "fallback"
            })
        );
    }

    #[test]
    fn replaces_only_the_top_level_model_and_preserves_raw_fields() {
        let body = Bytes::from_static(
            br#"{"future": {"model":"untouched"}, "m\u006fdel" : "al\u0069as", "stream":true}"#,
        );
        let meta = OpenAiChatMetadata::parse(&body).unwrap();
        assert_eq!(meta.model, "alias");
        assert!(meta.stream);
        assert_eq!(
            rewrite_model(&body, "upstream/\"model").unwrap(),
            br#"{"future": {"model":"untouched"}, "m\u006fdel" : "upstream/\"model", "stream":true}"#.as_slice(),
        );
        assert_eq!(
            rewrite_model(&body, "alias").unwrap().as_ptr(),
            body.as_ptr()
        );
    }

    #[test]
    fn request_metadata_counts_prompt_text_and_output_tokens() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"h\u00e9llo"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]}],"tools":[{"type":"function"}],"metadata":{"ignored":"text"},"max_tokens":7,"temperature":0.5}"#;
        let meta = RequestMetadata::parse(body, InboundFormat::OpenAiChat).unwrap();
        assert_eq!(meta.model, "m");
        assert!(!meta.stream);
        let counted = [
            "role",
            "user",
            "content",
            "type",
            "text",
            "text",
            "h\u{e9}llo",
        ]
        .iter()
        .chain(&["type", "image_url", "image_url", "url", "type", "function"])
        .map(|text| text.len() as u64)
        .sum::<u64>();
        assert_eq!(meta.prompt_bytes, counted);
        assert_eq!(meta.max_output_tokens, Some(7));
        let chat = InboundFormat::OpenAiChat;
        let responses = InboundFormat::OpenAiResponses;
        for (format, fields, expected) in [
            (chat, r#""max_tokens":7,"max_completion_tokens":9"#, Some(9)),
            (
                chat,
                r#""max_tokens":7,"max_completion_tokens":null"#,
                Some(7),
            ),
            (chat, r#""max_output_tokens":5"#, None),
            (
                responses,
                r#""max_output_tokens":5,"max_tokens":7"#,
                Some(5),
            ),
            (responses, r#""max_completion_tokens":9"#, None),
            (
                InboundFormat::AnthropicMessages,
                r#""max_tokens":7"#,
                Some(7),
            ),
            (chat, r#""max_tokens":-1"#, None),
            (chat, r#""max_tokens":1.5"#, None),
            (chat, r#""max_tokens":"7""#, None),
            (chat, r#""max_tokens":99999999999"#, None),
        ] {
            let body = format!(r#"{{"model":"m",{fields}}}"#);
            assert_eq!(
                RequestMetadata::parse(body.as_bytes(), format)
                    .unwrap()
                    .max_output_tokens,
                expected,
                "{fields}"
            );
        }
        let meta = RequestMetadata::parse(
            br#"{"model":"m","input":"abcd","instructions":"ef","system":null}"#,
            responses,
        )
        .unwrap();
        assert_eq!(meta.prompt_bytes, 6);
        for (text, counted) in [
            ("data: 1,2,3", true),
            ("data:text/plain,hello", true),
            ("data:image/png;base64,AAAA", false),
            ("data:;base64,AAAA", false),
        ] {
            let body = serde_json::json!({"model": "m", "input": text}).to_string();
            let meta = RequestMetadata::parse(body.as_bytes(), responses).unwrap();
            let expected = if counted { text.len() as u64 } else { 0 };
            assert_eq!(meta.prompt_bytes, expected, "{text}");
        }
    }

    #[test]
    fn null_stream_setting_defaults_to_non_streaming() {
        let raw = br#"{"model":"model","stream":null}"#;
        assert!(!OpenAiChatMetadata::parse(raw).unwrap().stream);
    }

    #[test]
    fn rejects_missing_duplicate_or_invalid_model() {
        for invalid in [
            "{}",
            r#"["a", false]"#,
            r#"{"model":"a","model":"b"}"#,
            r#"{"model":9}"#,
            r#"{"model":""}"#,
            r#"{"model":"a","stream":"true"}"#,
            r#"{"model":"a","messages": [}"#,
        ] {
            assert!(
                OpenAiChatMetadata::parse(invalid.as_bytes()).is_err(),
                "{invalid}"
            );
            assert!(
                RequestMetadata::parse(invalid.as_bytes(), InboundFormat::OpenAiChat).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn accepts_retry_after_delta_or_http_date() {
        let mut headers = HeaderMap::new();
        let now = SystemTime::UNIX_EPOCH;
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(5)));
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_static("Thu, 01 Jan 1970 00:00:09 GMT"),
        );
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(9)));
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("invalid"));
        assert_eq!(retry_after(&headers, now), None);
    }

    #[test]
    fn end_user_hash_overrides_user_unless_stripped_or_unsupported() {
        use futures_util::FutureExt;
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
        let hash = "31ca399bfc61dac0b442a6bef7c00cd06cf9682c11b9192fb26a918b4a9130f8";
        let raw = "raw-client-SHOULD-NOT-LEAK";
        let body = Bytes::from(format!(
            r#"{{"model":"m","user":"{raw}","messages":[],"seed":1}}"#
        ));
        let req = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "m".into(),
            stream: false,
            body,
            est_input_tokens: 0,
            anthropic_headers: HeaderMap::new(),
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("r".into()),
            end_user: Some(hash.into()),
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let deployment = |kind: &str, strip: &[ChatRequestField]| Deployment {
            headers: Default::default(),
            idx: DeploymentIdx(0),
            id: "d".into(),
            provider: ProviderKind(kind.into()),
            credential: "key".into(),
            base_url: "https://example.com/v1".parse().unwrap(),
            upstream_model: "upstream".into(),
            strip_request_fields: strip.to_vec().into_boxed_slice(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
            fallback: false,
        };
        let send = |adapter: &OpenAiCompat, dep: &Deployment| {
            let request = adapter
                .build_request(&req, dep, &AuthMaterial::None)
                .now_or_never()
                .unwrap()
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(request.body()).unwrap()
        };
        let compat = OpenAiCompat::new(provider::OPENAI_COMPAT);
        let sent = send(&compat, &deployment(provider::OPENAI_COMPAT, &[]));
        assert_eq!(sent["user"], hash);
        assert!(!sent.to_string().contains(raw));
        assert_eq!(sent["model"], "upstream");
        let stripped = send(
            &compat,
            &deployment(provider::OPENAI_COMPAT, &[ChatRequestField::User]),
        );
        assert!(stripped.get("user").is_none());
        assert!(!stripped.to_string().contains(raw));
        assert!(!stripped.to_string().contains(hash));
        let xai = OpenAiCompat::new(provider::XAI);
        let untouched = send(&xai, &deployment(provider::XAI, &[]));
        assert_eq!(untouched["user"], raw);
    }
}
