//! xAI OAuth adapter. Chat Completions and Responses share `https://api.x.ai/v1`;
//! the model id picks the endpoint. Client effort suffixes are not upstream ids.

use crate::{
    openai_compat::{classify_error, collect_error, OpenAiCompat},
    OpenAiResponses,
};
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use llmux_types::{
    provider, AuthMaterial, BuildError, Deployment, GatewayRequest, GatewayResponse, InboundFormat,
    LimitObservation, ProviderAdapter, ProviderKind, Support, UpstreamError,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::SystemTime};

const EFFORTS: &[&str] = &["xhigh", "high", "medium", "low"];
const RESPONSES: &[&str] = &[
    "grok-4.5",
    "grok-4.6",
    "grok-4.7",
    "grok-4.20-multi-agent-0309",
];
const GROK_SUBSCRIPTION_PROXY_HOST: &str = "cli-chat-proxy.grok.com";
const GROK_SUBSCRIPTION_IDENTITY: &[(&str, &str)] = &[
    ("x-xai-token-auth", "xai-grok-cli"),
    ("x-grok-client-identifier", "grok-shell"),
    ("x-grok-client-version", "1.0.46"),
];
const PROXY_ACCOUNT_ACTION: &[&str] = &["suspend", "banned", "terminated", "deactivated"];
/// Allowance wording outranks token wording: a refresh cannot refill a spent
/// plan, and a refreshed-then-repeated 403 would disable the credential.
const PROXY_ALLOWANCE_SPENT: &[&str] = &["limit", "quota", "credit", "usage", "exceeded"];
const PROXY_TOKEN_REJECTED: &[&str] = &[
    "invalid token",
    "invalid_token",
    "token expired",
    "expired token",
    "session expired",
    "unauthenticated",
    "unauthorized",
];
const EFFORT_ALLOWED: &[&str] = &["grok-4.3", "grok-4.20-0309-reasoning"];
const EFFORT_DENIED: &[&str] = &["grok-build-0.1", "grok-4.20-0309-non-reasoning"];

pub struct Xai(ProviderKind);

impl Xai {
    pub fn new() -> Self {
        Self(ProviderKind(provider::XAI.into()))
    }
}

impl Default for Xai {
    fn default() -> Self {
        Self::new()
    }
}

fn stripped(model: &str) -> (String, Option<&str>) {
    for effort in EFFORTS {
        let suffix = format!("-{effort}");
        if let Some(base) = model.strip_suffix(&suffix) {
            let effort = EFFORT_ALLOWED.contains(&base).then_some(*effort);
            return (base.to_owned(), effort);
        }
    }
    (model.to_owned(), None)
}

fn responses(model: &str) -> bool {
    RESPONSES.contains(&model)
}

fn subscription_proxy(base_url: &Uri) -> bool {
    base_url
        .host()
        .is_some_and(|host| host.eq_ignore_ascii_case(GROK_SUBSCRIPTION_PROXY_HOST))
}

/// The subscription proxy answers a spent weekly or credit allowance with 403
/// (the official Grok CLI maps its 402 and 403 to "You hit your weekly limit").
/// That is a plan allowance that refills, so the credential is parked and
/// recovers on its own instead of being disabled for the process lifetime.
/// A body that names an account action stays fatal so nothing keeps retrying
/// a suspended account; allowance wording parks; a body that names only a
/// token problem refreshes once.
fn proxy_forbidden(headers: &HeaderMap, body: Bytes) -> UpstreamError {
    if body.trim_ascii_start().starts_with(b"<") {
        return classify_error(StatusCode::FORBIDDEN, headers, body, SystemTime::now());
    }
    let text = String::from_utf8_lossy(&body).to_ascii_lowercase();
    if PROXY_ACCOUNT_ACTION
        .iter()
        .any(|marker| text.contains(marker))
    {
        UpstreamError::Auth { refreshable: false }
    } else if PROXY_ALLOWANCE_SPENT
        .iter()
        .any(|marker| text.contains(marker))
    {
        UpstreamError::QuotaExhausted {
            reset_at: None,
            body: Bytes::new(),
        }
    } else if PROXY_TOKEN_REJECTED
        .iter()
        .any(|marker| text.contains(marker))
    {
        UpstreamError::Auth { refreshable: true }
    } else {
        UpstreamError::QuotaExhausted {
            reset_at: None,
            body: Bytes::new(),
        }
    }
}

fn with_subscription_identity(headers: &mut HeaderMap, base_url: &Uri) {
    if !subscription_proxy(base_url) {
        return;
    }
    for (name, value) in GROK_SUBSCRIPTION_IDENTITY {
        if !headers.contains_key(*name) {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
    }
}

fn with_model(req: &GatewayRequest, body: Bytes, model: &str) -> GatewayRequest {
    GatewayRequest {
        format: req.format,
        model: model.into(),
        stream: req.stream,
        body,
        anthropic_headers: req.anthropic_headers.clone(),
        client_key: req.client_key.clone(),
        image_count: req.image_count,
        free_only: req.free_only,
        owned_subscription: req.owned_subscription,
        est_input_tokens: req.est_input_tokens,
        max_output_tokens: req.max_output_tokens,
        context_overflow: req.context_overflow,
        request_id: req.request_id.clone(),
        end_user: req.end_user.clone(),
        probe: req.probe,
    }
}

fn chat_body(body: &[u8], model: &str, effort: Option<&str>) -> Result<Bytes, BuildError> {
    let mut value: Value = serde_json::from_slice(body).map_err(|_| BuildError::InvalidBody)?;
    let object = value.as_object_mut().ok_or(BuildError::InvalidBody)?;
    let denied = EFFORT_DENIED.contains(&model);
    if denied {
        object.remove("reasoning_effort");
    } else if let Some(effort) = effort {
        object.insert("reasoning_effort".into(), json!(effort));
    }
    object.insert("model".into(), json!(model));
    Ok(Bytes::from(value.to_string()))
}

#[async_trait]
impl ProviderAdapter for Xai {
    fn kind(&self) -> &ProviderKind {
        &self.0
    }

    fn supports(&self, inbound: InboundFormat) -> Support {
        OpenAiCompat::new(provider::XAI).supports(inbound)
    }

    fn upstream_model_for_attempt(&self, req: &GatewayRequest, dep: &Deployment) -> Arc<str> {
        stripped(crate::upstream_model(req, dep)).0.into()
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError> {
        let (model, effort) = stripped(crate::upstream_model(req, dep));
        let mut headers = dep.headers.clone();
        with_subscription_identity(&mut headers, &dep.base_url);
        let dep = Deployment {
            upstream_model: model.clone().into(),
            headers,
            fallback: dep.fallback,
            idx: dep.idx,
            id: dep.id.clone(),
            provider: dep.provider.clone(),
            credential: dep.credential.clone(),
            base_url: dep.base_url.clone(),
            strip_request_fields: dep.strip_request_fields.clone(),
            shared_quota: None,
            priority: dep.priority,
            quota: dep.quota.clone(),
            timeout: dep.timeout,
            max_context: dep.max_context,
            nonstream_max_output_tokens: dep.nonstream_max_output_tokens,
            expires_at: dep.expires_at,
            priority_boost: dep.priority_boost,
            priority_boost_until: dep.priority_boost_until,
            free_until: None,
            free_until_source: None,
            billing: dep.billing,
            balance_consuming: dep.balance_consuming,
        };
        if responses(&model) {
            let mut request = OpenAiResponses::new()
                .build_request(req, &dep, auth)
                .await?;
            if let Some(effort) = effort {
                let mut body: Value =
                    serde_json::from_slice(request.body()).map_err(|_| BuildError::InvalidBody)?;
                body["reasoning"]["effort"] = json!(effort);
                *request.body_mut() = Bytes::from(body.to_string());
            }
            return Ok(request);
        }
        let body = if req.format == InboundFormat::OpenAiChat {
            chat_body(&req.body, &model, effort)?
        } else {
            req.body.clone()
        };
        let request = with_model(req, body, &model);
        OpenAiCompat::new(provider::XAI)
            .build_request(&request, &dep, auth)
            .await
    }

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        resp: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError> {
        if resp.status() == StatusCode::FORBIDDEN && subscription_proxy(&dep.base_url) {
            let (parts, body) = resp.into_parts();
            let body = collect_error(body).await;
            return Err(proxy_forbidden(&parts.headers, body));
        }
        let (model, _) = stripped(crate::upstream_model(req, dep));
        if responses(&model) {
            OpenAiResponses::new().parse_response(req, dep, resp).await
        } else {
            OpenAiCompat::new(provider::XAI)
                .parse_response(req, dep, resp)
                .await
        }
    }

    fn observe_limits(&self, headers: &HeaderMap) -> Option<LimitObservation> {
        OpenAiCompat::new(provider::XAI).observe_limits(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmux_types::{Billing, DeploymentIdx, QuotaSpec, RequestId};
    use std::time::Duration;

    fn dep_at(model: &str, base_url: &str) -> Deployment {
        Deployment {
            headers: HeaderMap::new(),
            fallback: false,
            idx: DeploymentIdx(0),
            id: "xai".into(),
            provider: ProviderKind(provider::XAI.into()),
            credential: "oauth".into(),
            base_url: base_url.parse().unwrap(),
            upstream_model: model.into(),
            strip_request_fields: Box::default(),
            shared_quota: None,
            priority: 0,
            quota: QuotaSpec::default(),
            timeout: Duration::from_secs(30),
            max_context: None,
            nonstream_max_output_tokens: None,
            expires_at: None,
            priority_boost: None,
            priority_boost_until: None,
            free_until: None,
            free_until_source: None,
            billing: Billing::Billed,
            balance_consuming: false,
        }
    }

    fn dep(model: &str) -> Deployment {
        dep_at(model, "https://api.x.ai/v1")
    }

    fn request(body: Value) -> GatewayRequest {
        GatewayRequest {
            format: InboundFormat::OpenAiChat,
            model: "public".into(),
            stream: false,
            body: Bytes::from(body.to_string()),
            anthropic_headers: HeaderMap::new(),
            est_input_tokens: 1,
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("req".into()),
            end_user: None,
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        }
    }

    #[tokio::test]
    async fn responses_models_keep_the_unsuffixed_id() {
        let adapter = Xai::new();
        let built = adapter
            .build_request(
                &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                &dep("grok-4.6-high"),
                &AuthMaterial::Bearer("synthetic-token".into()),
            )
            .await
            .unwrap();
        assert!(built.uri().to_string().ends_with("/v1/responses"));
        let body: Value = serde_json::from_slice(built.body()).unwrap();
        assert_eq!(body["model"], "grok-4.6");
        assert_eq!(built.headers()["authorization"], "Bearer synthetic-token");
    }

    #[tokio::test]
    async fn chat_effort_suffix_maps_to_reasoning_effort() {
        let adapter = Xai::new();
        let built = adapter
            .build_request(
                &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                &dep("grok-4.3-high"),
                &AuthMaterial::Bearer("synthetic-token".into()),
            )
            .await
            .unwrap();
        assert!(built.uri().to_string().ends_with("/chat/completions"));
        let body: Value = serde_json::from_slice(built.body()).unwrap();
        assert_eq!(body["model"], "grok-4.3");
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[tokio::test]
    async fn attempt_model_matches_the_chat_model_sent() {
        let adapter = Xai::new();
        let req = request(json!({"messages":[{"role":"user","content":"hi"}]}));
        let deployment = dep("grok-4.3-high");
        let reported = adapter.upstream_model_for_attempt(&req, &deployment);
        let built = adapter
            .build_request(
                &req,
                &deployment,
                &AuthMaterial::Bearer("synthetic-token".into()),
            )
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(built.body()).unwrap();
        assert_eq!(reported.as_ref(), "grok-4.3");
        assert_eq!(body["model"].as_str().unwrap(), reported.as_ref());
    }

    #[tokio::test]
    async fn subscription_proxy_adds_grok_cli_identity_headers() {
        let adapter = Xai::new();
        for model in ["grok-4.3", "grok-4.5"] {
            let built = adapter
                .build_request(
                    &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                    &dep_at(model, "https://cli-chat-proxy.grok.com/v1"),
                    &AuthMaterial::Bearer("synthetic-token".into()),
                )
                .await
                .unwrap();
            assert_eq!(built.headers()["x-xai-token-auth"], "xai-grok-cli");
            assert_eq!(built.headers()["x-grok-client-identifier"], "grok-shell");
            assert_eq!(built.headers()["x-grok-client-version"], "1.0.46");
        }
    }

    #[tokio::test]
    async fn subscription_proxy_deployment_headers_override_identity_defaults() {
        let adapter = Xai::new();
        let mut deployment = dep_at("grok-4.5", "https://cli-chat-proxy.grok.com/v1");
        deployment.headers.insert(
            "x-grok-client-version",
            http::HeaderValue::from_static("1.0.47"),
        );
        let built = adapter
            .build_request(
                &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                &deployment,
                &AuthMaterial::Bearer("synthetic-token".into()),
            )
            .await
            .unwrap();
        assert_eq!(built.headers()["x-xai-token-auth"], "xai-grok-cli");
        assert_eq!(built.headers()["x-grok-client-identifier"], "grok-shell");
        assert_eq!(built.headers()["x-grok-client-version"], "1.0.47");
    }

    #[tokio::test]
    async fn identity_headers_are_not_added_off_proxy() {
        let adapter = Xai::new();
        for base_url in ["https://api.x.ai/v1", "https://example.com/v1"] {
            let built = adapter
                .build_request(
                    &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                    &dep_at("grok-4.5", base_url),
                    &AuthMaterial::Bearer("synthetic-token".into()),
                )
                .await
                .unwrap();
            assert!(!built.headers().contains_key("x-xai-token-auth"));
            assert!(!built.headers().contains_key("x-grok-client-identifier"));
            assert!(!built.headers().contains_key("x-grok-client-version"));
        }
    }

    #[tokio::test]
    async fn grok_4_7_uses_the_responses_endpoint() {
        let adapter = Xai::new();
        let built = adapter
            .build_request(
                &request(json!({"messages":[{"role":"user","content":"hi"}]})),
                &dep("grok-4.7"),
                &AuthMaterial::Bearer("synthetic-token".into()),
            )
            .await
            .unwrap();
        assert!(built.uri().to_string().ends_with("/v1/responses"));
        let body: Value = serde_json::from_slice(built.body()).unwrap();
        assert_eq!(body["model"], "grok-4.7");
    }

    const PROXY: &str = "https://cli-chat-proxy.grok.com/v1";

    /// Parses a real upstream error reply as if it came from `base_url`.
    async fn parsed_error(
        model: &str,
        base_url: &str,
        status: u16,
        body: &'static str,
    ) -> UpstreamError {
        use http_body_util::Full;
        use hyper_util::{client::legacy::Client, rt::TokioExecutor};
        let server = llmux_testkit::TestServer::start(axum::Router::new().route(
            "/",
            axum::routing::get(move || async move {
                (http::StatusCode::from_u16(status).unwrap(), body)
            }),
        ))
        .await
        .unwrap();
        let reply = Client::builder(TokioExecutor::new())
            .build_http::<Full<Bytes>>()
            .request(Request::get(server.url()).body(Full::default()).unwrap())
            .await
            .unwrap();
        let mut req = request(json!({"messages":[{"role":"user","content":"hi"}]}));
        req.model = model.into();
        match Xai::new()
            .parse_response(&req, &dep_at(model, base_url), reply)
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("error reply parsed as success"),
        }
    }

    #[tokio::test]
    async fn subscription_proxy_403_parks_the_spent_plan_allowance() {
        // The official Grok CLI reports both 402 and 403 from the proxy as a
        // spent weekly/credit allowance. Neither may disable the credential.
        for model in ["grok-4.5", "grok-4.3"] {
            for body in [
                r#"{"error":{"message":"You hit your weekly limit."}}"#,
                r#"{"error":"forbidden"}"#,
                "",
                // Allowance wording wins over a broad auth word in the same body.
                r#"{"error":{"message":"unauthorized: weekly limit exceeded for this plan"}}"#,
                r#"{"error":{"message":"Unauthorized - credit limit reached"}}"#,
            ] {
                let err = parsed_error(model, PROXY, 403, body).await;
                assert!(
                    matches!(err, UpstreamError::QuotaExhausted { reset_at: None, .. }),
                    "{model} {body:?} -> {err:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn subscription_proxy_403_token_rejection_refreshes_first() {
        for body in [
            r#"{"error":{"message":"invalid token"}}"#,
            r#"{"error":{"code":"unauthenticated","message":"session expired"}}"#,
        ] {
            let err = parsed_error("grok-4.5", PROXY, 403, body).await;
            assert!(
                matches!(err, UpstreamError::Auth { refreshable: true }),
                "{body:?} -> {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn subscription_proxy_403_account_action_stays_fatal() {
        for body in [
            r#"{"error":{"message":"Your account has been suspended"}}"#,
            r#"{"error":{"message":"account banned for abuse"}}"#,
        ] {
            let err = parsed_error("grok-4.5", PROXY, 403, body).await;
            assert!(
                matches!(err, UpstreamError::Auth { refreshable: false }),
                "{body:?} -> {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn proxy_keeps_shared_classification_for_other_errors() {
        let waf = parsed_error("grok-4.5", PROXY, 403, "<html>blocked</html>").await;
        assert!(matches!(waf, UpstreamError::Server { .. }), "{waf:?}");
        let spent = parsed_error("grok-4.5", PROXY, 402, r#"{"error":"credits"}"#).await;
        assert!(
            matches!(spent, UpstreamError::QuotaExhausted { .. }),
            "{spent:?}"
        );
        let expired = parsed_error("grok-4.5", PROXY, 401, "{}").await;
        assert!(
            matches!(expired, UpstreamError::Auth { refreshable: true }),
            "{expired:?}"
        );
    }

    #[tokio::test]
    async fn api_403_off_the_proxy_is_unchanged() {
        let err = parsed_error(
            "grok-4.5",
            "https://api.x.ai/v1",
            403,
            r#"{"error":"forbidden"}"#,
        )
        .await;
        assert!(
            matches!(err, UpstreamError::Auth { refreshable: false }),
            "{err:?}"
        );
    }
}
