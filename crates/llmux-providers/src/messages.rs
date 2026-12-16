use bytes::Bytes;
use futures_util::StreamExt;
use llmux_types::{BoxStream, BuildError, SseEvent, UpstreamError};
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::openai_compat::bad_gateway;

fn text(value: &Value) -> Result<&str, BuildError> {
    value.as_str().ok_or(BuildError::InvalidBody)
}

fn blocks(value: &Value) -> Result<&[Value], BuildError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(BuildError::InvalidBody)
}

fn text_content(value: &Value) -> Result<String, BuildError> {
    if let Some(text) = value.as_str() {
        return Ok(text.into());
    }
    let mut result = String::new();
    for block in blocks(value)? {
        match text(&block["type"])? {
            "text" => result.push_str(text(&block["text"])?),
            _ => return Err(BuildError::UnsupportedConversion),
        }
    }
    Ok(result)
}

fn messages(value: &Value) -> Result<Vec<Value>, BuildError> {
    let mut result = Vec::new();
    for message in blocks(value)? {
        let role = text(&message["role"])?;
        if !matches!(role, "user" | "assistant") {
            return Err(BuildError::InvalidBody);
        }
        let content = &message["content"];
        if content.is_string() {
            result.push(json!({"role":role,"content":content}));
            continue;
        }
        let mut parts = Vec::new();
        let mut calls = Vec::new();
        for block in blocks(content)? {
            match block["type"].as_str() {
                Some("text") => parts.push(json!({"type":"text","text":text(&block["text"])?})),
                Some("image") if role == "user" => {
                    let source = &block["source"];
                    let url = match source["type"].as_str() {
                        Some("url") => text(&source["url"])?.to_owned(),
                        Some("base64") => format!("data:{};base64,{}", text(&source["media_type"])?, text(&source["data"])?),
                        _ => return Err(BuildError::InvalidBody),
                    };
                    parts.push(json!({"type":"image_url","image_url":{"url":url}}));
                }
                Some("tool_use") if role == "assistant" && block["input"].is_object() => calls.push(json!({
                    "id":text(&block["id"])?, "type":"function",
                    "function":{"name":text(&block["name"])?,"arguments":block["input"].to_string()},
                })),
                Some("tool_result") if role == "user" => {
                    result.push(json!({"role":"tool","tool_call_id":text(&block["tool_use_id"])?,
                        "content":if block["content"].is_null() { String::new() } else { text_content(&block["content"])? }
                    }));
                }
                Some(kind) if !matches!(kind, "image" | "tool_use" | "tool_result") => {
                    return Err(BuildError::UnsupportedConversion);
                }
                _ => return Err(BuildError::InvalidBody),
            }
        }
        if !parts.is_empty() || !calls.is_empty() {
            let mut output = json!({"role":role,"content":if parts.is_empty() { Value::Null } else { json!(parts) }});
            if !calls.is_empty() {
                output["tool_calls"] = json!(calls);
            }
            result.push(output);
        }
    }
    Ok(result)
}

pub(crate) fn request(body: &[u8], model: &str) -> Result<Bytes, BuildError> {
    Ok(Bytes::from(chat_request(body, model)?.to_string()))
}

pub(crate) fn chat_request(body: &[u8], model: &str) -> Result<Value, BuildError> {
    let input: Value = serde_json::from_slice(body).map_err(|_| BuildError::InvalidBody)?;
    let limit = input["max_tokens"]
        .as_u64()
        .ok_or(BuildError::InvalidBody)?;
    let mut messages = messages(&input["messages"])?;
    if let Some(system) = input.get("system") {
        messages.insert(0, json!({"role":"system","content":text_content(system)?}));
    }
    let mut out = json!({"model":model,"messages":messages,"max_tokens":limit});
    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = input.get(key) {
            out[key] = value.clone();
        }
    }
    if let Some(stop) = input.get("stop_sequences") {
        out["stop"] = stop.clone();
    }
    if let Some(user) = input.pointer("/metadata/user_id") {
        out["user"] = user.clone();
    }
    if let Some(tools) = input.get("tools") {
        let tools = blocks(tools)?.iter().map(|tool| {
            let mut function = json!({"name":text(&tool["name"])?,"parameters":tool["input_schema"].as_object().ok_or(BuildError::InvalidBody)?});
            if let Some(description) = tool.get("description") {
                function["description"] = description.clone();
            }
            Ok(json!({"type":"function","function":function}))
        }).collect::<Result<Vec<_>, BuildError>>()?;
        out["tools"] = json!(tools);
    }
    if let Some(choice) = input.get("tool_choice") {
        out["tool_choice"] = match choice["type"].as_str() {
            Some("auto") => json!("auto"),
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => json!({"type":"function","function":{"name":text(&choice["name"]) ?}}),
            _ => return Err(BuildError::InvalidBody),
        };
        if choice["disable_parallel_tool_use"] == true {
            out["parallel_tool_calls"] = json!(false);
        }
    }
    if out["stream"] == true {
        out["stream_options"] = json!({"include_usage":true});
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum InputKind {
    Total,
    Uncached,
}

#[derive(Default)]
struct MessageUsage {
    /// Each counter is present only when the upstream stated it. A missing
    /// count is not a zero: spend settlement reads a reported zero as a real
    /// measurement and refunds that side's reservation, so an absent output
    /// count must stay absent and keep the reservation in place.
    input_tokens: Option<u64>,
    input_kind: Option<InputKind>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<Value>,
    /// Whether any usage object was seen. An upstream that omits usage must
    /// not be reported as a zero-cost request: spend settlement would then
    /// refund the admission estimate that the output really consumed.
    reported: bool,
}

impl MessageUsage {
    fn merge(&mut self, value: &Value) {
        if !value.is_object() {
            return;
        }
        self.reported = true;
        let native_read = value["cache_read_input_tokens"].as_u64();
        let native_write = value["cache_creation_input_tokens"].as_u64();
        let detail_read = value["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| value["input_tokens_details"]["cached_tokens"].as_u64());
        let detail_write = value["prompt_tokens_details"]["cache_write_tokens"]
            .as_u64()
            .or_else(|| value["input_tokens_details"]["cache_write_tokens"].as_u64());
        let breakdown = value
            .get("cache_creation")
            .filter(|details| details.is_object());

        self.cache_read_input_tokens = native_read.or(detail_read).or(self.cache_read_input_tokens);
        self.cache_creation_input_tokens = native_write
            .or(detail_write)
            .or(self.cache_creation_input_tokens);
        if let Some(details) = breakdown {
            self.cache_creation = Some(details.clone());
        }

        if let Some(total) = value["prompt_tokens"].as_u64() {
            self.input_tokens = Some(total);
            self.input_kind = Some(InputKind::Total);
        } else {
            let input = value["input_tokens"].as_u64();
            if input.is_some() {
                self.input_tokens = input;
            }
            if input.is_some() || self.input_kind.is_none() {
                if native_read.is_some() || native_write.is_some() || breakdown.is_some() {
                    self.input_kind = Some(InputKind::Uncached);
                } else if detail_read.is_some() || detail_write.is_some() {
                    self.input_kind = Some(InputKind::Total);
                }
            }
        }
        self.output_tokens = value["completion_tokens"]
            .as_u64()
            .or_else(|| value["output_tokens"].as_u64())
            .or(self.output_tokens);
    }

    fn to_delta_json(&self) -> Value {
        if !self.reported {
            return Value::Null;
        }
        let mut usage = json!({});
        if let Some(input) = self.input_tokens {
            let input_tokens = match self.input_kind {
                Some(InputKind::Total) => input
                    .saturating_sub(self.cache_read_input_tokens.unwrap_or_default())
                    .saturating_sub(self.cache_creation_input_tokens.unwrap_or_default()),
                _ => input,
            };
            usage["input_tokens"] = json!(input_tokens);
        }
        if let Some(output) = self.output_tokens {
            usage["output_tokens"] = json!(output);
        }
        if let Some(read) = self.cache_read_input_tokens {
            usage["cache_read_input_tokens"] = json!(read);
        }
        if let Some(created) = self.cache_creation_input_tokens {
            usage["cache_creation_input_tokens"] = json!(created);
        }
        usage
    }

    fn to_json(&self) -> Value {
        let mut usage = self.to_delta_json();
        if let Some(details) = &self.cache_creation {
            usage["cache_creation"] = details.clone();
        }
        usage
    }
}

fn stop(reason: &Value) -> &'static str {
    match reason.as_str() {
        Some("tool_calls" | "function_call") => "tool_use",
        Some("length") => "max_tokens",
        Some("content_filter") => "refusal",
        _ => "end_turn",
    }
}

fn envelope(chat: &Value, content: Vec<Value>, reason: Value, usage: Value) -> Value {
    json!({"id":chat["id"],"model":chat["model"],"type":"message","role":"assistant",
        "content":content,"stop_reason":reason,"stop_sequence":null,
        "usage":usage
    })
}

pub(crate) fn complete(body: &[u8]) -> Result<Bytes, UpstreamError> {
    let chat: Value = serde_json::from_slice(body).map_err(|_| bad_gateway())?;
    Ok(Bytes::from(complete_chat(&chat)?.to_string()))
}

pub(crate) fn complete_chat(chat: &Value) -> Result<Value, UpstreamError> {
    let choice = chat["choices"].get(0).ok_or_else(bad_gateway)?;
    let finish = stop(&choice["finish_reason"]);
    let message = choice["message"].as_object().ok_or_else(bad_gateway)?;
    let mut content = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        content.push(json!({"type":"text","text":text}));
    }
    let refusal = message
        .get("refusal")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(text) = refusal {
        content.push(json!({"type":"text","text":text}));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let parameters = serde_json::from_str::<Value>(
                call["function"]["arguments"]
                    .as_str()
                    .ok_or_else(bad_gateway)?,
            );
            let parameters = match parameters {
                Ok(input) if input.is_object() => input,
                Err(error) if finish == "max_tokens" && error.is_eof() => json!({}),
                _ => return Err(bad_gateway()),
            };
            content.push(json!({"type":"tool_use",
                "id":call["id"].as_str().ok_or_else(bad_gateway)?,
                "name":call["function"]["name"].as_str().ok_or_else(bad_gateway)?,
                "input":parameters
            }));
        }
    }
    let mut usage = MessageUsage::default();
    usage.merge(&chat["usage"]);
    Ok(envelope(
        chat,
        content,
        json!(if refusal.is_some() && finish != "max_tokens" {
            "refusal"
        } else {
            finish
        }),
        usage.to_json(),
    ))
}

fn event(kind: &str, mut value: Value) -> SseEvent {
    value["type"] = json!(kind);
    SseEvent {
        event: Some(kind.into()),
        data: value.to_string(),
    }
}

fn block_stop(index: usize) -> SseEvent {
    event("content_block_stop", json!({"index":index}))
}

pub(crate) fn stream(
    mut input: BoxStream<'static, Result<SseEvent, UpstreamError>>,
) -> BoxStream<'static, Result<SseEvent, UpstreamError>> {
    Box::pin(async_stream::try_stream! {
        let mut started = false;
        let mut text = None;
        let mut tools = BTreeMap::new();
        let mut next = 0;
        let mut usage = MessageUsage::default();
        let mut reason = None;
        let mut refusal = false;
        while let Some(chunk) = input.next().await {
            let chunk = chunk?;
            if chunk.data == "[DONE]" {
                let finish = reason.ok_or_else(bad_gateway)?;
                let finish = if refusal && finish != "max_tokens" { "refusal" } else { finish };
                if let Some((index, _)) = text {
                    yield block_stop(index);
                }
                for index in tools.into_values() {
                    yield block_stop(index);
                }
                yield event("message_delta", json!({"delta":{"stop_reason":finish,"stop_sequence":null},
                    "usage":usage.to_delta_json()}));
                yield event("message_stop", json!({}));
                return;
            }
            let chat: Value = serde_json::from_str(&chunk.data).map_err(|_| bad_gateway())?;
            if chat.get("error").is_some() {
                Err(bad_gateway())?;
            }
            usage.merge(&chat["usage"]);
            let Some(choice) = chat["choices"].get(0) else { continue };
            if !started {
                yield event("message_start", json!({"message":envelope(&chat, Vec::new(), Value::Null, usage.to_json())}));
                started = true;
            }
            let delta = &choice["delta"];
            for (field, is_refusal) in [("content", false), ("refusal", true)] {
                let Some(fragment) = delta[field].as_str().filter(|s| !s.is_empty()) else { continue };
                refusal |= is_refusal;
                if let Some((index, was_refusal)) = text {
                    if is_refusal != was_refusal {
                        yield block_stop(index);
                        text = None;
                    }
                }
                let index = if let Some((index, _)) = text { index } else {
                    let index = next;
                    next += 1;
                    text = Some((index, is_refusal));
                    yield event("content_block_start", json!({"index":index,"content_block":{"type":"text","text":""}}));
                    index
                };
                yield event("content_block_delta", json!({"index":index,"delta":{"type":"text_delta","text":fragment}}));
            }
            if let Some(calls) = delta["tool_calls"].as_array() {
                for call in calls {
                    if let Some((index, _)) = text.take() {
                        yield block_stop(index);
                    }
                    let upstream = call["index"].as_u64().ok_or_else(bad_gateway)?;
                    let index = if let Some(index) = tools.get(&upstream) { *index } else {
                        let index = next;
                        next += 1;
                        let id = call["id"].as_str().ok_or_else(bad_gateway)?;
                        let name = call["function"]["name"].as_str().ok_or_else(bad_gateway)?;
                        tools.insert(upstream, index);
                        yield event("content_block_start", json!({"index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
                        index
                    };
                    if let Some(fragment) = call["function"]["arguments"].as_str().filter(|s| !s.is_empty()) {
                        yield event("content_block_delta", json!({"index":index,"delta":{"type":"input_json_delta","partial_json":fragment}}));
                    }
                }
            }
            if !choice["finish_reason"].is_null() {
                reason = Some(stop(&choice["finish_reason"]));
            }
        }
        Err(bad_gateway())?;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    #[tokio::test]
    async fn messages_conversion_maps_openrouter_cache_write_tokens() {
        for (upstream, expected) in [
            (
                json!({"prompt_tokens":4081,"completion_tokens":5,
                    "prompt_tokens_details":{"cache_write_tokens":3840}}),
                json!({"input_tokens":241,"output_tokens":5,"cache_creation_input_tokens":3840}),
            ),
            (
                json!({"prompt_tokens":4081,"completion_tokens":5,"cache_creation_input_tokens":0,
                    "prompt_tokens_details":{"cache_write_tokens":3840}}),
                json!({"input_tokens":4081,"output_tokens":5,"cache_creation_input_tokens":0}),
            ),
        ] {
            let chat = json!({"id":"chat","model":"model","choices":[
                {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
            assert_eq!(
                complete_chat(&chat).unwrap()["usage"],
                expected,
                "JSON usage"
            );

            let input = [
                json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}]}).to_string(),
                json!({"choices":[],"usage":upstream}).to_string(),
                "[DONE]".into(),
            ];
            let events: Vec<_> = super::stream(Box::pin(stream::iter(
                input
                    .into_iter()
                    .map(|data| Ok(SseEvent { event: None, data })),
            )))
            .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
            .collect()
            .await;
            assert_eq!(events[events.len() - 2]["usage"], expected, "SSE usage");
        }
    }

    #[tokio::test]
    async fn an_upstream_that_omits_usage_is_not_reported_as_a_zero_cost_request() {
        let chat = json!({"id":"chat","model":"model","choices":[
        {"message":{"content":"OK"},"finish_reason":"stop"}]});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            Value::Null,
            "JSON usage"
        );
        let input = [
        json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}]}).to_string(),
        "[DONE]".to_owned(),
    ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        assert_eq!(
            events[0]["message"]["usage"],
            Value::Null,
            "message_start usage"
        );
        assert_eq!(
            events[events.len() - 2]["usage"],
            Value::Null,
            "final usage"
        );
    }

    /// A usage object that states only the input count leaves the output
    /// count absent, not zero: a reported `0` is a real measurement that
    /// lets spend settlement refund the output reservation, and repeated
    /// partially reported responses would then overspend the allowance.
    #[test]
    fn a_usage_object_without_an_output_count_reports_no_output_count() {
        let chat = json!({"id":"chat","model":"model","choices":[
        {"message":{"content":"OK"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":100}});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            json!({"input_tokens":100}),
            "JSON usage keeps the absent counter absent"
        );
        // The converse holds too: a stated zero is kept as a zero, and an
        // output-only report states no input count.
        let chat = json!({"id":"chat","model":"model","choices":[
        {"message":{"content":"OK"},"finish_reason":"stop"}],
        "usage":{"completion_tokens":0,"prompt_tokens":100}});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            json!({"input_tokens":100,"output_tokens":0}),
            "a reported zero stays a zero"
        );
        let chat = json!({"id":"chat","model":"model","choices":[
        {"message":{"content":"OK"},"finish_reason":"stop"}],
        "usage":{"completion_tokens":7}});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            json!({"output_tokens":7}),
            "an output-only report states no input count"
        );
    }

    #[tokio::test]
    async fn messages_conversion_reads_responses_cache_write_tokens() {
        let upstream = json!({"input_tokens":10000,"output_tokens":500,
            "input_tokens_details":{"cached_tokens":6000,"cache_write_tokens":2500}});
        let expected = json!({"input_tokens":1500,"output_tokens":500,
            "cache_read_input_tokens":6000,"cache_creation_input_tokens":2500});
        let chat = json!({"id":"chat","model":"model","choices":[
            {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            expected,
            "JSON usage"
        );

        let input = [
            json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}]}).to_string(),
            json!({"choices":[],"usage":upstream}).to_string(),
            "[DONE]".into(),
        ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        assert_eq!(events[events.len() - 2]["usage"], expected, "SSE usage");
    }

    #[tokio::test]
    async fn messages_conversion_merges_partial_usage_fields_independently() {
        let anthropic = [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cache_creation",
        ];
        let cases = [
            (
                "Messages",
                anthropic.as_slice(),
                [Some(60), Some(1), Some(30), Some(10)],
                false,
            ),
            (
                "Messages without initial caches",
                &anthropic,
                [Some(60), Some(1), None, None],
                false,
            ),
            (
                "Chat Completions",
                &[
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details/cached_tokens",
                    "prompt_tokens_details/cache_write_tokens",
                    "cache_creation",
                ],
                [Some(60), Some(1), Some(30), Some(10)],
                true,
            ),
            (
                "Responses",
                &[
                    "input_tokens",
                    "output_tokens",
                    "input_tokens_details/cached_tokens",
                    "input_tokens_details/cache_write_tokens",
                ],
                [Some(60), Some(1), Some(30), Some(10)],
                true,
            ),
            (
                "Input total with Chat cache details",
                &[
                    "input_tokens",
                    "output_tokens",
                    "prompt_tokens_details/cached_tokens",
                    "prompt_tokens_details/cache_write_tokens",
                ],
                [Some(60), Some(1), Some(30), Some(10)],
                true,
            ),
        ];
        let write = |usage: &mut Value, field: &str, value: Value| {
            if let Some((parent, key)) = field.split_once('/') {
                usage[parent][key] = value;
            } else {
                usage[field] = value;
            }
        };
        let breakdown = json!({"ephemeral_5m_input_tokens": 10});
        // A counter no usage object stated stays absent; it is never
        // reported as zero (see `MessageUsage`).
        let expected = |counts: [Option<u64>; 4], total: bool| {
            let [input, output, read, created] = counts;
            let mut usage = json!({});
            if let Some(input) = input {
                let input = if total {
                    input.saturating_sub(read.unwrap_or_default() + created.unwrap_or_default())
                } else {
                    input
                };
                usage["input_tokens"] = json!(input);
            }
            if let Some(output) = output {
                usage["output_tokens"] = json!(output);
            }
            if let Some(read) = read {
                usage["cache_read_input_tokens"] = json!(read);
            }
            if let Some(created) = created {
                usage["cache_creation_input_tokens"] = json!(created);
            }
            usage
        };
        let mut stream_failures = 0;
        let mut json_failures = 0;
        let mut examples = Vec::new();
        let mut tested = 0;
        for (dialect, fields, seed, total) in cases {
            let mut initial = json!({});
            for (field, count) in fields.iter().zip(seed) {
                if let Some(count) = count {
                    write(&mut initial, field, json!(count));
                }
            }
            let first = json!({"id":"chat","model":"model","choices":[
                {"delta":{"content":"OK"},"finish_reason":"stop"}],"usage":initial})
            .to_string();
            for combination in 0..3_usize.pow(fields.len() as u32) {
                tested += 1;
                let mut states = combination;
                let mut later = json!({});
                let mut provided = [None; 4];
                for (index, field) in fields.iter().enumerate() {
                    match states % 3 {
                        1 => write(&mut later, field, Value::Null),
                        2 if index == 4 => write(&mut later, field, breakdown.clone()),
                        2 => {
                            let count = [90, 5, 40, 0][index];
                            provided[index] = Some(count);
                            write(&mut later, field, json!(count));
                        }
                        _ => {}
                    }
                    states /= 3;
                }
                let input = [
                    first.clone(),
                    json!({"choices":[],"usage":later}).to_string(),
                    "[DONE]".into(),
                ];
                let events: Vec<_> = super::stream(Box::pin(stream::iter(
                    input
                        .into_iter()
                        .map(|data| Ok(SseEvent { event: None, data })),
                )))
                .map(Result::unwrap)
                .collect()
                .await;
                let delta = events
                    .iter()
                    .find(|event| event.event.as_deref() == Some("message_delta"))
                    .unwrap();
                let delta: Value = serde_json::from_str(&delta.data).unwrap();
                let expected_delta =
                    expected(std::array::from_fn(|i| provided[i].or(seed[i])), total);
                if delta["usage"] != expected_delta {
                    stream_failures += 1;
                    if examples.is_empty() {
                        examples.push(format!(
                            "{dialect} {later}: got {}, expected {expected_delta}",
                            delta["usage"]
                        ));
                    }
                }

                let chat = json!({"id":"chat","model":"model","choices":[
                    {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":later});
                let actual = complete_chat(&chat).unwrap();
                let mut expected_json = expected(provided, total);
                if let Some(details) = later["cache_creation"].as_object() {
                    expected_json["cache_creation"] = json!(details);
                }
                if actual["usage"] != expected_json {
                    json_failures += 1;
                }
            }
        }
        eprintln!("partial usage: SSE {stream_failures}/{tested} failed; JSON {json_failures}/{tested} failed");
        assert_eq!((stream_failures, json_failures), (0, 0), "{examples:?}");
    }

    #[tokio::test]
    async fn messages_stream_retains_cache_counts_omitted_by_later_usage() {
        for (initial, final_usage) in [
            (
                json!({"prompt_tokens":60,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":40},
                    "cache_creation_input_tokens":5}),
                json!({"prompt_tokens":60,"completion_tokens":5}),
            ),
            (
                json!({"input_tokens":15,"output_tokens":1,"cache_read_input_tokens":40,
                    "cache_creation_input_tokens":5}),
                json!({"input_tokens":15,"output_tokens":5}),
            ),
            (
                json!({"input_tokens":15,"output_tokens":1,"cache_read_input_tokens":40,
                    "cache_creation_input_tokens":5}),
                json!({"output_tokens":5}),
            ),
            (
                json!({"input_tokens":60,"output_tokens":1,"input_tokens_details":{"cached_tokens":40}}),
                json!({"input_tokens":60,"output_tokens":5}),
            ),
        ] {
            let input = [
                json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}],
                    "usage":initial}).to_string(),
                json!({"choices":[],"usage":final_usage}).to_string(),
                "[DONE]".into(),
            ];
            let events: Vec<_> = super::stream(Box::pin(stream::iter(
                input
                    .into_iter()
                    .map(|data| Ok(SseEvent { event: None, data })),
            )))
            .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
            .collect()
            .await;
            let mut expected = events[0]["message"]["usage"].clone();
            assert_eq!(expected["cache_read_input_tokens"], 40);
            expected["output_tokens"] = json!(5);
            assert_eq!(events[events.len() - 2]["usage"], expected, "final usage");
        }
    }

    #[tokio::test]
    async fn messages_conversion_preserves_cache_usage() {
        for (upstream, expected) in [
            (
                json!({"prompt_tokens":4081,"completion_tokens":5,
                    "prompt_tokens_details":{"cached_tokens":3840}}),
                json!({"input_tokens":241,"output_tokens":5,"cache_read_input_tokens":3840}),
            ),
            (
                json!({"prompt_tokens":60,"completion_tokens":5,
                    "input_tokens_details":{"cached_tokens":40},"cache_creation_input_tokens":10,
                    "cache_creation":{"ephemeral_5m_input_tokens":10}}),
                json!({"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":40,
                    "cache_creation_input_tokens":10,"cache_creation":{"ephemeral_5m_input_tokens":10}}),
            ),
            (
                json!({"prompt_tokens":60,"completion_tokens":5,
                    "prompt_tokens_details":{"cached_tokens":40},"cache_read_input_tokens":0,
                    "cache_creation_input_tokens":0}),
                json!({"input_tokens":60,"output_tokens":5,"cache_read_input_tokens":0,
                    "cache_creation_input_tokens":0}),
            ),
        ] {
            let chat = json!({"id":"chat","model":"model","choices":[
                {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
            assert_eq!(
                complete_chat(&chat).unwrap()["usage"],
                expected,
                "JSON usage"
            );

            let input = [
                json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}]}).to_string(),
                json!({"choices":[],"usage":upstream}).to_string(),
                "[DONE]".into(),
            ];
            let events: Vec<_> = super::stream(Box::pin(stream::iter(
                input
                    .into_iter()
                    .map(|data| Ok(SseEvent { event: None, data })),
            )))
            .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
            .collect()
            .await;
            let mut expected_delta = expected.clone();
            expected_delta
                .as_object_mut()
                .unwrap()
                .remove("cache_creation");
            assert_eq!(
                events[events.len() - 2]["usage"],
                expected_delta,
                "SSE usage"
            );
        }
    }

    #[tokio::test]
    async fn messages_conversion_does_not_resubtract_anthropic_usage() {
        let upstream = json!({"input_tokens":10,"output_tokens":6,
            "cache_read_input_tokens":4,"cache_creation_input_tokens":3,
            "cache_creation":{"ephemeral_5m_input_tokens":3}});
        let expected = upstream.clone();
        let chat = json!({"id":"chat","model":"model","choices":[
            {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            expected,
            "JSON usage"
        );

        let input = [
            json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}],
                "usage":upstream}).to_string(),
            json!({"choices":[],"usage":expected}).to_string(),
            "[DONE]".into(),
        ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        assert_eq!(events[0]["message"]["usage"], expected, "SSE start usage");
        let mut expected_delta = expected;
        expected_delta
            .as_object_mut()
            .unwrap()
            .remove("cache_creation");
        assert_eq!(
            events[events.len() - 2]["usage"],
            expected_delta,
            "SSE usage"
        );
    }

    #[tokio::test]
    async fn messages_conversion_reads_responses_shaped_cache_usage() {
        let upstream = json!({"input_tokens":60,"output_tokens":5,
            "input_tokens_details":{"cached_tokens":40}});
        let expected = json!({"input_tokens":20,"output_tokens":5,
            "cache_read_input_tokens":40});
        let chat = json!({"id":"chat","model":"model","choices":[
            {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
        assert_eq!(
            complete_chat(&chat).unwrap()["usage"],
            expected,
            "JSON usage"
        );

        let input = [
            json!({"id":"chat","model":"model","choices":[{"delta":{"content":"OK"},"finish_reason":"stop"}]}).to_string(),
            json!({"choices":[],"usage":upstream}).to_string(),
            "[DONE]".into(),
        ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        assert_eq!(events[events.len() - 2]["usage"], expected, "SSE usage");
    }

    #[tokio::test]
    async fn messages_conversion_keeps_partial_and_missing_cache_counts_distinct() {
        for (upstream, expected) in [
            (
                json!({"prompt_tokens":60,"completion_tokens":5,"cache_creation_input_tokens":10}),
                json!({"input_tokens":50,"output_tokens":5,"cache_creation_input_tokens":10}),
            ),
            (
                json!({"prompt_tokens":60,"completion_tokens":5}),
                json!({"input_tokens":60,"output_tokens":5}),
            ),
        ] {
            let chat = json!({"id":"chat","model":"model","choices":[
                {"message":{"content":"OK"},"finish_reason":"stop"}],"usage":upstream});
            assert_eq!(
                complete_chat(&chat).unwrap()["usage"],
                expected,
                "JSON usage"
            );
        }
    }

    #[tokio::test]
    async fn messages_conversion_preserves_refusals() {
        let chat = json!({
            "id":"chat","model":"model","choices":[{"message":{"content":null,"refusal":"Cannot help."},"finish_reason":"stop"}]
        });
        let complete = complete_chat(&chat).unwrap();
        let input = [
            json!({"id":"chat","model":"model","choices":[{"delta":{"refusal":"Cannot "}}]})
                .to_string(),
            json!({"choices":[{"delta":{"refusal":"help."},"finish_reason":"stop"}]}).to_string(),
            "[DONE]".into(),
        ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        let text: String = events
            .iter()
            .filter_map(|event| event["delta"]["text"].as_str())
            .collect();
        assert_eq!(
            complete["content"],
            json!([{"type":"text","text":"Cannot help."}])
        );
        assert_eq!(complete["stop_reason"], "refusal");
        assert_eq!(text, "Cannot help.");
        assert_eq!(events[events.len() - 2]["delta"]["stop_reason"], "refusal");
    }

    #[tokio::test]
    async fn messages_conversion_stream_separates_text_and_refusal() {
        let chat = json!({"id":"chat","model":"model","choices":[{
            "message":{"content":"Sorry. ","refusal":"Cannot help."},"finish_reason":"stop"
        }]});
        let complete = complete_chat(&chat).unwrap();
        let input = [
            json!({"id":"chat","model":"model","choices":[{"delta":{"content":"Sorry. ","refusal":"Cannot "}}]}).to_string(),
            json!({"choices":[{"delta":{"refusal":"help."},"finish_reason":"stop"}]}).to_string(),
            "[DONE]".into(),
        ];
        let events: Vec<_> = super::stream(Box::pin(stream::iter(
            input
                .into_iter()
                .map(|data| Ok(SseEvent { event: None, data })),
        )))
        .map(|event| serde_json::from_str::<Value>(&event.unwrap().data).unwrap())
        .collect()
        .await;
        let block_events: Vec<_> = events
            .iter()
            .filter(|event| {
                event["type"]
                    .as_str()
                    .unwrap()
                    .starts_with("content_block_")
            })
            .map(|event| {
                (
                    event["type"].as_str().unwrap(),
                    event["index"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            block_events,
            [
                ("content_block_start", 0),
                ("content_block_delta", 0),
                ("content_block_stop", 0),
                ("content_block_start", 1),
                ("content_block_delta", 1),
                ("content_block_delta", 1),
                ("content_block_stop", 1),
            ]
        );
        for index in [0, 1] {
            let text: String = events
                .iter()
                .filter(|event| event["index"] == index)
                .filter_map(|event| event["delta"]["text"].as_str())
                .collect();
            assert_eq!(
                text,
                complete["content"][index as usize]["text"]
                    .as_str()
                    .unwrap()
            );
        }
    }

    #[test]
    fn messages_conversion_keeps_max_tokens_for_partial_tool_json() {
        let mut chat = json!({
            "id":"chat","model":"model","choices":[{"message":{"tool_calls":[
                {"id":"call","function":{"name":"lookup","arguments":"{\"incomplete\":"}}
            ]},"finish_reason":"length"}]
        });
        let complete = complete_chat(&chat).unwrap();
        assert_eq!(complete["stop_reason"], "max_tokens");
        assert_eq!(
            complete["content"][0],
            json!({"type":"tool_use","id":"call","name":"lookup","input":{}})
        );
        chat["choices"][0]["finish_reason"] = json!("tool_calls");
        assert!(complete_chat(&chat).is_err());
    }
}
