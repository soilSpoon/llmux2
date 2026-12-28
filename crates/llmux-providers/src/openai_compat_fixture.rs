//! Shared fixtures for the OpenAI-compatible Chat Completions adapter suites.
//!
//! `freebuff` and `freecode` speak the same wire shape behind different routes,
//! tokens and upstream error strings, so the test machinery lives here once and
//! each provider suite keeps only its provider-specific assertions.

use axum::{response::IntoResponse, routing::post, Json, Router};
use http::{header, HeaderMap, StatusCode};
use http_body_util::Full;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_testkit::TestServer;
use llmux_types::{
    AuthMaterial, Billing, Deployment, DeploymentIdx, GatewayRequest, GatewayResponse,
    InboundFormat, ProviderAdapter, ProviderKind, QuotaSpec, RequestId, UpstreamError,
};
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) const CHUNK: &str =
    r#"{"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;

/// One OpenAI-compatible gateway behind its provider-specific names and paths.
#[derive(Clone, Copy)]
pub(crate) struct Fixture {
    pub(crate) kind: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) id: &'static str,
    pub(crate) model: &'static str,
    pub(crate) request_model: &'static str,
    pub(crate) base_path: &'static str,
    pub(crate) route: &'static str,
    pub(crate) token: &'static str,
    pub(crate) completion_id: &'static str,
    pub(crate) limited_error: &'static str,
}

impl Fixture {
    pub(crate) fn deployment(&self, base: &str) -> Deployment {
        Deployment {
            headers: HeaderMap::new(),
            fallback: false,
            idx: DeploymentIdx(0),
            id: self.id.into(),
            provider: ProviderKind(self.provider.into()),
            credential: "key".into(),
            base_url: format!("{base}/{}", self.base_path).parse().unwrap(),
            upstream_model: self.model.into(),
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

    pub(crate) fn request(
        &self,
        format: InboundFormat,
        stream: bool,
        body: Value,
    ) -> GatewayRequest {
        GatewayRequest {
            format,
            model: self.request_model.into(),
            stream,
            body: body.to_string().into(),
            anthropic_headers: HeaderMap::new(),
            est_input_tokens: 1,
            max_output_tokens: None,
            context_overflow: None,
            request_id: RequestId("req".into()),
            end_user: Some("synthetic-user-hash".into()),
            client_key: None,
            image_count: 0,
            free_only: false,
            owned_subscription: false,
            probe: false,
        }
    }

    pub(crate) async fn upstream(&self) -> TestServer {
        let fixture = *self;
        TestServer::start(Router::new().route(
            fixture.route,
            post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers[header::AUTHORIZATION].to_str().unwrap(),
                    format!("Bearer {}", fixture.token)
                );
                assert_eq!(body["model"], fixture.model);
                assert!(body.get("user").is_none());
                assert!(body.get("input").is_none());
                assert_eq!(body["messages"][0]["role"], "user");
                match body["messages"][0]["content"].as_str().unwrap() {
                    "limited" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "7")],
                        Json(json!({"error": fixture.limited_error})),
                    )
                        .into_response(),
                    "stream" => {
                        assert_eq!(body["stream"], true);
                        assert_eq!(headers[header::ACCEPT], "text/event-stream");
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            format!("data: {CHUNK}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    }
                    "complete" => {
                        assert_eq!(headers[header::ACCEPT], "application/json");
                        Json(json!({
                            "id": fixture.completion_id, "object":"chat.completion", "model": fixture.model,
                            "choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3},
                        }))
                        .into_response()
                    }
                    _ => panic!("unexpected prompt"),
                }
            }),
        ))
        .await
        .unwrap()
    }
}

pub(crate) async fn exchange(
    fixture: &Fixture,
    adapter: &dyn ProviderAdapter,
    server: &TestServer,
    req: &GatewayRequest,
) -> Result<GatewayResponse, UpstreamError> {
    assert_eq!(adapter.kind().0.as_ref(), fixture.kind);
    let dep = fixture.deployment(&server.url());
    let client = Client::builder(TokioExecutor::new()).build_http();
    let outgoing = adapter
        .build_request(req, &dep, &AuthMaterial::Bearer(fixture.token.into()))
        .await
        .unwrap();
    assert!(outgoing.headers()[header::AUTHORIZATION].is_sensitive());
    let response = client.request(outgoing.map(Full::new)).await.unwrap();
    adapter.parse_response(req, &dep, response).await
}
