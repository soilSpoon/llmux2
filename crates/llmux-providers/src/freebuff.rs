//! Freebuff uses the Codebuff SDK's OpenAI-compatible Chat Completions wire shape.
//!
//! The upstream SDK's `sdk/src/impl/model-provider.ts` joins `/api/v1` to
//! the hosted origin and uses a Codebuff bearer key. The production smoke
//! configuration in `freebuff/e2e/README.md` sets that origin to
//! `https://www.codebuff.com`. Free-mode admission is separate from the wire
//! protocol and remains the upstream's responsibility.

use crate::OpenAiCompat;
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use hyper::body::Incoming;
use llmux_types::{
    provider, AuthMaterial, BuildError, Deployment, GatewayRequest, GatewayResponse, InboundFormat,
    LimitObservation, ProviderAdapter, ProviderKind, Support, UpstreamError,
};

pub struct Freebuff(OpenAiCompat);

impl Default for Freebuff {
    fn default() -> Self {
        Self(OpenAiCompat::new(provider::FREEBUFF))
    }
}

impl Freebuff {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ProviderAdapter for Freebuff {
    fn kind(&self) -> &ProviderKind {
        self.0.kind()
    }

    fn supports(&self, inbound: InboundFormat) -> Support {
        self.0.supports(inbound)
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError> {
        self.0.build_request(req, dep, auth).await
    }

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        resp: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError> {
        self.0.parse_response(req, dep, resp).await
    }

    fn observe_limits(&self, headers: &HeaderMap) -> Option<LimitObservation> {
        self.0.observe_limits(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_compat_fixture::{self as fixture, Fixture, CHUNK};
    use futures_util::StreamExt;
    use http::StatusCode;
    use llmux_testkit::TestServer;
    use serde_json::{json, Value};
    use std::time::Duration;

    // One OpenAI-compatible gateway; the shared fixtures and its assertions
    // live in `crate::openai_compat_fixture`.
    const FIXTURE: Fixture = Fixture {
        kind: "freebuff",
        provider: provider::FREEBUFF,
        id: "freebuff",
        model: "deepseek/deepseek-v4-flash",
        request_model: "freebuff/deepseek-v4-flash",
        base_path: "api/v1/",
        route: "/api/v1/chat/completions",
        token: "synthetic-freebuff",
        completion_id: "chatcmpl-freebuff",
        limited_error: "free_mode_capacity_deferred",
    };
    const MODEL: &str = "deepseek/deepseek-v4-flash";

    fn request(format: InboundFormat, stream: bool, body: Value) -> GatewayRequest {
        FIXTURE.request(format, stream, body)
    }

    async fn upstream() -> TestServer {
        FIXTURE.upstream().await
    }

    async fn exchange(
        server: &TestServer,
        req: &GatewayRequest,
    ) -> Result<GatewayResponse, UpstreamError> {
        fixture::exchange(&FIXTURE, &Freebuff::new(), server, req).await
    }

    #[tokio::test]
    async fn chat_passthrough_and_converted_completions() {
        let server = upstream().await;
        let messages = json!([{"role":"user","content":"complete"}]);
        for (format, body, support, object, kind, content) in [
            (
                InboundFormat::OpenAiChat,
                json!({"model":"alias","messages":messages}),
                Support::Passthrough,
                "/object",
                "chat.completion",
                "/choices/0/message/content",
            ),
            (
                InboundFormat::AnthropicMessages,
                json!({"model":"alias","messages":messages,"max_tokens":32}),
                Support::Convert,
                "/type",
                "message",
                "/content/0/text",
            ),
            (
                InboundFormat::OpenAiResponses,
                json!({"model":"alias","input":"complete","max_output_tokens":32}),
                Support::Convert,
                "/object",
                "response",
                "/output/0/content/0/text",
            ),
        ] {
            assert_eq!(Freebuff::new().supports(format), support);
            let req = request(format, false, body);
            let GatewayResponse::Complete { status, body, .. } =
                exchange(&server, &req).await.unwrap()
            else {
                panic!("expected a complete response");
            };
            assert_eq!(status, StatusCode::OK);
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], MODEL);
            assert_eq!(body.pointer(object).and_then(Value::as_str), Some(kind));
            assert_eq!(body.pointer(content).and_then(Value::as_str), Some("Hello"));
        }
    }

    #[tokio::test]
    async fn chat_sse_passes_through() {
        let server = upstream().await;
        let req = request(
            InboundFormat::OpenAiChat,
            true,
            json!({"model":"alias","messages":[{"role":"user","content":"stream"}],"stream":true}),
        );
        let GatewayResponse::Stream(mut stream) = exchange(&server, &req).await.unwrap() else {
            panic!("expected a stream");
        };
        assert_eq!(stream.next().await.unwrap().unwrap().data, CHUNK);
        assert_eq!(stream.next().await.unwrap().unwrap().data, "[DONE]");
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn rate_limit_preserves_retry_after() {
        let server = upstream().await;
        let req = request(
            InboundFormat::OpenAiChat,
            false,
            json!({"model":"alias","messages":[{"role":"user","content":"limited"}]}),
        );
        assert!(matches!(
            exchange(&server, &req).await,
            Err(UpstreamError::RateLimited { retry_after: Some(delay) })
                if delay == Duration::from_secs(7)
        ));
    }
}
