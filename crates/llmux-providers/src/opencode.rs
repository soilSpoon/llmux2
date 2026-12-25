use crate::OpenAiCompat;
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use hyper::body::Incoming;
use llmux_types::{
    provider, AuthMaterial, BuildError, Deployment, GatewayRequest, GatewayResponse, InboundFormat,
    LimitObservation, ProviderAdapter, ProviderKind, Support, UpstreamError,
};

pub struct OpenCode(OpenAiCompat);

impl OpenCode {
    pub fn new() -> Self {
        Self(OpenAiCompat::new(provider::OPENCODE))
    }
}

impl Default for OpenCode {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ProviderAdapter for OpenCode {
    fn kind(&self) -> &ProviderKind {
        self.0.kind()
    }

    fn supports(&self, inbound: InboundFormat) -> Support {
        match inbound {
            InboundFormat::OpenAiChat => Support::Passthrough,
            InboundFormat::OpenAiResponses | InboundFormat::AnthropicMessages => Support::No,
        }
    }

    fn fallback_on_quota_exhausted(&self) -> bool {
        false
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError> {
        if req.format != InboundFormat::OpenAiChat {
            return Err(BuildError::UnsupportedFormat);
        }
        if req.image_count > 0 {
            return Err(BuildError::ProviderContractViolation);
        }
        self.0.build_request(req, dep, auth).await
    }

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        resp: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError> {
        let (parts, body) = resp.into_parts();
        if parts.status == http::StatusCode::FORBIDDEN {
            // The free-tier client gate is not a credential refresh failure.
            // Preserve the provider's body so the caller can see the refusal.
            let body = crate::openai_compat::collect_error(body).await;
            return Err(UpstreamError::BadRequest {
                status: parts.status,
                body,
            });
        }
        self.0
            .parse_response(req, dep, Response::from_parts(parts, body))
            .await
    }

    fn observe_limits(&self, headers: &HeaderMap) -> Option<LimitObservation> {
        self.0.observe_limits(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn build_request_uses_configured_auth_without_client_identity() {
        use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};

        let adapter = OpenCode::new();
        let input = json!({
            "model": "synthetic-model",
            "stream": true,
            "messages": [{"role":"user","content":"synthetic prompt"}]
        });
        let request = GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "synthetic-model".into(),
            stream: true,
            body: Bytes::from(input.to_string()),
            anthropic_headers: HeaderMap::new(),
            est_input_tokens: 0,
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("request".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        };
        let deployment = Deployment {
            headers: HeaderMap::new(),
            fallback: false,
            idx: DeploymentIdx(0),
            id: "synthetic-opencode".into(),
            provider: ProviderKind(provider::OPENCODE.into()),
            credential: "credential".into(),
            base_url: provider::OPENCODE_BASE_URL.parse().unwrap(),
            upstream_model: "synthetic-model".into(),
            strip_request_fields: Box::default(),
            priority: 0,
            quota: QuotaSpec::default(),
            shared_quota: None,
            timeout: std::time::Duration::from_secs(5),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
        };
        let built = adapter
            .build_request(
                &request,
                &deployment,
                &AuthMaterial::Bearer("synthetic-opencode-key".into()),
            )
            .await
            .unwrap();

        assert_eq!(
            built.headers()[header::AUTHORIZATION],
            "Bearer synthetic-opencode-key"
        );
        for name in [
            "x-opencode-client",
            "x-opencode-project",
            "x-opencode-session",
            "x-opencode-session-id",
            "x-session-affinity",
            "x-session-id",
        ] {
            assert!(!built.headers().contains_key(name), "unexpected {name}");
        }
        if let Some(user_agent) = built.headers().get(header::USER_AGENT) {
            assert!(!user_agent.to_str().unwrap().starts_with("opencode/"));
        }
        let body: Value = serde_json::from_slice(built.body()).unwrap();
        assert_eq!(body["model"], "synthetic-model");
        assert_eq!(body["messages"], input["messages"]);
    }
}
