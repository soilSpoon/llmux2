use super::*;
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use hyper::body::Incoming;
use llmux_types::ErrorKind;
use llmux_types::{
    AuthError, AuthMaterial, Billing, BuildError, CanonicalModel, Capabilities,
    ClientVersionTracker, ContextOverflow, InboundFormat, LimitObservation, ProviderKind,
    RequestId, SseEvent,
};
use std::{collections::VecDeque, sync::Mutex};

struct Credential {
    refreshes: AtomicUsize,
    fail: bool,
    /// `current()` fails until a refresh has run (an expired token).
    stale: AtomicBool,
    /// `current()` fails even after a successful refresh (a dead credential).
    dead: AtomicBool,
    /// The credential was held (config-disabled or not yet needed): it has
    /// not signed in, so it has no material and its first refresh only
    /// starts it, without spending the one rotation.
    held: AtomicBool,
    /// Set by a test that wants the token to read like a key: the refresh
    /// count is appended to it instead of being the whole token.
    label: std::sync::OnceLock<&'static str>,
}

#[async_trait]
impl CredentialSource for Credential {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        if self.held.load(Ordering::Relaxed) {
            return Err(AuthError::Unavailable);
        }
        if self.dead.load(Ordering::Relaxed)
            || (self.stale.load(Ordering::Relaxed) && self.refreshes.load(Ordering::Relaxed) == 0)
        {
            return Err(AuthError::Unavailable);
        }
        Ok(AuthMaterial::Bearer(
            format!(
                "{}{}",
                self.label.get().unwrap_or(&""),
                self.refreshes.load(Ordering::Relaxed)
            )
            .into(),
        ))
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        // A held credential's first refresh starts it: the saved key is
        // loaded, nothing is re-read. Later refreshes rotate as usual.
        if self.held.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        if self.fail {
            Err(AuthError::RefreshFailed)
        } else {
            Ok(())
        }
    }

    fn awaiting_login(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }
}

struct Adapter {
    kind: ProviderKind,
    errors: Mutex<VecDeque<UpstreamError>>,
    build_errors: Mutex<VecDeque<BuildError>>,
    observed: Mutex<Option<LimitObservation>>,
    status: Arc<std::sync::atomic::AtomicU16>,
    stream_errors: Mutex<VecDeque<UpstreamError>>,
    complete_body: Mutex<Option<Bytes>>,
    stream_events: Mutex<VecDeque<SseEvent>>,
    calls: Mutex<Vec<(Arc<str>, Arc<str>)>>,
    cool_on_build: Mutex<Option<Arc<DeploymentLimits>>>,
    cool_on_repair: Mutex<Option<Arc<DeploymentLimits>>>,
    park_on_repair: Mutex<Option<Arc<AtomicU64>>>,
    wire_calls: Arc<AtomicUsize>,
    wire_model: Mutex<Option<Arc<str>>>,
    tracker: Mutex<Option<Arc<dyn llmux_types::ClientVersionTracker>>>,
    /// When set, a non-2xx answer becomes a 400 whose body echoes the bearer
    /// token the last build used, as an upstream that rejects a key does.
    echo_auth_error: AtomicBool,
    /// A test seam run when the upstream's answer is parsed, i.e. after the
    /// request was sent and before its leg is summarised.
    on_parse: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// A sensitive header the adapter adds to every request it builds, as
    /// a real adapter adds one the deployment's `headers` do not list.
    extra_sensitive_header: Mutex<Option<(http::HeaderName, &'static str)>>,
}

#[async_trait]
impl ProviderAdapter for Adapter {
    fn kind(&self) -> &ProviderKind {
        &self.kind
    }

    fn version_tracker(&self) -> Option<Arc<dyn llmux_types::ClientVersionTracker>> {
        self.tracker.lock().unwrap().clone()
    }

    fn observe_limits(&self, _: &HeaderMap) -> Option<LimitObservation> {
        self.observed.lock().unwrap().take()
    }

    fn supports(&self, format: InboundFormat) -> Support {
        match format {
            InboundFormat::AnthropicMessages => Support::Convert,
            _ => Support::Passthrough,
        }
    }

    fn upstream_model_for_attempt(&self, _req: &GatewayRequest, dep: &Deployment) -> Arc<str> {
        self.wire_model
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| dep.upstream_model.clone())
    }

    fn deployment_quota_parks_supply_unit(&self, dep: &Deployment) -> bool {
        llmux_types::pins_upstream_model(dep)
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError> {
        if let Some(error) = self.build_errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        if req.format == InboundFormat::AnthropicMessages
            && (req.body == "document" || req.body == "image" && dep.idx == DeploymentIdx(2))
        {
            return Err(BuildError::UnsupportedConversion);
        }
        if let Some(limits) = self.cool_on_build.lock().unwrap().take() {
            limits.cool_down(Duration::from_secs(30));
        }
        let token = match auth {
            AuthMaterial::Bearer(token) => token.clone(),
            AuthMaterial::None => "anon".into(),
            _ => panic!("expected bearer or anonymous auth"),
        };
        // Static deployment headers travel with the request as the real
        // adapters send them (`OpenAiCompat::build_request` extends the
        // request with `dep.headers`).
        let mut request = Request::post(dep.base_url.clone()).body(Bytes::new())?;
        request.headers_mut().extend(dep.headers.clone());
        if let Some((name, value)) = self.extra_sensitive_header.lock().unwrap().as_ref() {
            let mut value = http::HeaderValue::from_static(value);
            value.set_sensitive(true);
            request.headers_mut().insert(name.clone(), value);
        }
        self.calls.lock().unwrap().push((
            dep.id.clone(),
            request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map_or(token, |sent| {
                    sent.trim_start_matches("Bearer ").to_owned().into()
                }),
        ));
        Ok(request)
    }

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        _: &Deployment,
        _: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError> {
        if let Some(hook) = self.on_parse.lock().unwrap().take() {
            hook();
        }
        if let Some(error) = self.errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        if self.echo_auth_error.load(Ordering::Relaxed) {
            let token = self
                .calls
                .lock()
                .unwrap()
                .last()
                .map(|(_, token)| token.to_string())
                .unwrap_or_default();
            return Err(UpstreamError::BadRequest {
                status: StatusCode::BAD_REQUEST,
                body: Bytes::from(format!(
                    r#"{{"error":{{"message":"Incorrect API key: {token}"}}}}"#
                )),
            });
        }
        if req.stream {
            let mut events: Vec<_> = self
                .stream_events
                .lock()
                .unwrap()
                .drain(..)
                .map(Ok)
                .collect();
            if events.is_empty() {
                events.push(Ok(SseEvent {
                    event: None,
                    data: "{}".into(),
                }));
            }
            let tail = self.stream_errors.lock().unwrap().pop_front();
            return Ok(GatewayResponse::Stream(Box::pin(
                futures_util::stream::iter(events.into_iter().chain(tail.map(Err))),
            )));
        }
        Ok(GatewayResponse::Complete {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: self
                .complete_body
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default(),
        })
    }

    fn repair_rejected(&self, _: &Bytes, _: &UpstreamError) -> Option<Bytes> {
        if let Some(park) = self.park_on_repair.lock().unwrap().take() {
            // Land a budget park at the exact point between the rejected send
            // and its repaired resend.
            park.store(u64::MAX, Ordering::Relaxed);
            return Some(Bytes::from_static(b"repaired"));
        }
        let limits = self.cool_on_repair.lock().unwrap().take()?;
        limits.cool_down(Duration::from_secs(30));
        Some(Bytes::from_static(b"repaired"))
    }
}

type Fixture = (
    Executor,
    Arc<Adapter>,
    Arc<Credential>,
    llmux_testkit::TestServer,
);

async fn fixture(errors: Vec<UpstreamError>, refresh_fails: bool) -> Fixture {
    fixture_with_context(errors, refresh_fails, [None; 3]).await
}

async fn fixture_with_context(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
) -> Fixture {
    fixture_with_models(
        errors,
        refresh_fails,
        max_context,
        &[("model", &[0, 1, 2])],
        Default::default(),
    )
    .await
}

async fn fixture_with_models(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
    models: &[(&str, &[u32])],
    shared_quota: llmux_types::QuotaSpec,
) -> Fixture {
    fixture_full(
        errors,
        refresh_fails,
        max_context,
        models,
        shared_quota,
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await
}

/// `second_quota` is the quota of credential "second", used only by dep2.
#[allow(clippy::too_many_arguments)]
async fn fixture_full(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
    models: &[(&str, &[u32])],
    shared_quota: llmux_types::QuotaSpec,
    second_quota: llmux_types::QuotaSpec,
    split_routes: bool,
    request_log: Option<std::path::PathBuf>,
    expiry: [Option<SystemTime>; 3],
    boost: [Option<(i32, SystemTime)>; 3],
) -> Fixture {
    fixture_full_billing(
        errors,
        refresh_fails,
        max_context,
        models,
        shared_quota,
        second_quota,
        split_routes,
        request_log,
        expiry,
        boost,
        [Billing::Billed; 3],
        [None; 3],
    )
    .await
}

/// `billing[i]` sets dep i's billing; the rest is `fixture_full`.
#[allow(clippy::too_many_arguments)]
async fn fixture_full_billing(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
    models: &[(&str, &[u32])],
    shared_quota: llmux_types::QuotaSpec,
    second_quota: llmux_types::QuotaSpec,
    split_routes: bool,
    request_log: Option<std::path::PathBuf>,
    expiry: [Option<SystemTime>; 3],
    boost: [Option<(i32, SystemTime)>; 3],
    billing: [Billing; 3],
    static_auth: [Option<&'static str>; 3],
) -> Fixture {
    fixture_full_billing_cooldown(
        errors,
        refresh_fails,
        max_context,
        models,
        shared_quota,
        second_quota,
        split_routes,
        request_log,
        expiry,
        boost,
        billing,
        static_auth,
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
    )
    .await
}

/// `cooldown` is the config's cooldown policy, so a test can widen the gap
/// between `max` and `quota_max`. `static_auth[i]` is dep i's static
/// `Authorization` header value; `None` leaves the deployment without one.
/// A leg with one authenticates by that header alone: it names no credential.
#[allow(clippy::too_many_arguments)]
async fn fixture_full_billing_cooldown(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
    models: &[(&str, &[u32])],
    shared_quota: llmux_types::QuotaSpec,
    second_quota: llmux_types::QuotaSpec,
    split_routes: bool,
    request_log: Option<std::path::PathBuf>,
    expiry: [Option<SystemTime>; 3],
    boost: [Option<(i32, SystemTime)>; 3],
    billing: [Billing; 3],
    static_auth: [Option<&'static str>; 3],
    cooldown: llmux_config::CooldownConfig,
) -> Fixture {
    fixture_full_billing_cooldown_configured(
        errors,
        refresh_fails,
        max_context,
        models,
        shared_quota,
        second_quota,
        split_routes,
        request_log,
        expiry,
        boost,
        billing,
        static_auth,
        cooldown,
        ProviderKind("test".into()),
        |_, _| {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fixture_full_billing_cooldown_configured(
    errors: Vec<UpstreamError>,
    refresh_fails: bool,
    max_context: [Option<u32>; 3],
    models: &[(&str, &[u32])],
    shared_quota: llmux_types::QuotaSpec,
    second_quota: llmux_types::QuotaSpec,
    split_routes: bool,
    request_log: Option<std::path::PathBuf>,
    expiry: [Option<SystemTime>; 3],
    boost: [Option<(i32, SystemTime)>; 3],
    billing: [Billing; 3],
    static_auth: [Option<&'static str>; 3],
    cooldown: llmux_config::CooldownConfig,
    provider: ProviderKind,
    configure: impl FnOnce(&mut RuntimeConfig, &llmux_testkit::TestServer),
) -> Fixture {
    let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
    let served_status = status.clone();
    let wire_calls = Arc::new(AtomicUsize::new(0));
    let received = wire_calls.clone();
    let server = llmux_testkit::TestServer::start(axum::Router::new().fallback(move || {
        received.fetch_add(1, Ordering::Relaxed);
        let status = StatusCode::from_u16(served_status.load(Ordering::Relaxed)).unwrap();
        async move { (status, [("request-id", "req_fixture_1")], "ok") }
    }))
    .await
    .unwrap();
    let adapter = Arc::new(Adapter {
        kind: provider,
        errors: Mutex::new(errors.into()),
        build_errors: Mutex::new(VecDeque::new()),
        observed: Mutex::new(None),
        status,
        stream_errors: Mutex::new(VecDeque::new()),
        complete_body: Mutex::new(None),
        stream_events: Mutex::new(VecDeque::new()),
        calls: Mutex::new(Vec::new()),
        cool_on_build: Mutex::new(None),
        cool_on_repair: Mutex::new(None),
        park_on_repair: Mutex::new(None),
        wire_calls,
        wire_model: Mutex::new(None),
        tracker: Mutex::new(None),
        echo_auth_error: AtomicBool::new(false),
        on_parse: Mutex::new(None),
        extra_sensitive_header: Mutex::new(None),
    });
    let credential = Arc::new(Credential {
        refreshes: AtomicUsize::new(0),
        fail: refresh_fails,
        stale: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        held: AtomicBool::new(false),
        label: std::sync::OnceLock::new(),
    });
    let deployments = (0..3)
        .map(|i| Deployment {
            headers: static_auth[i as usize].map_or_else(HeaderMap::new, |value| {
                let mut headers = HeaderMap::new();
                // Marked sensitive as the config loader marks every
                // deployment header value, so the built request's secret
                // capture sees it the way a real one does.
                let mut value = http::HeaderValue::from_str(value).unwrap();
                value.set_sensitive(true);
                headers.insert(http::header::AUTHORIZATION, value);
                headers
            }),
            fallback: false,
            idx: DeploymentIdx(i),
            id: format!("dep{i}").into(),
            provider: adapter.kind.clone(),
            credential: if static_auth[i as usize].is_some() {
                "".into()
            } else if i < 2 {
                "first".into()
            } else {
                "second".into()
            },
            base_url: server.url().parse().unwrap(),
            upstream_model: if split_routes && i == 1 {
                "upstream-1"
            } else {
                "upstream"
            }
            .into(),
            strip_request_fields: Box::default(),
            priority: i as i32,
            quota: if i < 2 {
                shared_quota.clone()
            } else {
                Default::default()
            },
            shared_quota: None,
            timeout: Duration::from_secs(1),
            max_context: max_context[i as usize],
            nonstream_max_output_tokens: None,
            expires_at: expiry[i as usize],
            priority_boost: boost[i as usize].map(|(priority, _)| priority),
            priority_boost_until: boost[i as usize].map(|(_, until)| until),
            free_until: None,
            free_until_source: None,
            billing: billing[i as usize],
            balance_consuming: false,
        })
        .collect();
    let mut cfg = RuntimeConfig {
        free_catalogs: Box::new([]),
        discovered_legs: Box::new([]),
        model_allowed_keys: Default::default(),
        credential_disabled: Default::default(),
        server: llmux_config::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_keys: Box::new([]),
            key_policies: Box::new([]),
            deny: Box::new([]),
            request_timeout: Duration::from_secs(5),
            max_request_bytes: 32 * 1024 * 1024,
            request_body_memory_bytes: 1024 * 1024,
            request_body_spool_dir: std::path::PathBuf::from("/tmp/llmux-core-test-spool"),
            request_body_spool_budget_bytes: 512 * 1024 * 1024,
            shutdown_timeout: Duration::from_secs(60),
            drain_grace: Duration::from_secs(2),
            expose_routing_headers: true,
            dashboard_key: None,
            request_log,
            end_user_header: None,
            end_user_salt: None,
            end_user_from_body: false,
            remote_images: llmux_config::RemoteImages::Allow,
            max_image_bytes: None,
            leg_state_path: None,
            client_version_state_dir: None,
            ledger_recheck: Duration::from_secs(6 * 3600),
            leg_state_poll_interval: None,
            char_filters: Box::new([]),
        },
        routing: llmux_config::RoutingConfig {
            max_attempts: 4,
            fallback_on: Box::new([ErrorKind::RateLimited, ErrorKind::QuotaExhausted]),
        },
        cooldown,
        api_keys: HashMap::new(),
        shared_quotas: HashMap::new(),
        credit_pools: HashMap::new(),
        subscription_guards: HashMap::new(),
        credential_quotas: HashMap::from([("second".into(), second_quota)]),
        credential_meta: HashMap::new(),
        oauth: HashMap::new(),
        nous: HashMap::new(),
        dahl: HashMap::new(),
        autoclaw: HashMap::new(),
        acp_agents: HashMap::new(),
        catch_all: None,
        catch_all_exclude: Vec::new(),
        model_names: models
            .iter()
            .enumerate()
            .map(|(i, (name, _))| (Arc::from(*name), i))
            .collect(),
        models: models
            .iter()
            .map(|(name, deployments)| CanonicalModel {
                name: Arc::from(*name),
                capabilities: Capabilities::default(),
                context_overflow: ContextOverflow::default(),
                deployments: deployments.iter().copied().map(DeploymentIdx).collect(),
            })
            .collect(),
        deployments,
        model_upgrade_deployments: HashMap::new(),
        exact_first_upgrade_requests: Default::default(),
        exact_first_matching_deployments: Default::default(),
        budget_guards: Box::new([]),
        free_allowance_unknown: Box::new([]),
    };
    configure(&mut cfg, &server);
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = HashMap::from([
        (
            Arc::from("first"),
            credential.clone() as Arc<dyn CredentialSource>,
        ),
        (
            Arc::from("second"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }),
        ),
    ]);
    let log = cfg
        .server
        .request_log
        .as_deref()
        .map(crate::RequestLog::open)
        .transpose()
        .unwrap();
    (
        Executor::new(Arc::new(cfg), &registry, &credentials, log).unwrap(),
        adapter,
        credential,
        server,
    )
}

async fn fixture_with_restricted_routes(
    billing: [Billing; 3],
    configure: impl FnOnce(&mut RuntimeConfig, &llmux_testkit::TestServer),
) -> Fixture {
    fixture_full_billing_cooldown_configured(
        vec![],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        billing,
        [None; 3],
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        ProviderKind("test".into()),
        configure,
    )
    .await
}

async fn fixture_with_restricted_billed_fallback(
    errors: Vec<UpstreamError>,
    max_context: [Option<u32>; 3],
) -> Fixture {
    fixture_full_billing_cooldown_configured(
        errors,
        false,
        max_context,
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Free, Billing::Billed],
        [None; 3],
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        ProviderKind("test".into()),
        |cfg, _| {
            cfg.deployments[0].base_url =
                "https://opencode.ai/inference/openai/v1".parse().unwrap();
            cfg.deployments[2].fallback = true;
        },
    )
    .await
}

fn request() -> GatewayRequest {
    GatewayRequest {
        format: InboundFormat::OpenAiChat,
        model: "model".into(),
        stream: false,
        body: Bytes::new(),
        est_input_tokens: 0,
        anthropic_headers: HeaderMap::new(),
        max_output_tokens: None,
        context_overflow: None,
        request_id: RequestId("test".into()),
        end_user: None,
        client_key: Some("key_testfp".into()),
        image_count: 2,
        free_only: false,
        owned_subscription: false,
        probe: false,
    }
}

/// Skip cooldown time without letting virtual time fire network timeouts:
/// pause only after the request's I/O has completed, advance, then resume.
async fn elapse(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

#[tokio::test]
async fn spooled_replay_is_reread_for_each_failover_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 4096).unwrap();
    let replay = store
        .spool_bytes(br#"{"model":"model","messages":[]}"#)
        .unwrap();
    let (executor, _adapter, _credential, _server) = fixture(
        vec![UpstreamError::RateLimited { retry_after: None }],
        false,
    )
    .await;
    let mut req = request();
    req.body = Bytes::new();

    executor
        .execute_attributed_with_replay(req, Some(replay.clone()))
        .await
        .unwrap();

    assert_eq!(replay.read_count(), 2);
}

#[cfg(test)]
fn install_materialize_gate(
    path: &std::path::Path,
) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    MATERIALIZE_TEST_GATE.lock().unwrap().push((
        path.to_path_buf(),
        started.clone(),
        release.clone(),
    ));
    (started, release)
}

fn clear_materialize_gate(path: &std::path::Path) {
    MATERIALIZE_TEST_GATE
        .lock()
        .unwrap()
        .retain(|(gate_path, _, _)| gate_path != path);
}

#[tokio::test]
async fn spooled_materialization_finishes_before_admission() {
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 4096).unwrap();
    let replay = store
        .spool_bytes(br#"{"model":"model","messages":[]}"#)
        .unwrap();
    let (executor, _adapter, _credential, _server) = fixture_with_models(
        vec![],
        false,
        [None; 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            concurrent: Some(1),
            ..Default::default()
        },
    )
    .await;
    let limits = executor.bindings[0].limits.clone();
    let replay_path = replay.path().to_path_buf();
    let (started, release) = install_materialize_gate(&replay_path);
    let routing = tokio::spawn({
        let mut req = request();
        req.body = Bytes::new();
        async move {
            executor
                .execute_attributed_with_replay(req, Some(replay))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        limits.inflight(),
        Some(0),
        "spool materialization must finish before admission consumes the concurrency permit"
    );
    release.notify_one();
    routing.await.unwrap().unwrap();
    clear_materialize_gate(&replay_path);
}

#[tokio::test(start_paused = true)]
async fn spooled_materialization_uses_the_routing_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 4096).unwrap();
    let replay = store
        .spool_bytes(br#"{"model":"model","messages":[]}"#)
        .unwrap();
    let (executor, _adapter, _credential, _server) = fixture(vec![], false).await;
    let replay_path = replay.path().to_path_buf();
    let (started, _release) = install_materialize_gate(&replay_path);
    let routing = tokio::spawn({
        let mut req = request();
        req.body = Bytes::new();
        async move {
            executor
                .execute_attributed_with_replay(req, Some(replay))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    let result = tokio::time::timeout(Duration::from_secs(1), routing)
        .await
        .expect("spool materialization must obey the five-second routing deadline")
        .unwrap();
    assert!(matches!(
        result,
        Err(RoutedError {
            error: GatewayError::Client(UpstreamError::Timeout),
            ..
        })
    ));
    clear_materialize_gate(&replay_path);
}

#[tokio::test]
async fn refresh_once_then_success() {
    let (executor, adapter, credential, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], false).await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 2);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into()), ("dep0".into(), "1".into())]
    );
}

#[tokio::test]
async fn refreshed_retry_obeys_rpm_limit() {
    let (mut executor, adapter, credential, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], false).await;
    executor.bindings[0].limits = Arc::new(DeploymentLimits::new(llmux_types::QuotaSpec {
        rpm: Some(1),
        ..Default::default()
    }));
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 2);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into()), ("dep1".into(), "1".into())]
    );
}

#[tokio::test]
async fn refreshed_retry_releases_previous_concurrency_permit() {
    let (mut executor, _, _, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], false).await;
    executor.bindings[0].limits = Arc::new(DeploymentLimits::new(llmux_types::QuotaSpec {
        concurrent: Some(1),
        ..Default::default()
    }));
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 2);
}

#[tokio::test]
async fn failed_auth_disables_shared_credential_and_falls_back() {
    for refreshable in [true, false] {
        let (executor, adapter, credential, _server) = fixture(
            vec![
                UpstreamError::Auth { refreshable: true },
                UpstreamError::Auth { refreshable },
            ],
            false,
        )
        .await;
        let response = executor.execute(request()).await.unwrap();
        assert_eq!(response.deployment.as_ref(), "dep2");
        assert_eq!(response.attempts, 3);
        assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
        assert_eq!(
            executor
                .execute(request())
                .await
                .unwrap()
                .deployment
                .as_ref(),
            "dep2"
        );
        assert_eq!(adapter.calls.lock().unwrap().len(), 4);
    }
}

#[tokio::test]
async fn failed_refresh_disables_credential() {
    let (executor, _, credential, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], true).await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(response.attempts, 2);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn stale_auth_refreshes_and_recovers() {
    // A credential whose material is stale at build time gets one refresh
    // before the request is sent, instead of failing the whole request.
    let (executor, adapter, credential, _server) = fixture(vec![], false).await;
    credential.stale.store(true, Ordering::Relaxed);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 1);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "1".into())]
    );
}

/// A credential the config held back spends its first request only starting:
/// the saved key is loaded and the upstream refuses it. That refusal must
/// still buy the one rotation, or an enabled key parks without ever being
/// exchanged.
#[tokio::test]
async fn a_lazily_started_credential_still_rotates_once_after_a_refusal() {
    let (executor, adapter, credential, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], false).await;
    credential.held.store(true, Ordering::Relaxed);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    // The refused send counts one attempt; the rotated resend counts the
    // second.
    assert_eq!(response.attempts, 2);
    assert_eq!(
        credential.refreshes.load(Ordering::Relaxed),
        1,
        "the start did not spend the rotation; the refusal did"
    );
    assert!(credential.current().is_ok());
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into()), ("dep0".into(), "1".into())],
        "the refused key is exchanged and the resend carries the rotated one"
    );
}

#[tokio::test]
async fn stale_auth_dead_after_refresh_disables_credential_and_falls_back() {
    // Refresh succeeds but the credential still has no material: it trips
    // and the next candidate serves, like a send-phase auth failure.
    let (executor, adapter, credential, _server) = fixture(vec![], false).await;
    credential.dead.store(true, Ordering::Relaxed);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep2".into(), "0".into())]
    );
    // The credential stays disabled: later requests skip dep0/dep1 at select.
    let again = executor.execute(request()).await.unwrap();
    assert_eq!(again.deployment.as_ref(), "dep2");
}

#[tokio::test]
async fn stale_auth_failed_refresh_disables_credential_and_falls_back() {
    let (executor, adapter, credential, _server) = fixture(vec![], true).await;
    credential.dead.store(true, Ordering::Relaxed);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep2".into(), "0".into())]
    );
}

#[tokio::test]
async fn stale_auth_refresh_reuses_unsent_one_request_quota() {
    // A build-time refresh happens before anything reaches upstream. The
    // original admission is the one send's admission, not a spent retry:
    // even a one-request quota must still recover on the same deployment.
    let (mut executor, adapter, credential, _server) = fixture(vec![], false).await;
    executor.bindings[0].limits = Arc::new(DeploymentLimits::new(llmux_types::QuotaSpec {
        rpd: Some(1),
        ..Default::default()
    }));
    credential.stale.store(true, Ordering::Relaxed);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 1);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "1".into())]
    );
    assert_eq!(adapter.wire_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn stale_auth_unrecoverable_reports_exhaustion_not_invalid_request() {
    // A credential that dies at build time makes the candidate unavailable,
    // so a request that then only meets incompatible candidates exhausts
    // instead of failing as invalid input.
    let (executor, adapter, credential, _server) = fixture(vec![], false).await;
    credential.dead.store(true, Ordering::Relaxed);
    for _ in 0..2 {
        adapter
            .build_errors
            .lock()
            .unwrap()
            .push_back(BuildError::UnsupportedConversion);
    }
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    // The retry reports the same outcome: a credential that died for the
    // first request skips as disabled, which is still unavailability.
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
}

#[tokio::test]
async fn a_skipped_candidate_does_not_mask_an_earlier_transient() {
    // A timeout on one leg followed only by skipped and incompatible
    // candidates still returns the upstream error, not a bare exhaustion.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::Timeout],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [
            None,
            Some(SystemTime::now() - Duration::from_secs(60)),
            None,
        ],
        [None; 3],
    )
    .await;
    adapter
        .build_errors
        .lock()
        .unwrap()
        .push_back(BuildError::UnsupportedConversion);
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::Timeout))
    ));
}

#[tokio::test]
async fn expired_deployments_are_skipped() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![],
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [
            Some(SystemTime::now() - Duration::from_secs(60)),
            Some(SystemTime::now() + Duration::from_secs(3600)),
            None,
        ],
        [None; 3],
    )
    .await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );
}

#[tokio::test]
async fn restricted_primary_does_not_fall_through_to_billed_before_free_fallback() {
    let (executor, adapter, _, _server) = fixture_with_restricted_routes(
        [Billing::Free, Billing::Billed, Billing::Free],
        |cfg, _| {
            cfg.deployments[0].base_url =
                "https://opencode.ai/inference/openai/v1".parse().unwrap();
            cfg.deployments[1].fallback = true;
            cfg.deployments[2].fallback = true;
        },
    )
    .await;

    let response = executor.execute(request()).await.unwrap();

    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep2".into(), "0".into())],
        "the restricted primary and billed fallback must not be sent"
    );
}

#[tokio::test]
async fn restricted_routes_do_not_consume_equal_priority_affinity_slots() {
    let (executor, adapter, _, _server) =
        fixture_with_restricted_routes([Billing::Free; 3], |cfg, _| {
            cfg.deployments[0].base_url =
                "https://opencode.ai/inference/openai/v1".parse().unwrap();
            for deployment in cfg.deployments.iter_mut() {
                deployment.priority = 0;
            }
        })
        .await;

    for _ in 0..6 {
        let response = executor
            .execute(GatewayRequest {
                client_key: None,
                ..request()
            })
            .await
            .unwrap();
        assert_ne!(response.deployment.as_ref(), "dep0");
    }

    let calls = adapter.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    assert_eq!(
        calls.iter().filter(|(id, _)| id.as_ref() == "dep0").count(),
        0
    );
    assert_eq!(
        calls.iter().filter(|(id, _)| id.as_ref() == "dep1").count(),
        3
    );
    assert_eq!(
        calls.iter().filter(|(id, _)| id.as_ref() == "dep2").count(),
        3
    );
}

#[tokio::test]
async fn restricted_upgrade_does_not_put_a_higher_priority_billed_route_first() {
    let (executor, adapter, _, _server) = fixture_full_billing_cooldown_configured(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Free],
        [None; 3],
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        ProviderKind("test".into()),
        |cfg, _| {
            cfg.deployments[0].base_url =
                "https://opencode.ai/inference/openai/v1".parse().unwrap();
            cfg.deployments[1].priority = 0;
            cfg.deployments[2].priority = 10;
            cfg.model_upgrade_deployments
                .insert(0, vec![DeploymentIdx(0)].into_boxed_slice());
        },
    )
    .await;

    let response = executor.execute(request()).await.unwrap();

    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep2".into(), "0".into())],
        "the restricted upgrade must not make the billed direct route win"
    );
}

/// B1: an upgrade pair is the whole supply of a request name that carries no
/// leg of its own, and `route.rs` reads the pair's selected supply legs as the
/// request's candidates, so the request is served by the supply leg and sends
/// that leg's upstream model.
#[tokio::test]
async fn an_upgrade_pair_serves_a_request_name_that_has_no_leg_of_its_own() {
    let (executor, adapter, _, _server) = fixture_full_billing_cooldown_configured(
        Vec::new(),
        false,
        [None; 3],
        &[("upgrade-request", &[])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free; 3],
        [None; 3],
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        ProviderKind("test".into()),
        |cfg, _| {
            cfg.model_upgrade_deployments
                .insert(0, vec![DeploymentIdx(1)].into_boxed_slice());
        },
    )
    .await;

    let mut req = request();
    req.model = "upgrade-request".into();
    let response = executor.execute(req).await.unwrap();

    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "the pair's selected supply leg is the request name's only candidate"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())],
        "the request row has no leg of its own, so only the pair's supply leg is called"
    );
}

#[tokio::test]
async fn restricted_billed_fallback_does_not_widen_middle_out_context_limit() {
    let (executor, adapter, _, _server) =
        fixture_with_restricted_billed_fallback(Vec::new(), [Some(800), Some(1_000), Some(5_000)])
            .await;
    let result = executor
        .execute(GatewayRequest {
            context_overflow: Some(ContextOverflow::MiddleOut),
            ..sized_request(2_000, None)
        })
        .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("expected a context-length rejection for the eligible free route"),
    };

    assert!(
        matches!(
            &error,
            GatewayError::ContextLengthExceeded {
                limit: 1_000,
                middle_out: true,
                ..
            }
        ),
        "the blocked billed fallback must not widen the eligible free route's limit: {error:?}"
    );
    assert!(adapter.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restricted_billed_fallback_does_not_supply_a_zero_retry_hint() {
    let (executor, adapter, _, _server) = fixture_with_restricted_billed_fallback(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
        }],
        [None; 3],
    )
    .await;
    let result = executor.execute(request()).await;

    let retry_after = match result {
        Err(GatewayError::AllCandidatesExhausted {
            attempts: 1,
            retry_after: Some(retry_after),
        }) => retry_after,
        _ => panic!("expected exhaustion with the eligible free route's cooldown"),
    };
    assert!(retry_after > Duration::from_secs(2), "{retry_after:?}");
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );
}

#[tokio::test]
async fn same_level_spread_keeps_a_prompt_prefix_on_one_deployment() {
    let future = SystemTime::now() + Duration::from_secs(60);
    let (executor, _, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [Some((0, future)); 3],
    )
    .await;
    let repeated = || GatewayRequest {
        body: Bytes::from_static(b"shared-cache-prefix"),
        ..request()
    };

    let first = executor.execute(repeated()).await.unwrap().deployment;
    for _ in 0..4 {
        assert_eq!(
            executor.execute(repeated()).await.unwrap().deployment,
            first
        );
    }

    let mut spread = HashSet::new();
    for i in 0..24 {
        let routed = executor
            .execute(GatewayRequest {
                body: Bytes::from(format!("shared-cache-prefix-{i}")),
                ..request()
            })
            .await
            .unwrap()
            .deployment;
        spread.insert(routed);
    }
    assert!(
        spread.len() > 1,
        "distinct cache keys should spread across same-level deployments"
    );
}

#[tokio::test]
async fn spooled_replay_preserves_cache_affinity() {
    let future = SystemTime::now() + Duration::from_secs(60);
    let (executor, _, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [Some((0, future)); 3],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 4096).unwrap();
    let replay = store
        .spool_bytes(
            br#"{"model":"model","messages":[{"role":"system","content":"shared cache prefix"},{"role":"user","content":"question"}]}"#,
        )
        .unwrap();
    let spooled_request = || GatewayRequest {
        body: Bytes::new(),
        end_user: None,
        client_key: None,
        ..request()
    };

    let first = executor
        .execute_attributed_with_replay(spooled_request(), Some(replay.clone()))
        .await
        .unwrap()
        .deployment;
    for _ in 0..4 {
        assert_eq!(
            executor
                .execute_attributed_with_replay(spooled_request(), Some(replay.clone()))
                .await
                .unwrap()
                .deployment,
            first,
            "a spooled repeated prompt prefix should keep cache affinity"
        );
    }
}

#[tokio::test]
async fn spooled_replay_spreads_distinct_prompts_with_one_client_key() {
    let future = SystemTime::now() + Duration::from_secs(60);
    let (executor, _, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [Some((0, future)); 3],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 1_000_000).unwrap();
    let mut spread = HashSet::new();
    for i in 0..24 {
        let body = format!(
            r#"{{"model":"model","messages":[{{"role":"system","content":"cache prefix {i}"}},{{"role":"user","content":"question"}}]}}"#
        );
        let replay = store.spool_bytes(body.as_bytes()).unwrap();
        let routed = executor
            .execute_attributed_with_replay(
                GatewayRequest {
                    body: Bytes::new(),
                    ..request()
                },
                Some(replay),
            )
            .await
            .unwrap()
            .deployment;
        spread.insert(routed);
    }
    assert!(
        spread.len() > 1,
        "distinct spooled cache keys should spread even for one client key"
    );
}

#[test]
fn stable_prompt_extraction_stops_before_large_conversation_tail() {
    let tail = "x".repeat(1_800_000);
    let body = Bytes::from(format!(
        r#"{{"messages":[{{"role":"system","content":"shared system prompt with spaces"}},{{"role":"user","content":"{tail}"#
    ));
    let parts = stable_prompt_parts(&GatewayRequest { body, ..request() });
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], b"system");
    assert_eq!(parts[1], b"shared system prompt with spaces");
}

#[test]
fn stable_prompt_extraction_reads_multiple_leading_system_messages() {
    let parts = stable_prompt_parts(&GatewayRequest {
        body: Bytes::from_static(
            br#"{"messages":[{"role":"system","content":"first prefix"},{"role":"developer","content":"second prefix"},{"role":"user","content":"tail"}]}"#,
        ),
        ..request()
    });
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0], b"system");
    assert_eq!(parts[1], b"first prefix");
    assert_eq!(parts[2], b"developer");
    assert_eq!(parts[3], b"second prefix");
}

#[test]
fn stable_prompt_extraction_does_not_treat_nested_message_keys_as_top_level() {
    let parts = stable_prompt_parts(&GatewayRequest {
        body: Bytes::from_static(
            br#"{"messages":[{"role":"system","content":"shared prefix"},{"role":"user","content":"tail","messages":[{"role":"system","content":"nested poison"}]}]}"#,
        ),
        ..request()
    });
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], b"system");
    assert_eq!(parts[1], b"shared prefix");
}

#[test]
fn stable_prompt_extraction_reads_responses_instructions_after_input() {
    for body in [
        br#"{"input":"First question","instructions":"shared system prompt"}"#.as_slice(),
        br#"{"input":[{"role":"user","content":"First question"}],"instructions":"shared system prompt"}"#.as_slice(),
    ] {
        let parts = stable_prompt_parts(&GatewayRequest {
            format: InboundFormat::OpenAiResponses,
            body: Bytes::copy_from_slice(body),
            ..request()
        });
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], b"system");
        assert_eq!(parts[1], b"shared system prompt");
    }
}

#[test]
fn stable_prompt_extraction_covers_anthropic_and_responses_formats() {
    let anthropic = stable_prompt_parts(&GatewayRequest {
        format: InboundFormat::AnthropicMessages,
        body: Bytes::from_static(
            br#"{"system":"anthropic system prompt","messages":[{"role":"user","content":"tail"}]}"#,
        ),
        ..request()
    });
    assert_eq!(anthropic.len(), 2);
    assert_eq!(anthropic[0], b"system");
    assert_eq!(anthropic[1], b"anthropic system prompt");

    let responses = stable_prompt_parts(&GatewayRequest {
        format: InboundFormat::OpenAiResponses,
        body: Bytes::from_static(
            br#"{"instructions":"responses instructions","input":[{"role":"developer","content":"developer prefix"},{"role":"user","content":"tail"}]}"#,
        ),
        ..request()
    });
    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0], b"system");
    assert_eq!(responses[1], b"responses instructions");
    assert_eq!(responses[2], b"developer");
    assert_eq!(responses[3], b"developer prefix");
}

#[tokio::test]
async fn cache_affinity_uses_stable_system_prompt_not_conversation_tail() {
    let future = SystemTime::now() + Duration::from_secs(60);
    let (executor, _, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [Some((0, future)); 3],
    )
    .await;
    let system = "shared-system-prefix-".repeat(300);
    let body = |user: &str| {
        Bytes::from(
            serde_json::json!({
                "model": "model",
                "messages": [
                    {"role": "system", "content": system},
                    {"role": "user", "content": user},
                ],
            })
            .to_string(),
        )
    };

    let first = executor
        .execute(GatewayRequest {
            body: body("First question"),
            ..request()
        })
        .await
        .unwrap()
        .deployment;
    for user in ["Second question", "Third question"] {
        assert_eq!(
            executor
                .execute(GatewayRequest {
                    body: body(user),
                    ..request()
                })
                .await
                .unwrap()
                .deployment,
            first,
            "same stable system prefix should keep cache affinity despite a changing tail"
        );
    }
}

#[tokio::test]
async fn priority_boost_promotes_until_deadline_then_reverts() {
    let future = SystemTime::now() + Duration::from_secs(3600);
    let past = SystemTime::now() - Duration::from_secs(60);
    // While dep1's deadline is ahead, its boosted rank wins over dep0's lower
    // configured priority; dep2's lapsed boost keeps it last.
    let (executor, adapter, _, _server) = fixture_full(
        vec![],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None, Some((-1, future)), Some((-1, past))],
    )
    .await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );

    // With every deadline behind it, the configured order returns.
    let (executor, adapter, _, _server) = fixture_full(
        vec![],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None, Some((-1, past)), Some((-1, past))],
    )
    .await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into())]
    );
}

#[tokio::test]
async fn exhaustion_retry_hint_ignores_expired_deployments() {
    let (executor, _, _, _server) = fixture_full(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(30)),
        }],
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [
            None,
            Some(SystemTime::now() - Duration::from_secs(60)),
            None,
        ],
        [None; 3],
    )
    .await;
    let Err(GatewayError::AllCandidatesExhausted { retry_after, .. }) =
        executor.execute(request()).await
    else {
        panic!("expected exhaustion")
    };
    assert!(retry_after.is_some_and(|wait| wait > Duration::from_secs(2)));
}

#[tokio::test]
async fn transient_errors_fall_back() {
    for error in [
        UpstreamError::Server {
            status: StatusCode::BAD_GATEWAY,
            body: Bytes::new(),
        },
        UpstreamError::Timeout,
        UpstreamError::Connect,
    ] {
        let (executor, _, credential, _server) = fixture(vec![error], false).await;
        let response = executor.execute(request()).await.unwrap();
        assert_eq!(response.deployment.as_ref(), "dep1");
        assert_eq!(response.attempts, 2);
        assert_eq!(credential.refreshes.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn exhausted_transient_errors_return_last_error() {
    let (executor, _, _, _server) = fixture(
        vec![
            UpstreamError::Server {
                status: StatusCode::BAD_GATEWAY,
                body: Bytes::new(),
            },
            UpstreamError::Connect,
            UpstreamError::Timeout,
        ],
        false,
    )
    .await;
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::Timeout))
    ));
}

/// AI Horde shape (WO-SUPPLY-REPAIR, 2026-12-04 reading): anonymous, prio 0,
/// so every request first collects a run of 503s. A 503 is a transient
/// server answer: it parks nothing and the same request moves on to the
/// next leg instead of retrying the refusing one. The fixture's errors are
/// served in call order, so two 503s refuse the first two legs and the
/// request finishes on the third; no leg is tried twice. The refusing legs
/// stay eligible for the next request (no park), so recovery is automatic.
#[tokio::test]
async fn a_503_from_the_first_leg_lets_the_same_request_finish_on_the_next_leg() {
    let (executor, adapter, _, _server) = fixture(
        vec![
            UpstreamError::Server {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: Bytes::new(),
            },
            UpstreamError::Server {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: Bytes::new(),
            },
        ],
        false,
    )
    .await;
    let result = executor.execute(request()).await;
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        calls,
        ["dep0", "dep1", "dep2"],
        "each 503 moves the same request to the next leg; none is retried"
    );
    // Nothing is parked: the refusing leg is selected again next time.
    let calls = adapter.calls.lock().unwrap().len();
    executor.execute(request()).await.unwrap();
    let after: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .skip(calls)
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(after, ["dep0"], "a 503 leaves the refusing leg eligible");
}

/// G: a provider-side 4xx refuses the leg, not the request. The next
/// candidate is tried and the refusing leg is parked for the request.
#[tokio::test]
async fn provider_side_4xx_moves_the_same_request_to_the_next_leg() {
    let body = || Bytes::from_static(br#"{"error":{"code":"x"}}"#);
    let cases: Vec<(&str, UpstreamError)> = vec![
        (
            "arrearage 400",
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: body(),
            },
        ),
        (
            "422",
            UpstreamError::ProviderRejected {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                body: body(),
            },
        ),
        (
            "404 model not found",
            UpstreamError::ModelNotFound {
                status: StatusCode::NOT_FOUND,
                body: body(),
            },
        ),
        ("426 client version", UpstreamError::ClientVersion),
        ("401 auth", UpstreamError::Auth { refreshable: false }),
        (
            "403 not provisioned",
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN,
            },
        ),
    ];
    for (name, error) in cases {
        // dep0 and dep1 share a credential; dep2 is on another. An account
        // state (quota) cools the shared credential, so the request must
        // continue on dep2. Every other refusal leaves dep1 eligible.
        let cools_credential = matches!(error, UpstreamError::QuotaExhausted { .. });
        let (executor, adapter, _, _server) = fixture(vec![error], false).await;
        let result = executor.execute(request()).await;
        assert!(result.is_ok(), "{name}: {:?}", result.as_ref().err());
        let calls: Vec<String> = adapter
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(dep, _)| dep.to_string())
            .collect();
        // The refusing leg is never retried, and at least one other leg
        // is tried. A quota cools the credential dep0 and dep1 share, so
        // that case continues on dep2; a 426 parks dep0 and may spend its
        // one version refresh on the way, so only the first call and the
        // count of distinct legs are pinned here.
        assert_eq!(calls.first().map(String::as_str), Some("dep0"), "{name}");
        assert!(
            calls.iter().any(|dep| dep != "dep0"),
            "{name}: no other leg was tried: {calls:?}"
        );
        if cools_credential {
            assert_eq!(calls, ["dep0", "dep2"], "{name}");
        }
    }
}

/// A leg that authenticates with a static `Authorization` header and no
/// credential is sent with `AuthMaterial::None`, so the credential's
/// secrets cannot mask anything. The key is still on the wire: an upstream
/// that echoes it in an error body must not get it into `requests.jsonl`.
#[tokio::test]
async fn an_error_summary_masks_a_static_authorization_header() {
    let key = "live-RED-STATIC-KEY-789";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full_billing(
        // The upstream answers the anonymous leg with a 422 whose body
        // echoes the static key without its scheme.
        vec![UpstreamError::ProviderRejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Bytes::from(format!(r#"{{"error":{{"message":"bad key {key}"}}}}"#)),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [Some("Bearer live-RED-STATIC-KEY-789"), None, None],
    )
    .await;
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the refusal ends the request");
    assert!(
        matches!(
            error,
            GatewayError::Client(UpstreamError::ProviderRejected { .. })
        ),
        "the refusal ends the request: {error:?}"
    );
    // dep0 was built with no credential material: only the static header
    // carried the key, and the fake adapter records the header's value as
    // the real adapters send it.
    assert_eq!(
        adapter.calls.lock().unwrap()[0].1.as_ref(),
        "live-RED-STATIC-KEY-789"
    );
    // The writer thread drains on drop; the record is on disk after it.
    drop(executor);
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let logged = serde_json::to_string(&lines[0]["legs"][0]["error_summary"]).unwrap();
    assert!(
        !logged.contains(key),
        "the static header's key must be masked in {logged}"
    );
    assert!(logged.contains("<masked>"), "{logged}");
}

#[tokio::test]
async fn a_refusal_returned_to_the_client_masks_the_static_authorization_header() {
    let key = "live-RED-STATIC-KEY-456";
    let dir = tempfile::tempdir().unwrap();
    let (executor, _adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::ProviderRejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Bytes::from(format!(r#"{{"error":{{"message":"bad key {key}"}}}}"#)),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(dir.path().join("requests.jsonl")),
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [Some("Bearer live-RED-STATIC-KEY-456"), None, None],
    )
    .await;
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the refusal ends the request");
    let GatewayError::Client(UpstreamError::ProviderRejected { body, .. }) = &error else {
        panic!("expected the provider's refusal, got {error:?}");
    };
    let body = String::from_utf8_lossy(body);
    assert!(
        !body.contains(key),
        "the client's refusal body must not carry the key: {body}"
    );
    assert!(body.contains("<masked>"), "{body}");
}

#[tokio::test]
async fn a_masked_refusal_stays_valid_json_when_the_key_ends_the_message() {
    // A key echoed as the last thing in the message: masking must take
    // the key and nothing else, or the closing quote and brace go with it
    // and the server cannot read the provider's details.
    let key = "sk-RED-KEY-000";
    let (executor, _adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::ProviderRejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Bytes::from(format!(
                r#"{{"error":{{"message":"bad key {key}","type":"invalid_request_error"}}}}"#
            )),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [Some("Bearer sk-RED-KEY-000"), None, None],
    )
    .await;
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the refusal ends the request");
    let GatewayError::Client(UpstreamError::ProviderRejected { body, .. }) = &error else {
        panic!("expected the provider's refusal, got {error:?}");
    };
    let text = String::from_utf8_lossy(body);
    assert!(
        !text.contains(key),
        "the client's refusal body must not carry the key: {text}"
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(&text).is_ok(),
        "the refusal must stay JSON: {text}"
    );
}

#[tokio::test]
async fn a_refusal_masks_the_json_escaped_copies_of_a_sent_key() {
    // A provider may echo the key once literally and once as a JSON string
    // with escapes (`\u003c` for `<`). Masking the literal copy alone
    // leaves the escaped one, which decodes to the whole key.
    let key = "k-\"<x>\\-RED-ESCAPE-1";
    let escaped = serde_json::to_string(key).unwrap();
    let escaped = &escaped[1..escaped.len() - 1];
    assert_ne!(key, escaped, "the fixture key must need JSON escapes");
    let (executor, _adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::ProviderRejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Bytes::from(format!(
                r#"{{"error":{{"message":"bad key {key} and {escaped}","type":"invalid_request_error"}}}}"#
            )),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [Some("Bearer k-\"<x>\\-RED-ESCAPE-1"), None, None],
    )
    .await;
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the refusal ends the request");
    let GatewayError::Client(UpstreamError::ProviderRejected { body, .. }) = &error else {
        panic!("expected the provider's refusal, got {error:?}");
    };
    let text = String::from_utf8_lossy(body);
    assert!(
        !text.contains(key) && !text.contains(escaped),
        "the client's refusal body must carry neither copy of the key: {text}"
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(&text).is_ok(),
        "the refusal must stay JSON: {text}"
    );
}

#[tokio::test]
async fn a_server_error_body_returned_to_the_client_masks_a_sent_key() {
    // A 5xx body is a transient outcome: when it is the last one, its body
    // goes to the client like a refusal's and must be masked the same way.
    let key = "sk-RED-SERVER-KEY-000";
    let (executor, _adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::Server {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: Bytes::from(format!(r#"{{"error":{{"message":"key {key} blew up"}}}}"#)),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [Some("Bearer sk-RED-SERVER-KEY-000"), None, None],
    )
    .await;
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the server error ends the request");
    let GatewayError::Client(UpstreamError::Server { body, .. }) = &error else {
        panic!("expected the upstream's server error, got {error:?}");
    };
    let text = String::from_utf8_lossy(body);
    assert!(
        !text.contains(key),
        "the client's error body must not carry the key: {text}"
    );
}

/// A provider refusal (422 / 404 without `model_not_found`) is the last
/// word about the request even when the candidates after it are cooling:
/// the spec promises the last refusal's status and body, not a generic 429.
#[tokio::test]
async fn a_provider_rejection_survives_a_cooling_next_candidate() {
    let rejected = || UpstreamError::ProviderRejected {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        body: Bytes::from_static(br#"{"error":{"message":"shape not served"}}"#),
    };
    // The model's candidates are dep0 and dep2: dep1 shares dep0's
    // credential, and a leg's limits are shared across one credential.
    let (executor, adapter, _, _server) = fixture_with_models(
        vec![rejected()],
        false,
        [None; 3],
        &[("model", &[0, 2])],
        Default::default(),
    )
    .await;
    // dep2 is cooling before the request runs; dep0 answers 422.
    executor.bindings[2]
        .limits
        .cool_down(Duration::from_secs(30));
    let result = executor.execute(request()).await;
    let calls: Vec<String> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0"], "no cooling candidate is sent");
    let error = result.err().expect("the request ends with the 422 refusal");
    assert!(
        matches!(
            error,
            GatewayError::Client(UpstreamError::ProviderRejected { status, .. })
                if status == StatusCode::UNPROCESSABLE_ENTITY
        ),
        "the last refusal is returned, not a generic exhaustion: {error:?}"
    );
}

/// G5: a free-only request whose first free leg is refused by the
/// provider (a 422, a 404 that is not a model lookup, a 426, a 401, a 403,
/// or a spent free quota on 429) continues on the next free leg of the same
/// model. The billed leg between them is never called, and the buyer sees
/// the one response the free leg gave.
#[tokio::test]
async fn free_only_request_refused_by_a_provider_moves_to_the_next_free_leg_and_never_calls_the_billed_leg(
) {
    let body = || Bytes::from_static(br#"{"error":{"code":"x"}}"#);
    // The cases are the provider's refusals of a free leg. An Arrearage
    // 400 reaches the route as `QuotaExhausted` (the adapter classifies
    // it, see `classify_error`), the last case here; a 400 from a host
    // without a documented error table stays terminal by spec and is
    // covered by `buyer_side_400_ends_the_request_without_failover`.
    let cases: Vec<(&str, UpstreamError)> = vec![
        (
            "422",
            UpstreamError::ProviderRejected {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                body: body(),
            },
        ),
        (
            "404 not a model lookup",
            UpstreamError::ProviderRejected {
                status: StatusCode::NOT_FOUND,
                body: body(),
            },
        ),
        ("426 client version", UpstreamError::ClientVersion),
        ("401 auth", UpstreamError::Auth { refreshable: false }),
        (
            "403 not provisioned",
            UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN,
            },
        ),
        (
            "429 free quota spent (Arrearage 400 classifies the same)",
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: body(),
            },
        ),
    ];
    // A stated token allowance keeps both free legs in the higher-priority
    // stated tier; this test is about failure classification, not rank.
    let allowance = || llmux_types::QuotaSpec {
        fixed: vec![llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Tokens,
            max: 1_000_000,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        }],
        ..Default::default()
    };
    for (name, error) in cases {
        // dep0 (refuses) is a free leg on credential "first"; dep1 is the
        // billed leg on the same credential; dep2 (answers) is a free leg
        // on credential "second". The free-only request must skip dep1 and
        // reach dep2 whether the refusal parks only dep0 (a 422, a 404, a
        // 426, a 401, a 403) or cools credential "first" (a spent quota).
        let (executor, adapter, _, _server) = fixture_full_billing(
            vec![error],
            false,
            [None; 3],
            &[("model", &[0, 1, 2])],
            allowance(),
            allowance(),
            false,
            None,
            [None; 3],
            [None; 3],
            [Billing::Free, Billing::Billed, Billing::Free],
            [None; 3],
        )
        .await;
        let result = executor
            .execute(GatewayRequest {
                free_only: true,
                owned_subscription: false,
                ..request()
            })
            .await;
        assert!(
            result.is_ok(),
            "{name}: the request did not reach the next free leg: {:?}",
            result.as_ref().err()
        );
        let calls: Vec<String> = adapter
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(dep, _)| dep.to_string())
            .collect();
        assert_eq!(
            calls.first().map(String::as_str),
            Some("dep0"),
            "{name}: the first free leg is tried first"
        );
        assert_eq!(
            calls,
            ["dep0", "dep2"],
            "{name}: the refusal is not retried, the billed leg is skipped, and the next free leg answers"
        );
    }
}

/// G: a buyer's malformed 400 ends the request at once; the other
/// candidates are not tried.
#[tokio::test]
async fn buyer_side_400_ends_the_request_without_failover() {
    let (executor, adapter, _, _server) = fixture(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(
                br#"{"error":{"type":"invalid_request_error","message":"bad input"}}"#,
            ),
        }],
        false,
    )
    .await;
    let result = executor.execute(request()).await;
    assert!(matches!(
        result,
        Err(GatewayError::Client(UpstreamError::BadRequest { .. }))
    ));
    let calls: Vec<String> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0"], "a buyer-side 400 does not fail over");
}

#[tokio::test]
async fn exhaustion_after_transient_then_quota_returns_limits() {
    let (executor, _, _, _server) = fixture(
        vec![
            UpstreamError::Timeout,
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: Bytes::new(),
            },
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: Bytes::new(),
            },
        ],
        false,
    )
    .await;
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { attempts: 3, .. })
    ));
}

#[tokio::test]
async fn retry_after_excludes_a_deployment_that_does_not_have_the_model() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::ModelNotFound {
            status: StatusCode::NOT_FOUND,
            body: Bytes::new(),
        }],
        false,
        [None; 3],
        &[("model", &[0, 2])],
        Default::default(),
        llmux_types::QuotaSpec {
            rpm: Some(1),
            ..Default::default()
        },
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    drop(executor.bindings[2].limits.admit(1).unwrap());

    let Err(GatewayError::AllCandidatesExhausted {
        attempts,
        retry_after,
    }) = executor.execute(request()).await
    else {
        panic!("expected the backup's quota to block routing");
    };
    assert_eq!(attempts, 1);
    assert_eq!(adapter.calls.lock().unwrap()[0].0.as_ref(), "dep0");
    assert!(
        retry_after.is_some_and(|wait| !wait.is_zero()),
        "retry_after = {retry_after:?}"
    );
}

#[tokio::test]
async fn cooldown_before_repair_returns_original_rejection_without_resending() {
    let rejection = Bytes::from_static(b"deprecated parameter");
    let (executor, adapter, _, _server) = fixture_with_models(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: rejection.clone(),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            rpm: Some(2),
            ..Default::default()
        },
    )
    .await;
    adapter.status.store(400, Ordering::Relaxed);
    *adapter.cool_on_repair.lock().unwrap() = Some(executor.bindings[0].limits.clone());

    let result = executor.execute_attributed(request()).await;
    assert_eq!(adapter.wire_calls.load(Ordering::Relaxed), 1);
    let Err(error) = result else {
        panic!("expected the original rejection");
    };
    assert_eq!(error.attempts, 1);
    assert!(matches!(
        error.error,
        GatewayError::Client(UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body,
        }) if body == rejection
    ));
}

#[tokio::test]
async fn budget_park_before_repair_resend_skips_the_resend() {
    // A repair resend is another upstream send. A park that lands after the
    // rejection but before the resend must stop it exactly like a cooldown.
    let rejection = Bytes::from_static(b"deprecated parameter");
    let (executor, adapter, _, _server) = fixture_with_models(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: rejection.clone(),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            rpm: Some(2),
            ..Default::default()
        },
    )
    .await;
    adapter.status.store(400, Ordering::Relaxed);
    *adapter.park_on_repair.lock().unwrap() =
        Some(executor.bindings[0].budget_parked_until.clone());

    let result = executor.execute_attributed(request()).await;
    assert_eq!(adapter.wire_calls.load(Ordering::Relaxed), 1);
    let Err(error) = result else {
        panic!("expected the original rejection");
    };
    assert_eq!(error.attempts, 1);
    assert!(matches!(
        error.error,
        GatewayError::Client(UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body,
        }) if body == rejection
    ));
}

#[tokio::test]
async fn client_error_does_not_fall_back() {
    let (executor, adapter, _, _server) = fixture(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::new(),
        }],
        false,
    )
    .await;
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::BadRequest { .. }))
    ));
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn no_errors_succeeds_without_refresh() {
    let (executor, _, credential, _server) = fixture(vec![], false).await;
    assert_eq!(executor.execute(request()).await.unwrap().attempts, 1);
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 0);
}

fn sized_request(prompt_tokens: u32, max_output_tokens: Option<u32>) -> GatewayRequest {
    GatewayRequest {
        est_input_tokens: prompt_tokens,
        max_output_tokens,
        ..request()
    }
}

#[tokio::test]
async fn twenty_thousand_token_request_routes_to_the_larger_window() {
    let (executor, adapter, _, _server) =
        fixture_with_context(vec![], false, [Some(8_192), Some(32_768), Some(8_192)]).await;
    let response = executor.execute(sized_request(20_000, None)).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 1);
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn skips_deployments_whose_context_is_too_small() {
    let (executor, adapter, _, _server) =
        fixture_with_context(vec![], false, [Some(100), None, Some(1000)]).await;
    let response = executor.execute(sized_request(80, Some(30))).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 1);
    let response = executor.execute(sized_request(80, Some(20))).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejects_requests_that_fit_no_deployment_without_calling_upstream() {
    let (executor, adapter, _, _server) =
        fixture_with_context(vec![], false, [Some(100), Some(4000), Some(1000)]).await;
    assert!(matches!(
        executor.execute(sized_request(3990, Some(20))).await,
        Err(GatewayError::ContextLengthExceeded {
            limit: 4000,
            prompt_tokens: 3990,
            max_output_tokens: Some(20),
            middle_out: false,
        })
    ));
    assert!(matches!(
        executor
            .execute(sized_request(u32::MAX, Some(u32::MAX)))
            .await,
        Err(GatewayError::ContextLengthExceeded { limit: 4000, .. })
    ));
    let middle_out = GatewayRequest {
        context_overflow: Some(ContextOverflow::MiddleOut),
        ..sized_request(4001, None)
    };
    assert!(matches!(
        executor.execute(middle_out).await,
        Err(GatewayError::ContextLengthExceeded {
            middle_out: true,
            ..
        })
    ));
    assert!(adapter.calls.lock().unwrap().is_empty());
    let response = executor.execute(sized_request(3990, None)).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
}

#[tokio::test]
async fn context_preflight_ignores_parked_deployments() {
    // dep0's 4000-token window is parked by a missing allowance; a request
    // that fits only it must be rejected by the preflight instead of
    // routing into legs that cannot serve it.
    // split_routes gives dep1 its own upstream model so dep0's missing
    // allowance parks only dep0's leg.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN,
        }],
        false,
        [Some(4000), Some(100), Some(100)],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.execute(sized_request(50, Some(10))).await.unwrap();
    assert!(executor.bindings[0].limits.not_provisioned());
    assert!(matches!(
        executor.execute(sized_request(200, Some(10))).await,
        Err(GatewayError::ContextLengthExceeded { limit: 100, .. })
    ));
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

async fn fixture_with_quota_402_park() -> Fixture {
    let fixture = fixture_full_billing(
        vec![],
        false,
        [Some(1000), None, Some(100)],
        &[("model", &[0, 2]), ("parked-only", &[0])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free; 3],
        [None; 3],
    )
    .await;
    let (executor, adapter, _, _) = &fixture;
    for wait in [1, 2, 4, 0] {
        adapter.status.store(402, Ordering::Relaxed);
        adapter
            .errors
            .lock()
            .unwrap()
            .push_back(UpstreamError::QuotaExhausted {
                reset_at: None,
                body: Bytes::new(),
            });
        assert_eq!(
            executor
                .execute(request())
                .await
                .unwrap()
                .deployment
                .as_ref(),
            "dep2"
        );
        tokio::time::advance(Duration::from_secs(wait)).await;
    }
    fixture
}

#[tokio::test(start_paused = true)]
async fn resetless_402_park_does_not_block_middle_out_for_a_smaller_leg() {
    let (executor, _, _, _server) = fixture_with_quota_402_park().await;
    let large = GatewayRequest {
        est_input_tokens: 500,
        context_overflow: Some(llmux_types::ContextOverflow::MiddleOut),
        ..request()
    };
    let result = executor.execute(large).await;
    assert!(
        matches!(
            result,
            Err(GatewayError::ContextLengthExceeded {
                limit: 100,
                middle_out: true,
                ..
            })
        ),
        "expected truncation to the available leg, got {:?}",
        result.err()
    );
}

#[tokio::test(start_paused = true)]
async fn resetless_402_park_reports_retry_after_when_only_the_parked_leg_fits() {
    let (executor, _, _, _server) = fixture_with_quota_402_park().await;
    let result = executor.execute(sized_request(500, None)).await;
    assert!(
        matches!(
            result,
            Err(GatewayError::AllCandidatesExhausted {
                attempts: 0,
                retry_after: Some(wait),
            }) if wait > Duration::from_secs(5 * 3_600)
        ),
        "expected exhaustion with the park's retry hint, got {:?}",
        result.err()
    );
}

#[tokio::test(start_paused = true)]
async fn resetless_402_park_reports_context_length_when_its_only_leg_is_too_small() {
    let (executor, _, _, _server) = fixture_with_quota_402_park().await;
    let result = executor
        .execute(GatewayRequest {
            model: "parked-only".into(),
            ..sized_request(1001, None)
        })
        .await;
    assert!(
        matches!(
            result,
            Err(GatewayError::ContextLengthExceeded {
                limit: 1000,
                middle_out: false,
                ..
            })
        ),
        "expected strict context rejection, got {:?}",
        result.err()
    );
}

#[tokio::test]
async fn exhaustion_retry_hint_ignores_deployments_that_do_not_fit() {
    let (executor, _, _, _server) = fixture_with_context(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
        }],
        false,
        [None, Some(10), Some(10)],
    )
    .await;
    let Err(GatewayError::AllCandidatesExhausted {
        attempts: 1,
        retry_after,
    }) = executor.execute(sized_request(50, None)).await
    else {
        panic!("expected exhaustion")
    };
    assert!(retry_after.is_some_and(|wait| wait > Duration::from_secs(2)));
}

/// Response → outcome → park → recovery, one row per upstream answer.
///
/// | # | Upstream answer | Core outcome | Parked after the answer | Scope | Served next request | Served once the park ends |
/// |---|-----------------|--------------|-------------------------|-------|---------------------|---------------------------|
/// | 1 | Runcrate 529 `Server` | `Transient` | nothing | — | `dep0` | `dep0` |
/// | 2 | OrcaRouter 429 with window end `QuotaExhausted` | `QuotaExhausted` | `dep0`+`dep1`, until the reset | credential | `dep2` | `dep0` |
/// | 3 | OrcaRouter 429 without window end `RateLimited` | `Limited` | `dep0`+`dep1`, backoff | deployment | `dep2` | `dep0` |
/// | 4 | Google 503 `Server` | `Transient` | nothing | — | `dep0` | `dep0` |
/// | 5 | Google 40s `Timeout` | `Transient` | nothing | — | `dep0` | `dep0` |
/// | 6 | freemodel 200 `overloaded_error` → `RateLimited` | `Limited` | `dep0`+`dep1`, backoff | deployment | `dep2` | `dep0` |
///
/// `dep0` and `dep1` are one upstream route (same provider, credential, base
/// URL, model and quota), so they share one `DeploymentLimits`; whatever
/// parks one parks both, and `dep2` (another credential) serves meanwhile.
/// The scope column is what `cooldown_scope` reports for the route.
///
/// Rows 1, 4 and 5 are the control: an answer that parks nothing keeps the
/// same leg selected, so the table shows the fix is row 6's park and not an
/// accident of the fixture.
#[tokio::test]
async fn response_outcome_recovery_table() {
    let cooldown = |executor: &Executor, idx: usize| {
        let now = Instant::now();
        executor.bindings[idx]
            .limits
            .cooldown_until(now)
            .map(|end| end - now)
    };
    let served = |adapter: &Adapter| call_order(adapter).pop().unwrap();
    let elapse = |duration: Duration| async move {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    };
    let reset_in = |seconds: u64| SystemTime::now() + Duration::from_secs(seconds);
    let server = |status: u16| {
        vec![UpstreamError::Server {
            status: StatusCode::from_u16(status).unwrap(),
            body: Bytes::new(),
        }]
    };
    let limited = || vec![UpstreamError::RateLimited { retry_after: None }];
    let rows: [Vec<UpstreamError>; 6] = [
        server(529), // 1
        vec![UpstreamError::QuotaExhausted {
            reset_at: Some(reset_in(4)),
            body: Bytes::new(),
        }], // 2
        limited(),   // 3
        server(503), // 4
        vec![UpstreamError::Timeout], // 5
        limited(),   // 6
    ];
    // What each row parks: the longest cooldown on the dep0+dep1 route after
    // the first request, and the scope `cooldown_scope` reports for it.
    let parked: [Option<(Duration, &'static str)>; 6] = [
        None,
        Some((Duration::from_secs(4), "credential")),
        Some((Duration::from_secs(1), "deployment")),
        None,
        None,
        Some((Duration::from_secs(1), "deployment")),
    ];
    for (row, errors) in rows.into_iter().enumerate() {
        // `_server` must stay bound for the row's scope: dropping the fixture
        // aborts its loopback server and every leg then fails with `Connect`.
        let (executor, adapter, _, _server) = fixture(errors, false).await;
        let parked = parked[row];
        executor
            .execute(request())
            .await
            .unwrap_or_else(|err| panic!("row {} first request: {err:?}", row + 1));
        let after_first = match parked {
            Some((wait, scope)) => {
                for idx in [0, 1] {
                    let parked = cooldown(&executor, idx)
                        .unwrap_or_else(|| panic!("row {} parks dep{idx}", row + 1));
                    assert!(
                        parked <= wait && parked > Duration::ZERO,
                        "row {} parks dep{idx} for {parked:?}, at most {wait:?}",
                        row + 1
                    );
                    assert_eq!(
                        executor.bindings[idx].limits.cooldown_scope(Instant::now()),
                        Some(scope),
                        "row {} dep{idx} scope",
                        row + 1
                    );
                }
                assert!(
                    cooldown(&executor, 2).is_none(),
                    "row {} leaves dep2 alone",
                    row + 1
                );
                cooldown(&executor, 0).unwrap()
            }
            None => {
                for idx in [0, 1, 2] {
                    assert!(
                        executor.bindings[idx]
                            .limits
                            .cooldown_until(Instant::now())
                            .is_none(),
                        "row {} parks nothing (dep{idx})",
                        row + 1
                    );
                }
                Duration::ZERO
            }
        };
        // The next request: a parked route is skipped as a whole, so the
        // other credential's leg answers. An unparked dep0 is simply retried.
        executor
            .execute(request())
            .await
            .unwrap_or_else(|err| panic!("row {} next request: {err:?}", row + 1));
        assert_eq!(
            served(&adapter),
            if parked.is_some() { "dep2" } else { "dep0" },
            "row {} next request",
            row + 1
        );
        // Once the park ends the same leg is selected again, with no operator
        // and no config change.
        elapse(after_first + Duration::from_millis(100)).await;
        executor
            .execute(request())
            .await
            .unwrap_or_else(|err| panic!("row {} recovery request: {err:?}", row + 1));
        assert_eq!(served(&adapter), "dep0", "row {} recovery", row + 1);
    }
}

#[tokio::test]
async fn repeated_rate_limits_lengthen_cooldown_until_a_success() {
    let limited = || UpstreamError::RateLimited { retry_after: None };
    let (executor, adapter, _, _server) = fixture(vec![limited()], false).await;
    let cooldown = |executor: &Executor| {
        let now = Instant::now();
        executor.bindings[0]
            .limits
            .cooldown_until(now)
            .map_or(Duration::ZERO, |end| end - now)
    };
    let served = |adapter: &Adapter| adapter.calls.lock().unwrap().last().unwrap().0.clone();
    let elapse = |duration| async move {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    };

    executor.execute(request()).await.unwrap();
    assert_eq!(served(&adapter).as_ref(), "dep2");
    assert!(cooldown(&executor) <= Duration::from_secs(1));

    elapse(Duration::from_millis(1100)).await;
    adapter.errors.lock().unwrap().push_back(limited());
    executor.execute(request()).await.unwrap();
    assert_eq!(served(&adapter).as_ref(), "dep2");
    let second = cooldown(&executor);
    assert!(
        second > Duration::from_millis(1500) && second <= Duration::from_secs(2),
        "second consecutive 429 should double the cooldown, got {second:?}"
    );

    elapse(second + Duration::from_millis(100)).await;
    executor.execute(request()).await.unwrap();
    assert_eq!(served(&adapter).as_ref(), "dep0");
    adapter.errors.lock().unwrap().push_back(limited());
    executor.execute(request()).await.unwrap();
    assert!(
        cooldown(&executor) <= Duration::from_secs(1),
        "a success resets the backoff"
    );
}

#[tokio::test]
async fn rate_limit_cools_down_every_model_sharing_the_upstream_route() {
    // dep0 and dep1 share provider, credential, base_url and upstream model.
    let (executor, adapter, _, _server) = fixture_with_models(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
        }],
        false,
        [None; 3],
        &[("a", &[0, 2]), ("b", &[1, 2])],
        Default::default(),
    )
    .await;
    let first = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(first.deployment.as_ref(), "dep2");
    let second = executor
        .execute(GatewayRequest {
            model: "b".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(second.deployment.as_ref(), "dep2");
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep2", "dep2"]);
}

#[tokio::test]
async fn local_rpm_budget_is_shared_by_models_on_the_same_upstream_route() {
    let (executor, adapter, _, _server) = fixture_with_models(
        vec![],
        false,
        [None; 3],
        &[("a", &[0, 2]), ("b", &[1, 2])],
        llmux_types::QuotaSpec {
            rpm: Some(1),
            ..Default::default()
        },
    )
    .await;
    for model in ["a", "b"] {
        executor
            .execute(GatewayRequest {
                model: model.into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep2"]);
}

/// `fams[i]` binds dep i to the `[[shared_quotas]]` family of that name;
/// `creds[i]` sets its credential ("" is anonymous), `upstreams[i]` its
/// upstream model, and `dep2_base_url` moves dep2 to a second upstream.
async fn fixture_shared_group(
    models: &[(&str, &[u32])],
    groups: &[(&'static str, llmux_types::QuotaSpec)],
    fams: [Option<&'static str>; 3],
    creds: [&str; 3],
    upstreams: [&str; 3],
    quotas: [llmux_types::QuotaSpec; 3],
    dep2_base_url: Option<&str>,
) -> Fixture {
    fixture_shared_group_credit(
        models,
        groups,
        fams,
        creds,
        upstreams,
        quotas,
        [Billing::Billed; 3],
        HashMap::new(),
        dep2_base_url,
    )
    .await
}

/// `fixture_shared_group` plus credit pools keyed by shared-quota group.
#[allow(clippy::too_many_arguments)]
async fn fixture_shared_group_credit(
    models: &[(&str, &[u32])],
    groups: &[(&'static str, llmux_types::QuotaSpec)],
    fams: [Option<&'static str>; 3],
    creds: [&str; 3],
    upstreams: [&str; 3],
    quotas: [llmux_types::QuotaSpec; 3],
    billing: [Billing; 3],
    credit_pools: HashMap<Arc<str>, llmux_config::CreditPool>,
    dep2_base_url: Option<&str>,
) -> Fixture {
    let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
    let served_status = status.clone();
    let wire_calls = Arc::new(AtomicUsize::new(0));
    let received = wire_calls.clone();
    let server = llmux_testkit::TestServer::start(axum::Router::new().fallback(move || {
        received.fetch_add(1, Ordering::Relaxed);
        let status = StatusCode::from_u16(served_status.load(Ordering::Relaxed)).unwrap();
        async move { (status, [("request-id", "req_fixture_1")], "ok") }
    }))
    .await
    .unwrap();
    let adapter = Arc::new(Adapter {
        kind: ProviderKind("test".into()),
        errors: Mutex::new(VecDeque::new()),
        build_errors: Mutex::new(VecDeque::new()),
        observed: Mutex::new(None),
        status,
        stream_errors: Mutex::new(VecDeque::new()),
        complete_body: Mutex::new(None),
        stream_events: Mutex::new(VecDeque::new()),
        calls: Mutex::new(Vec::new()),
        cool_on_build: Mutex::new(None),
        cool_on_repair: Mutex::new(None),
        park_on_repair: Mutex::new(None),
        wire_calls,
        wire_model: Mutex::new(None),
        tracker: Mutex::new(None),
        echo_auth_error: AtomicBool::new(false),
        on_parse: Mutex::new(None),
        extra_sensitive_header: Mutex::new(None),
    });
    let credential = Arc::new(Credential {
        refreshes: AtomicUsize::new(0),
        fail: false,
        stale: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        held: AtomicBool::new(false),
        label: std::sync::OnceLock::new(),
    });
    let deployments = (0..3)
        .map(|i| {
            let base_url = if i == 2 {
                dep2_base_url.map_or_else(|| server.url(), str::to_string)
            } else {
                server.url()
            };
            Deployment {
                headers: Default::default(),
                fallback: false,
                idx: DeploymentIdx(i),
                id: format!("dep{i}").into(),
                provider: adapter.kind.clone(),
                credential: creds[i as usize].into(),
                base_url: base_url.parse().unwrap(),
                upstream_model: upstreams[i as usize].into(),
                strip_request_fields: Box::default(),
                priority: i as i32,
                quota: quotas[i as usize].clone(),
                shared_quota: fams[i as usize].map(Into::into),
                timeout: Duration::from_secs(1),
                max_context: None,
                nonstream_max_output_tokens: None,
                expires_at: None,
                priority_boost: None,
                priority_boost_until: None,
                free_until: None,
                free_until_source: None,
                billing: billing[i as usize],
                balance_consuming: false,
            }
        })
        .collect();
    let cfg = RuntimeConfig {
        free_catalogs: Box::new([]),
        discovered_legs: Box::new([]),
        model_allowed_keys: Default::default(),
        credential_disabled: Default::default(),
        server: llmux_config::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_keys: Box::new([]),
            key_policies: Box::new([]),
            deny: Box::new([]),
            request_timeout: Duration::from_secs(5),
            max_request_bytes: 32 * 1024 * 1024,
            request_body_memory_bytes: 1024 * 1024,
            request_body_spool_dir: std::path::PathBuf::from("/tmp/llmux-core-test-spool"),
            request_body_spool_budget_bytes: 512 * 1024 * 1024,
            shutdown_timeout: Duration::from_secs(60),
            drain_grace: Duration::from_secs(2),
            expose_routing_headers: true,
            dashboard_key: None,
            request_log: None,
            end_user_header: None,
            end_user_salt: None,
            end_user_from_body: false,
            remote_images: llmux_config::RemoteImages::Allow,
            max_image_bytes: None,
            leg_state_path: None,
            client_version_state_dir: None,
            ledger_recheck: Duration::from_secs(6 * 3600),
            leg_state_poll_interval: None,
            char_filters: Box::new([]),
        },
        routing: llmux_config::RoutingConfig {
            max_attempts: 4,
            fallback_on: Box::new([ErrorKind::RateLimited, ErrorKind::QuotaExhausted]),
        },
        cooldown: llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        api_keys: HashMap::new(),
        shared_quotas: groups
            .iter()
            .map(|(name, spec)| (Arc::from(*name), spec.clone()))
            .collect(),
        credit_pools,
        subscription_guards: HashMap::new(),
        credential_quotas: HashMap::new(),
        credential_meta: HashMap::new(),
        oauth: HashMap::new(),
        nous: HashMap::new(),
        dahl: HashMap::new(),
        autoclaw: HashMap::new(),
        acp_agents: HashMap::new(),
        catch_all: None,
        catch_all_exclude: Vec::new(),
        model_names: models
            .iter()
            .enumerate()
            .map(|(i, (name, _))| (Arc::from(*name), i))
            .collect(),
        models: models
            .iter()
            .map(|(name, deployments)| CanonicalModel {
                name: Arc::from(*name),
                capabilities: Capabilities::default(),
                context_overflow: ContextOverflow::default(),
                deployments: deployments.iter().copied().map(DeploymentIdx).collect(),
            })
            .collect(),
        deployments,
        model_upgrade_deployments: HashMap::new(),
        exact_first_upgrade_requests: Default::default(),
        exact_first_matching_deployments: Default::default(),
        budget_guards: Box::new([]),
        free_allowance_unknown: Box::new([]),
    };
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = HashMap::from([
        (
            Arc::from("first"),
            credential.clone() as Arc<dyn CredentialSource>,
        ),
        (
            Arc::from("second"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }),
        ),
    ]);
    (
        Executor::new(Arc::new(cfg), &registry, &credentials, None).unwrap(),
        adapter,
        credential,
        server,
    )
}

#[tokio::test]
async fn shared_quota_binds_legs_on_one_scope_to_one_window() {
    // dep0 (model a → upstream) and dep1 (model b → upstream-1) sit on the
    // same credential and both bind the "fam" shared quota: the family is one
    // account-wide window across different upstream models.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 2]), ("b", &[1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), Some("fam"), None],
        ["first", "first", "second"],
        ["upstream", "upstream-1", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for model in ["a", "b"] {
        executor
            .execute(GatewayRequest {
                model: model.into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep2"]);
}

/// Apinex shape (WO-SUPPLY-REPAIR, Revenue Analyst reading 2026-12-04): 23
/// free legs on one key (`apinex-key`) share one `[[shared_quotas]]`
/// family. gemini-3.1-pro's 402s (108 of 134) parked every other model on
/// the key. The reading attributed that to the shared family; this test
/// pins what the config actually does. A 402 is a credential-scope quota
/// refusal: it parks the leg and every peer on the same credential, and
/// does not touch a peer that merely shares the family.
#[tokio::test]
async fn a_quota_refusal_parks_the_credential_not_the_shared_quota_family() {
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0]), ("b", &[1]), ("c", &[2])],
        &[(
            "apinex-free",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        // dep0 and dep1 share only the family; dep0's 402 reaches dep1
        // only if a refusal parks the whole family.
        [Some("apinex-free"), Some("apinex-free"), None],
        ["first", "second", "second"],
        ["gemini-3.1-pro", "gpt-6-luna", "mimo"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::QuotaExhausted {
            reset_at: None,
            body: Bytes::new(),
        });
    let first = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await;
    assert!(
        matches!(first, Err(GatewayError::AllCandidatesExhausted { .. })),
        "{:?}",
        first.err()
    );
    // dep1: same family as the exhausted dep0, different credential. The
    // family window is not spent by a refusal, so the sibling is still
    // attempted. A family-wide park would change this to 0 calls.
    let second = executor
        .execute(GatewayRequest {
            model: "b".into(),
            ..request()
        })
        .await;
    assert!(second.is_ok(), "{:?}", second.as_ref().err());
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
    // dep2: no family, same credential as dep1 (never refused). It is
    // served, which shows the second call was not parked by key either.
    let third = executor
        .execute(GatewayRequest {
            model: "c".into(),
            ..request()
        })
        .await;
    assert!(third.is_ok(), "{:?}", third.as_ref().err());
}

#[tokio::test]
async fn shared_quota_scopes_anonymous_legs_by_provider_and_base_url() {
    // Anonymous legs carry no credential, so the family scope is provider +
    // base URL: dep1 mirrors dep0's scope and call 1 spends the fam rpm=1
    // window, while dep2 names the same group on a different base URL — a
    // different scope — and keeps its own window.
    let other = llmux_testkit::TestServer::start(
        axum::Router::new()
            .fallback(|| async { (StatusCode::OK, [("request-id", "req_fixture_2")], "ok") }),
    )
    .await
    .unwrap();
    let other_url = other.url();
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 2]), ("b", &[1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), Some("fam"), Some("fam")],
        ["", "", ""],
        ["upstream", "upstream-1", "upstream"],
        std::array::from_fn(|_| Default::default()),
        Some(&other_url),
    )
    .await;
    for model in ["a", "b"] {
        executor
            .execute(GatewayRequest {
                model: model.into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep2"]);
}

#[tokio::test]
async fn unbound_leg_shares_route_local_window_with_bound_sibling() {
    // dep0 (unbound) and dep1 (bound to fam) sit on the same route — same
    // provider, credential, base URL, upstream model, and local rpm=1.
    // The family binding must not split the route's local budget: dep0's
    // spend drains the window dep1 draws on, so call 2 exhausts.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(100),
                ..Default::default()
            },
        )],
        [None, Some("fam"), Some("fam")],
        ["first", "first", "first"],
        ["upstream", "upstream", "upstream-2"],
        [
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
            Default::default(),
        ],
        None,
    )
    .await;
    executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    let Err(GatewayError::AllCandidatesExhausted { .. }) = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
    else {
        panic!("expected exhaustion")
    };
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn bound_leg_shares_route_local_window_with_unbound_sibling() {
    // Mirror order: dep0 is bound, dep1 unbound. The shared local window
    // must hold in both processing directions.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(100),
                ..Default::default()
            },
        )],
        [Some("fam"), None, Some("fam")],
        ["first", "first", "first"],
        ["upstream", "upstream", "upstream-2"],
        [
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
            Default::default(),
        ],
        None,
    )
    .await;
    executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    let Err(GatewayError::AllCandidatesExhausted { .. }) = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
    else {
        panic!("expected exhaustion")
    };
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn bound_leg_still_spends_family_window_alongside_shared_local() {
    // dep0 (bound, fam rpm=1) shares its route-local window with unbound
    // dep1, but its calls must still charge the family: dep2 binds the same
    // fam on a different route and finds the allowance already spent.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1]), ("b", &[2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), None, Some("fam")],
        ["first", "first", "first"],
        ["upstream", "upstream", "upstream-2"],
        [
            llmux_types::QuotaSpec {
                rpm: Some(2),
                ..Default::default()
            },
            llmux_types::QuotaSpec {
                rpm: Some(2),
                ..Default::default()
            },
            Default::default(),
        ],
        None,
    )
    .await;
    for _ in 0..2 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let Err(GatewayError::AllCandidatesExhausted { .. }) = executor
        .execute(GatewayRequest {
            model: "b".into(),
            ..request()
        })
        .await
    else {
        panic!("expected exhaustion")
    };
    // Call 2 lands on unbound dep1 — dep0's fam window is already spent —
    // drawing only on the shared local window, never the family.
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn shared_quota_family_cap_rejects_oversized_request_on_empty_window() {
    // A family allowance is an account-wide ceiling like a credential cap:
    // a single request whose cost alone exceeds it must be refused even
    // when nothing has been spent. Soft deployment windows would admit one
    // oversized call to an idle scope and blow the allowance.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                tpm: Some(5),
                ..Default::default()
            },
        )],
        [Some("fam"), None, Some("fam")],
        ["first", "first", "second"],
        ["upstream", "upstream-1", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    let Err(GatewayError::AllCandidatesExhausted { .. }) = executor
        .execute(GatewayRequest {
            model: "a".into(),
            est_input_tokens: 10,
            ..request()
        })
        .await
    else {
        panic!("expected exhaustion")
    };
    assert!(adapter.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unbound_legs_on_the_same_credential_keep_independent_windows() {
    // dep0 alone binds the drained "fam" window; dep1 on the same credential
    // is not in the group, so a paid leg on a shared key is never throttled
    // by the family's allowance.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 2]), ("b", &[1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), None, None],
        ["first", "first", "second"],
        ["upstream", "upstream-1", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for model in ["a", "b"] {
        executor
            .execute(GatewayRequest {
                model: model.into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn bound_then_unbound_siblings_on_one_route_do_not_share_family_windows() {
    // dep0 and dep1 sit on the same upstream route except dep0 binds "fam":
    // processing dep0 first must not hand dep1 the family's drained window.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), None, None],
        ["first", "first", "second"],
        ["upstream", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for _ in 0..2 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn unbound_then_bound_siblings_on_one_route_keep_the_family_cap() {
    // Mirror order: dep0 unbound processes first, dep1 same route bound
    // "fam". dep1 must still count against the family window it shares with
    // dep2 — a detached limits object would let the cap double silently.
    let (executor, _, _, _server) = fixture_shared_group(
        &[("a", &[1]), ("b", &[2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(2),
                ..Default::default()
            },
        )],
        [None, Some("fam"), Some("fam")],
        ["first", "first", "first"],
        ["upstream", "upstream", "upstream-2"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for model in ["a", "b"] {
        executor
            .execute(GatewayRequest {
                model: model.into(),
                ..request()
            })
            .await
            .unwrap();
    }
    // dep1 and dep2 spend the fam rpm=2 window; a second request on model a
    // must find dep1 out of family allowance, not serve on dep0's free pass.
    assert!(matches!(
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
}

#[tokio::test]
async fn legs_bound_to_different_families_on_one_route_do_not_conflate() {
    // dep0 binds "fam-a", dep1 the same route bound "fam-b": dep1 draws on
    // fam-b's fresh window, never dep0's spent fam-a window.
    let spec = llmux_types::QuotaSpec {
        rpm: Some(1),
        ..Default::default()
    };
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[("fam-a", spec.clone()), ("fam-b", spec)],
        [Some("fam-a"), Some("fam-b"), None],
        ["first", "first", "second"],
        ["upstream", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for _ in 0..2 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn credentialed_leg_does_not_claim_the_anonymous_scope_window() {
    // dep0 credentialed, dep1/dep2 anonymous — all bound "fam" on one
    // base_url. The anonymous legs' per-IP scope must not merge into dep0's
    // credential scope when dep0 is processed first.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), Some("fam"), Some("fam")],
        ["first", "", ""],
        ["upstream", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for _ in 0..2 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn anonymous_leg_does_not_claim_the_credential_scope_window() {
    // Mirror order: anonymous dep0 first; credentialed dep1/dep2 on "first"
    // share the credential scope, never dep0's anonymous window.
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(1),
                ..Default::default()
            },
        )],
        [Some("fam"), Some("fam"), Some("fam")],
        ["", "first", "first"],
        ["upstream", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    for _ in 0..2 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

#[tokio::test]
async fn exhausted_rate_limit_headers_skip_the_deployment_until_reset() {
    for observed in [
        LimitObservation {
            remaining_requests: Some(0),
            reset_requests: Some(Duration::from_secs(3)),
            ..LimitObservation::default()
        },
        LimitObservation {
            remaining_tokens: Some(0),
            reset_tokens: Some(Duration::from_secs(3)),
            ..LimitObservation::default()
        },
    ] {
        let (executor, adapter, _, _server) = fixture(Vec::new(), false).await;
        *adapter.observed.lock().unwrap() = Some(observed);
        let first = executor.execute(request()).await.unwrap();
        assert_eq!(first.deployment.as_ref(), "dep0");
        let second = executor.execute(request()).await.unwrap();
        assert_eq!(
            second.deployment.as_ref(),
            "dep2",
            "a success reporting zero remaining requests or tokens must not be retried before reset"
        );
    }
}

#[tokio::test]
async fn remaining_rate_limit_headers_keep_the_deployment() {
    let (executor, adapter, _, _server) = fixture(Vec::new(), false).await;
    *adapter.observed.lock().unwrap() = Some(LimitObservation {
        remaining_requests: Some(1),
        reset_requests: Some(Duration::from_secs(3)),
        ..LimitObservation::default()
    });
    executor.execute(request()).await.unwrap();
    let second = executor.execute(request()).await.unwrap();
    assert_eq!(second.deployment.as_ref(), "dep0");
}

/// A provider that reported one request left is not sent a second one
/// before its stated reset: the gateway counts its own admissions against
/// the observed remaining budget and routes around the leg ahead of the 429,
/// naming the reason in the request log.
#[tokio::test]
async fn observed_remaining_budget_skips_the_leg_before_the_provider_429s() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    *adapter.observed.lock().unwrap() = Some(LimitObservation {
        remaining_requests: Some(1),
        reset_requests: Some(Duration::from_secs(60)),
        ..LimitObservation::default()
    });

    executor.execute(request()).await.unwrap();
    executor
        .execute(request())
        .await
        .expect("the one reported remaining request is still sent");
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the observed budget is spent until the provider's reset");
    assert!(matches!(
        &error,
        GatewayError::AllCandidatesExhausted { attempts: 0, .. }
    ));
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        2,
        "no upstream send once the observed budget is spent"
    );
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[2]["candidate_selection"]["skip_reasons"],
        serde_json::json!({"observed_quota": 1})
    );
    let retry_ms = lines[2]["candidate_selection"]["retry_after_ms"]
        .as_u64()
        .expect("the reset is a known wait");
    assert!(
        (55_000..=60_000).contains(&retry_ms),
        "retry is the provider's reported reset: {retry_ms}"
    );
}

fn observe_one_remaining(adapter: &Adapter) {
    *adapter.observed.lock().unwrap() = Some(LimitObservation {
        remaining_requests: Some(1),
        reset_requests: Some(Duration::from_secs(60)),
        ..LimitObservation::default()
    });
}

fn call_order(adapter: &Adapter) -> Vec<String> {
    adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect()
}

/// The provider's budget belongs to the upstream route, not to one config
/// variant of it: a sibling that differs only in its configured quota
/// binding must not keep sending after the route's reported budget is spent.
#[tokio::test]
async fn observed_budget_is_shared_by_siblings_on_one_upstream_route() {
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[(
            "fam",
            llmux_types::QuotaSpec {
                rpm: Some(100),
                ..Default::default()
            },
        )],
        [Some("fam"), None, None],
        ["first", "first", "second"],
        ["upstream", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    observe_one_remaining(&adapter);
    for _ in 0..3 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    assert_eq!(call_order(&adapter), ["dep0", "dep0", "dep2"]);
}

/// A leg whose one static header is `Authorization` when no credential is
/// named, and `OpenAI-Organization` under a named credential.
fn route_leg(idx: u32, credential: &str, header: &'static str, rpm: u32) -> Deployment {
    let name = if credential.is_empty() {
        http::header::AUTHORIZATION
    } else {
        http::HeaderName::from_static("openai-organization")
    };
    let mut headers = HeaderMap::new();
    headers.insert(name, http::HeaderValue::from_static(header));
    Deployment {
        headers,
        fallback: false,
        idx: DeploymentIdx(idx),
        id: format!("dep{idx}").into(),
        provider: ProviderKind("fake".into()),
        credential: credential.into(),
        base_url: "http://upstream.test/v1".parse().unwrap(),
        upstream_model: "upstream".into(),
        strip_request_fields: Box::default(),
        priority: 0,
        quota: llmux_types::QuotaSpec {
            rpm: Some(rpm),
            ..Default::default()
        },
        shared_quota: None,
        timeout: Duration::from_secs(1),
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

/// The config alone decides whether a free leg states an allowance; the
/// executor's predicate is this function. A leg bound to a credit pool
/// spends against the pool's budget, so a pool with a budget is a stated
/// allowance and a pool without one is not.
#[test]
fn a_credit_pool_with_a_budget_states_a_free_legs_allowance() {
    let mut leg = route_leg(0, "first", "org", 0);
    leg.billing = Billing::Free;
    leg.shared_quota = Some("coding".into());
    let config = |pools: HashMap<Arc<str>, llmux_config::CreditPool>| RuntimeConfig {
        free_catalogs: Box::new([]),
        discovered_legs: Box::new([]),
        model_allowed_keys: Default::default(),
        credential_disabled: Default::default(),
        server: llmux_config::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_keys: Box::new([]),
            key_policies: Box::new([]),
            deny: Box::new([]),
            request_timeout: Duration::from_secs(5),
            max_request_bytes: 32 * 1024 * 1024,
            request_body_memory_bytes: 1024 * 1024,
            request_body_spool_dir: std::path::PathBuf::from("/tmp/llmux-core-test-spool"),
            request_body_spool_budget_bytes: 512 * 1024 * 1024,
            shutdown_timeout: Duration::from_secs(60),
            drain_grace: Duration::from_secs(2),
            expose_routing_headers: true,
            dashboard_key: None,
            leg_state_poll_interval: None,
            char_filters: Box::new([]),
            request_log: None,
            end_user_header: None,
            end_user_salt: None,
            end_user_from_body: false,
            remote_images: llmux_config::RemoteImages::Allow,
            max_image_bytes: None,
            leg_state_path: None,
            client_version_state_dir: None,
            ledger_recheck: Duration::from_secs(6 * 3600),
        },
        routing: llmux_config::RoutingConfig {
            max_attempts: 4,
            fallback_on: Box::new([ErrorKind::RateLimited, ErrorKind::QuotaExhausted]),
        },
        cooldown: llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(5),
            quota_max: Duration::from_secs(10 * 86_400),
        },
        api_keys: HashMap::new(),
        shared_quotas: HashMap::new(),
        credit_pools: pools,
        subscription_guards: HashMap::new(),
        credential_quotas: HashMap::new(),
        credential_meta: HashMap::new(),
        oauth: HashMap::new(),
        nous: HashMap::new(),
        dahl: HashMap::new(),
        autoclaw: HashMap::new(),
        acp_agents: HashMap::new(),
        catch_all: None,
        catch_all_exclude: Vec::new(),
        model_names: HashMap::new(),
        models: Box::new([]),
        deployments: Box::new([]),
        model_upgrade_deployments: HashMap::new(),
        exact_first_upgrade_requests: Default::default(),
        exact_first_matching_deployments: Default::default(),
        budget_guards: Box::new([]),
        free_allowance_unknown: Box::new([]),
    };
    let future = SystemTime::UNIX_EPOCH + Duration::from_secs(4_077_264_000);
    let pool = |budget: Option<u64>| llmux_config::CreditPool {
        name: "coding".into(),
        budget_micros: budget,
        reserve_micros_per_request: 1000,
        reset_at: Some(future),
        valid_until: Some(future),
    };
    assert!(
        free_allowance_stated_for(
            &config(HashMap::from([("coding".into(), pool(Some(1_000)))])),
            &leg,
        ),
        "a pool with a budget is the leg's spend cap"
    );
    assert!(
        !free_allowance_stated_for(
            &config(HashMap::from([("coding".into(), pool(None))])),
            &leg
        ),
        "a pool without a budget blocks the request and states no allowance"
    );
    assert!(
        !free_allowance_stated_for(&config(HashMap::new()), &leg),
        "a group that names no pool and no shared quota states nothing"
    );
}

#[tokio::test]
async fn missing_or_stale_credit_cooling_before_admission_lends_no_retry_hint() {
    let future = SystemTime::now() + Duration::from_secs(3600);
    let past = SystemTime::now() - Duration::from_secs(1);
    let pool = |budget, reset_at, valid_until| llmux_config::CreditPool {
        name: "credit".into(),
        budget_micros: budget,
        reserve_micros_per_request: 1000,
        reset_at,
        valid_until,
    };
    let cases = vec![
        ("missing", pool(None, None, None)),
        ("stale", pool(Some(1_000_000), Some(past), Some(future))),
    ];
    for (case, pool) in cases {
        let (executor, adapter, _, _server) = fixture_shared_group_credit(
            &[("model", &[0])],
            &[],
            [Some("credit"), None, None],
            ["first", "second", "second"],
            ["upstream", "upstream", "upstream"],
            std::array::from_fn(|_| Default::default()),
            [Billing::Free, Billing::Billed, Billing::Billed],
            HashMap::from([(Arc::from("credit"), pool)]),
            None,
        )
        .await;
        executor.bindings[0]
            .limits
            .cool_down(Duration::from_secs(30));
        let error = executor
            .execute(request())
            .await
            .err()
            .expect("a cooling missing-or-stale credit leg is exhausted");
        let retry_after = match error {
            GatewayError::AllCandidatesExhausted { retry_after, .. } => retry_after,
            other => panic!("expected exhaustion, got {other:?}"),
        };
        assert!(
            retry_after.is_none(),
            "{case} credit cannot recover by itself, so its cooldown must not lend Retry-After: {retry_after:?}"
        );
        assert_eq!(
            adapter.wire_calls.load(Ordering::Relaxed),
            0,
            "{case}: the cooled leg never reaches the upstream"
        );
    }
}

/// Without a named credential, static headers are what pick the upstream
/// account: legs that authenticate as different accounts keep separate
/// observed budgets, while legs with the same headers share one. Even under
/// a named credential, static headers such as `OpenAI-Organization` can pick
/// a different budget, so differing headers keep budgets apart: splitting
/// too finely only costs one 429, sharing too broadly blocks another account.
#[test]
fn observed_budget_is_not_shared_across_static_auth_accounts() {
    let deps = [
        // Header-only differences: every other route field, quota included,
        // is identical, so nothing but the headers can keep budgets apart.
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
        route_leg(2, "", "Bearer account-one", 30),
        route_leg(3, "named", "org-one", 10),
        route_leg(4, "named", "org-two", 10),
        route_leg(5, "named", "org-one", 30),
    ];
    let (mut shared, mut caps, mut local, mut slots) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let quota_groups = super::SharedQuotaGroups {
        quotas: &HashMap::new(),
        credits: &HashMap::new(),
    };
    let limits: Vec<_> = deps
        .iter()
        .map(|dep| {
            Executor::shared_limits(
                &mut shared,
                &mut caps,
                &mut local,
                quota_groups,
                &HashMap::new(),
                &HashMap::new(),
                dep,
            )
        })
        .collect();
    let observed: Vec<_> = deps
        .iter()
        .map(|dep| Executor::observed_slot(&mut slots, dep))
        .collect();
    assert!(
        Arc::ptr_eq(&limits[3], &limits[4]),
        "an organization header under one named credential keeps shared cooldowns, strikes and concurrency"
    );
    let spent = LimitObservation {
        remaining_requests: Some(0),
        reset_requests: Some(Duration::from_secs(60)),
        ..LimitObservation::default()
    };
    observed[0].observe(spent, Duration::from_secs(86_400));
    let now = Instant::now();
    assert!(
        observed[1].window(now).is_none(),
        "another account's report must not spend this account's budget"
    );
    assert!(
        observed[2].window(now).is_some(),
        "the same account on a quota variant shares the route's budget"
    );
    observed[3].observe(spent, Duration::from_secs(86_400));
    assert!(
        observed[4].window(now).is_none(),
        "a different organization header under one credential keeps its budget"
    );
    assert!(
        observed[5].window(now).is_some(),
        "a named credential's quota variants with the same headers share one budget"
    );
}

/// Two accounts that authenticate only through different static
/// `Authorization` headers are different accounts: each spends its own
/// windows, so spending one does not block the other. The same account's
/// legs share, and a non-credential header (an organization) under one
/// named credential never splits the windows.
#[test]
fn spend_windows_are_not_shared_across_static_auth_accounts() {
    let deps = [
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
        route_leg(2, "", "Bearer account-one", 10),
        route_leg(3, "named", "org-one", 10),
        route_leg(4, "named", "org-two", 10),
    ];
    let limits = limits_of(&deps);
    let windows = |i: usize| {
        limits[i]
            .window_ptrs()
            .iter()
            .map(|window| Arc::as_ptr(window))
            .collect::<Vec<_>>()
    };
    assert!(
        windows(0).iter().all(|window| !windows(1).contains(window)) && !windows(1).is_empty(),
        "another static-auth account must not spend this account's windows"
    );
    assert!(
        windows(0) == windows(2),
        "the same static-auth account with the same quota shares one window set"
    );
    assert!(
        windows(3) == windows(4),
        "an organization header under one named credential keeps shared windows"
    );
}

fn limits_of(deps: &[Deployment]) -> Vec<Arc<DeploymentLimits>> {
    let (mut shared, mut caps, mut local) = (Vec::new(), Vec::new(), Vec::new());
    let quota_groups = super::SharedQuotaGroups {
        quotas: &HashMap::new(),
        credits: &HashMap::new(),
    };
    deps.iter()
        .map(|dep| {
            Executor::shared_limits(
                &mut shared,
                &mut caps,
                &mut local,
                quota_groups,
                &HashMap::new(),
                &HashMap::new(),
                dep,
            )
        })
        .collect()
}

/// A leg with two static credential headers, built in the given insertion
/// order: the config parser reads them out of a map, so the order in the
/// `HeaderMap` is whatever the map's iteration gave.
fn two_key_leg(idx: u32, api_key_first: bool) -> Deployment {
    let api_key = || {
        (
            http::header::HeaderName::from_static("api-key"),
            http::HeaderValue::from_static("key-one"),
        )
    };
    let authorization = || {
        (
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer account-one"),
        )
    };
    let (first, second) = if api_key_first {
        (api_key(), authorization())
    } else {
        (authorization(), api_key())
    };
    let mut headers = HeaderMap::new();
    headers.insert(first.0, first.1);
    headers.insert(second.0, second.1);
    let mut leg = route_leg(idx, "", "unused", 10);
    leg.headers = headers;
    leg
}

/// The account a leg authenticates as is the set of its credential
/// headers, not their order: two legs with the same headers in a different
/// order are one account and share one limit set.
#[test]
fn credential_header_order_does_not_split_an_account() {
    let deps = [
        two_key_leg(0, true),
        two_key_leg(1, false),
        two_key_leg(2, true),
    ];
    let limits = limits_of(&deps);
    assert!(
        Arc::ptr_eq(&limits[0], &limits[2]),
        "the same insertion order must share one limit set"
    );
    assert!(
        Arc::ptr_eq(&limits[0], &limits[1]),
        "the same credential headers in another order are the same account"
    );
}

/// A credential header may carry bytes outside visible ASCII (an opaque
/// key). The account key keeps them, so two legs with different such keys
/// are two accounts and never share a spend window.
#[test]
fn non_ascii_credential_values_still_split_accounts() {
    let mut one = route_leg(0, "", "unused", 10);
    let mut two = route_leg(1, "", "unused", 10);
    one.headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_bytes(b"Bearer \xc3\xa9-key-one").unwrap(),
    );
    two.headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_bytes(b"Bearer \xc3\xa9-key-two").unwrap(),
    );
    assert_ne!(
        request_log::account_key(&one.headers),
        request_log::account_key(&two.headers),
        "keys that differ outside ASCII are different accounts"
    );
    let limits = limits_of(&[one, two]);
    let windows = |i: usize| {
        limits[i]
            .window_ptrs()
            .iter()
            .map(|window| Arc::as_ptr(window))
            .collect::<Vec<_>>()
    };
    assert!(
        windows(0).iter().all(|window| !windows(1).contains(window)),
        "a non-ASCII key must not share another key's windows"
    );
}

/// Two legs that differ only in their static credential header share one
/// route: a cooldown, a strike or the concurrency cap on one is the
/// route's, so the other must not keep sending while the first is cooling.
#[test]
fn static_auth_variants_share_the_route_limits() {
    let deps = [
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
    ];
    let limits = limits_of(&deps);
    assert!(
        limits[0].shares_route_with(&limits[1]),
        "static-auth variants of one route must share cooldowns, strikes and concurrency"
    );
    // A cooldown set through one leg is the other leg's too.
    limits[0].cool_down(Duration::from_secs(30));
    assert!(
        limits[1]
            .cooldown_until(Instant::now())
            .is_some_and(|until| until > Instant::now() + Duration::from_secs(20)),
        "a cooldown on one static-auth leg must cool the other leg of the route"
    );
}

/// A quota cooldown (402, quota) is the account's fact, not the route's:
/// one account's legs stop, the other account's legs on the same route keep
/// serving.
#[test]
fn quota_cooldown_on_one_account_leaves_the_other_account_leg_serving() {
    let deps = [
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
    ];
    let limits = limits_of(&deps);
    limits[0].cool_down_credential(Duration::from_secs(30));
    assert!(
        limits[0]
            .quota_cooldown_until(Instant::now())
            .is_some_and(|until| until > Instant::now() + Duration::from_secs(20)),
        "the account that hit the quota is cooled down"
    );
    assert!(
        limits[1].quota_cooldown_until(Instant::now()).is_none(),
        "another account's leg on the same route must not be cooled by a quota cooldown"
    );
    assert!(
        limits[1].cooldown_until(Instant::now()).is_none(),
        "another account's leg on the same route must keep serving"
    );
}

/// Not provisioned is the account's fact too: one key the provider does not
/// provision must not park the other key's legs on the same route.
#[test]
fn not_provisioned_on_one_account_leaves_the_other_account_leg_serving() {
    let deps = [
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
    ];
    let limits = limits_of(&deps);
    limits[0].mark_not_provisioned();
    assert!(limits[0].not_provisioned());
    assert!(
        !limits[1].not_provisioned(),
        "another account's leg on the same route must stay provisioned"
    );
}

/// The deployment's own cooldown (5xx, connection failure) is the route's:
/// every leg of the route stops, whatever account it authenticates as.
#[test]
fn deployment_cooldown_stops_every_leg_of_the_route() {
    let deps = [
        route_leg(0, "", "Bearer account-one", 10),
        route_leg(1, "", "Bearer account-two", 10),
    ];
    let limits = limits_of(&deps);
    limits[0].cool_down(Duration::from_secs(30));
    let soon = Instant::now() + Duration::from_secs(20);
    assert!(
        limits[0]
            .cooldown_until(Instant::now())
            .is_some_and(|until| until > soon),
        "the leg that hit the failure is cooled down"
    );
    assert!(
        limits[1]
            .cooldown_until(Instant::now())
            .is_some_and(|until| until > soon),
        "every leg of the route stops on a deployment cooldown"
    );
}

/// The binding's admission paths — first sends and repaired resends — both
/// draw on the route's observed budget.
#[tokio::test]
async fn binding_send_and_repair_share_the_observed_budget() {
    let (executor, _adapter, _, _server) = fixture(Vec::new(), false).await;
    let binding = &executor.bindings[0];
    binding.observed.observe(
        LimitObservation {
            remaining_requests: Some(2),
            reset_requests: Some(Duration::from_secs(60)),
            ..LimitObservation::default()
        },
        Duration::from_secs(86_400),
    );
    let first = binding.admit(0).expect("first send");
    assert!(binding.admit_repair(0, false), "repair resend");
    drop(first);
    assert_eq!(
        binding.admit(0).err(),
        Some(limits::AdmissionDenial::ObservedQuota)
    );
    let now = Instant::now();
    assert!(binding.available_at(now, 0, false) > now + Duration::from_secs(50));
}

/// An explicit quota-exhaustion reset is recorded as an error-sourced empty
/// window next to the credential cooldown; an unhinted backoff is only an
/// estimate and records none.
#[tokio::test(start_paused = true)]
async fn quota_error_reset_records_an_empty_window() {
    let (default, max, quota_max) = (
        Duration::from_secs(1),
        Duration::from_secs(5),
        Duration::from_secs(86_400),
    );
    let limits = DeploymentLimits::new(Default::default());
    let observed = ObservedSlot::default();
    let now = Instant::now();
    cool_credential(
        &limits,
        &observed,
        &[],
        Some(SystemTime::now() + Duration::from_secs(3_600)),
        default,
        max,
        quota_max,
    );
    let window = observed.window(now).expect("error window");
    assert_eq!(
        (window.remaining(), window.source),
        (0, WindowSource::QuotaError)
    );
    assert_eq!(Some(window.reset_at), limits.cooldown_until(now));

    let limits = DeploymentLimits::new(Default::default());
    let observed = ObservedSlot::default();
    cool_credential(&limits, &observed, &[], None, default, max, quota_max);
    assert!(observed.window(now).is_none());
}

/// A catch-all leg forwards whatever model the client named, and each
/// upstream model can have its own budget: one model's reported budget must
/// not block the others on the same leg.
#[tokio::test]
async fn catch_all_legs_do_not_share_one_observed_budget_across_models() {
    let (executor, adapter, _, _server) = fixture_shared_group(
        &[("a", &[0, 2])],
        &[],
        [None, None, None],
        ["first", "first", "second"],
        ["*", "upstream", "upstream"],
        std::array::from_fn(|_| Default::default()),
        None,
    )
    .await;
    observe_one_remaining(&adapter);
    for _ in 0..3 {
        executor
            .execute(GatewayRequest {
                model: "a".into(),
                ..request()
            })
            .await
            .unwrap();
    }
    assert_eq!(call_order(&adapter), ["dep0", "dep0", "dep0"]);
}

#[tokio::test]
async fn rate_limit_headers_on_error_responses_do_not_cool_down() {
    let (executor, adapter, _, _server) = fixture(Vec::new(), false).await;
    adapter.status.store(400, Ordering::Relaxed);
    *adapter.observed.lock().unwrap() = Some(LimitObservation {
        remaining_requests: Some(0),
        reset_requests: Some(Duration::from_secs(3)),
        ..LimitObservation::default()
    });
    executor.execute(request()).await.unwrap();
    assert!(executor.bindings[0]
        .limits
        .cooldown_until(Instant::now())
        .is_none());
}

#[tokio::test]
async fn limit_error_after_stream_start_cools_down_the_deployment() {
    for error in [
        UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
        },
        UpstreamError::QuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_secs(3)),
            body: Bytes::new(),
        },
    ] {
        let (executor, adapter, _, _server) = fixture(Vec::new(), false).await;
        adapter.stream_errors.lock().unwrap().push_back(error);
        let streaming = || GatewayRequest {
            stream: true,
            ..request()
        };
        let routed = executor.execute(streaming()).await.unwrap();
        assert_eq!(routed.deployment.as_ref(), "dep0");
        let GatewayResponse::Stream(events) = routed.response else {
            panic!("expected stream")
        };
        let events: Vec<_> = events.collect().await;
        assert!(matches!(events.as_slice(), [Ok(_), Err(_)]));

        let next = executor.execute(streaming()).await.unwrap();
        assert_eq!(
            next.deployment.as_ref(),
            "dep2",
            "the deployment whose stream ended in a limit error must cool down"
        );
    }
}

#[tokio::test]
async fn committed_stream_quota_cools_shared_credential_without_replay() {
    for (error, expected) in [
        (
            UpstreamError::QuotaExhausted {
                reset_at: None,
                body: Bytes::new(),
            },
            "dep2",
        ),
        (
            UpstreamError::QuotaExhausted {
                reset_at: Some(SystemTime::now() + Duration::from_secs(30)),
                body: Bytes::new(),
            },
            "dep2",
        ),
        (
            UpstreamError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
            },
            "dep1",
        ),
    ] {
        let kind = error.kind();
        let (executor, adapter, _, _server) = fixture_full(
            Vec::new(),
            false,
            [None; 3],
            &[("a", &[0, 2]), ("b", &[1, 2])],
            Default::default(),
            Default::default(),
            true,
            None,
            [None; 3],
            [None; 3],
        )
        .await;
        adapter.stream_errors.lock().unwrap().push_back(error);
        let routed = executor
            .execute(GatewayRequest {
                model: "a".into(),
                stream: true,
                ..request()
            })
            .await
            .unwrap();
        assert_eq!(routed.deployment.as_ref(), "dep0");
        let GatewayResponse::Stream(events) = routed.response else {
            panic!("expected stream")
        };
        let events: Vec<_> = events.collect().await;
        assert!(matches!(events.as_slice(), [Ok(_), Err(err)] if err.kind() == kind));
        assert_eq!(adapter.calls.lock().unwrap().len(), 1, "no stream replay");

        let next = executor
            .execute(GatewayRequest {
                model: "b".into(),
                ..request()
            })
            .await
            .unwrap();
        assert_eq!(next.deployment.as_ref(), expected, "{kind:?}");
        assert_eq!(adapter.calls.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn committed_stream_deployment_quota_cools_only_that_deployment_without_replay() {
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("a", &[0, 2]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    adapter
        .stream_errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::DeploymentQuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_secs(30)),
            body: bytes::Bytes::new(),
        });
    let routed = executor
        .execute(GatewayRequest {
            model: "a".into(),
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(matches!(
        events.as_slice(),
        [Ok(_), Err(UpstreamError::DeploymentQuotaExhausted { .. })],
    ));
    assert_eq!(
        adapter.wire_calls.load(Ordering::Relaxed),
        1,
        "the committed stream reached the client as a terminal error without replay"
    );

    let now = Instant::now();
    assert_eq!(
        executor.bindings[0].limits.cooldown_scope(now),
        Some("deployment")
    );
    assert_eq!(executor.bindings[0].limits.quota_cooldown_until(now), None);
    assert!(executor.bindings[1].limits.cooldown_until(now).is_none());

    let next = executor
        .execute(GatewayRequest {
            model: "b".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        next.deployment.as_ref(),
        "dep1",
        "the same credential's sibling deployment stays eligible"
    );
    assert_eq!(adapter.wire_calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn deployment_supply_quota_parks_every_alias_of_one_unit() {
    let (mut executor, adapter, _, _server) =
        fixture_supply_aliases(["upstream", "upstream", "other"]).await;
    // The reset window is opened only after the fixture is ready, and the
    // clock is paused, so only the explicit advance below can consume it:
    // processing time cannot expire the park before the assertions run.
    let reset = SystemTime::now() + Duration::from_millis(250);
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::DeploymentQuotaExhausted {
            reset_at: Some(reset),
            body: Bytes::new(),
        });

    let first = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(first.deployment.as_ref(), "dep2");
    let served = supply_calls(&adapter);
    assert_eq!(
        served,
        ["dep0", "dep2"],
        "the second alias of the refusing unit is skipped, not retried"
    );

    executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    let during = supply_calls(&adapter);
    assert_eq!(
        during,
        ["dep0", "dep2", "dep2"],
        "neither alias of the parked unit is retried while the supply park is active"
    );

    // The admin snapshot must report the alias as parked: it is skipped solely
    // by the shared supply-unit deadline, not by a cooldown of its own row.
    for binding in &mut executor.bindings {
        binding.stats = Some(Default::default());
    }
    let stats = serde_json::to_value(executor.deployment_stats()).unwrap();
    let cooldown = |id: &str| {
        stats
            .as_array()
            .unwrap()
            .iter()
            .find(|dep| dep["id"] == id)
            .unwrap()["cooldown_ms"]
            .clone()
    };
    assert!(
        cooldown("dep0").is_number(),
        "the refusing row reports its park"
    );
    assert!(
        cooldown("dep1").is_number(),
        "the shared alias reports the same supply park"
    );
    assert!(cooldown("dep2").is_null(), "a sibling unit stays available");

    tokio::time::advance(Duration::from_millis(350)).await;
    let recovered = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        recovered.deployment.as_ref(),
        "dep0",
        "the unit becomes eligible again after its park expires"
    );
}

#[tokio::test]
async fn deployment_supply_park_is_only_for_deployment_quota_refusals() {
    let (executor, adapter, _, _server) =
        fixture_supply_aliases(["upstream", "upstream", "other"]).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::RateLimited { retry_after: None });

    let routed = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(
        supply_calls(&adapter),
        ["dep0", "dep1"],
        "a rate limit cools only the deployed leg; the alias keeps serving"
    );
}

#[tokio::test]
async fn deployment_supply_park_keeps_catch_all_rows_route_local() {
    let (executor, adapter, _, _server) = fixture_supply_aliases(["*", "*", "other"]).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::DeploymentQuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_secs(30)),
            body: Bytes::new(),
        });

    let routed = executor
        .execute(GatewayRequest {
            model: "a".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(
        supply_calls(&adapter),
        ["dep0", "dep1"],
        "a `*` row names no unit of its own, so its refusal leaves the alias eligible"
    );
}

/// dep0 and dep1 resolve to one supply unit (provider, credential, static
/// headers, base URL and upstream model) but bind different local quotas;
/// dep2 is a separate unit that keeps serving.
async fn fixture_supply_aliases(upstreams: [&str; 3]) -> Fixture {
    fixture_shared_group(
        &[("a", &[0, 1, 2])],
        &[],
        [None; 3],
        ["first", "first", "second"],
        upstreams,
        [
            Default::default(),
            llmux_types::QuotaSpec {
                rpm: Some(5),
                ..Default::default()
            },
            Default::default(),
        ],
        None,
    )
    .await
}

fn supply_calls(adapter: &Adapter) -> Vec<String> {
    adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect()
}

#[tokio::test]
async fn committed_stream_not_provisioned_parks_the_leg_without_replay() {
    // The plan-missing error can arrive after the response commits: it must
    // reach the client unreplayed, park only that leg, and leave the sibling
    // on the same credential eligible.
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("a", &[0, 2]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    adapter
        .stream_errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN,
        });
    let routed = executor
        .execute(GatewayRequest {
            model: "a".into(),
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(matches!(
        events.as_slice(),
        [
            Ok(_),
            Err(UpstreamError::NotProvisioned {
                detail: llmux_types::not_provisioned::PLAN
            })
        ]
    ));
    assert_eq!(adapter.calls.lock().unwrap().len(), 1, "no stream replay");
    assert!(executor.bindings[0].limits.not_provisioned());

    let next = executor
        .execute(GatewayRequest {
            model: "b".into(),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        next.deployment.as_ref(),
        "dep1",
        "the parked leg is skipped; the sibling stays eligible"
    );
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

/// Wait, bounded, for the leg state file to hold a parked `balance_402`
/// row for `id` (the writer runs off the request's thread).
async fn wait_for_park_row(path: &std::path::Path, id: &str) -> llmux_types::LegRow {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(file) = llmux_types::LegStateFile::load(path) {
            if let Some(row) = file.leg(id) {
                return row.clone();
            }
            if let Some(auth) = file.auth(id) {
                let mut row = llmux_types::LegRow::parked(
                    id,
                    ParkReason::Auth,
                    auth.parked_until,
                    auth.observed_at,
                );
                row.credential = auth.credential.clone();
                row.upstream_model = auth.upstream_model.clone();
                return row;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no row for {id} after 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait, bounded, until no `[[auth]]` rows remain in the leg state file.
async fn wait_for_auth_rows_gone(path: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let gone = !path.exists()
            || llmux_types::LegStateFile::load(path)
                .map(|file| file.auth.is_empty())
                .unwrap_or(false);
        if gone {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "auth rows remained after 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_cancelled_stream_still_records_the_spent_balance_park() {
    // The stream's poll records the park through `spawn_blocking` and
    // returns at once. Dropping the stream (the client went away, the
    // request was cancelled) must not take the write with it: the row is
    // a fact about the leg that outlives the request.
    let (mut executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("a", &[0, 2]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter
        .stream_errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::new(),
        });
    let routed = executor
        .execute(GatewayRequest {
            model: "a".into(),
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    // First event, then the error that records the park; drop the stream
    // right after, without polling it to the end.
    {
        let mut events = std::pin::pin!(events);
        assert!(matches!(events.next().await, Some(Ok(_))));
        assert!(matches!(
            events.next().await,
            Some(Err(UpstreamError::BalanceSpent { .. }))
        ));
    }
    drop(executor);
    let row = wait_for_park_row(&path, "dep0").await;
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.reason, Some(ParkReason::Balance402));
    assert_eq!(row.upstream_model.as_deref(), Some("upstream"));
}

/// A deployment may name any model (`upstream_model = "*"` on a catch-all
/// deployment); the adapter resolves what is really sent. The park row is
/// evidence of what this account was billed for, so it records the model
/// of the attempt, not the configured one. Both writer sites: the routing
/// error path (complete answers) and the committed stream's poll.
#[tokio::test]
async fn a_spent_balance_park_row_records_the_model_sent_upstream() {
    for stream in [false, true] {
        let (mut executor, adapter, _, _server) = fixture_full(
            Vec::new(),
            false,
            [None; 3],
            &[("a", &[0, 2]), ("b", &[1, 2])],
            Default::default(),
            Default::default(),
            true,
            None,
            [None; 3],
            [None; 3],
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        executor.set_leg_state_path(path.clone());
        // The fixture's deployments are configured with `upstream`; the
        // adapter sends something else, as a wildcard deployment would.
        *adapter.wire_model.lock().unwrap() = Some("sent-model".into());
        if stream {
            adapter
                .stream_errors
                .lock()
                .unwrap()
                .push_back(UpstreamError::BalanceSpent {
                    subscription_only: false,
                    body: Bytes::new(),
                });
        } else {
            adapter
                .errors
                .lock()
                .unwrap()
                .push_back(UpstreamError::BalanceSpent {
                    subscription_only: false,
                    body: Bytes::new(),
                });
        }
        let routed = executor
            .execute(GatewayRequest {
                model: "a".into(),
                stream,
                ..request()
            })
            .await
            .unwrap();
        if stream {
            let GatewayResponse::Stream(events) = routed.response else {
                panic!("expected stream")
            };
            let mut events = std::pin::pin!(events);
            assert!(matches!(events.next().await, Some(Ok(_))));
            assert!(matches!(
                events.next().await,
                Some(Err(UpstreamError::BalanceSpent { .. }))
            ));
        }
        drop(executor);
        let row = wait_for_park_row(&path, "dep0").await;
        assert_eq!(
            row.upstream_model.as_deref(),
            Some("sent-model"),
            "stream={stream}: the row records the model of the attempt"
        );
    }
}

#[tokio::test]
async fn repeated_limit_errors_after_stream_start_back_off() {
    let (executor, adapter, _, _server) = fixture(Vec::new(), false).await;
    let streaming = || GatewayRequest {
        stream: true,
        ..request()
    };
    let mut cooldowns = Vec::new();
    for _ in 0..2 {
        adapter
            .stream_errors
            .lock()
            .unwrap()
            .push_back(UpstreamError::RateLimited { retry_after: None });
        let routed = executor.execute(streaming()).await.unwrap();
        assert_eq!(routed.deployment.as_ref(), "dep0");
        let GatewayResponse::Stream(events) = routed.response else {
            panic!("expected stream")
        };
        let _: Vec<_> = events.collect().await;
        let now = Instant::now();
        let until = executor.bindings[0].limits.cooldown_until(now).unwrap();
        cooldowns.push(until - now);
        elapse(until - now + Duration::from_millis(50)).await;
    }
    assert!(
        cooldowns[1] > Duration::from_millis(1500),
        "a stream that started then hit a limit is not a success: {cooldowns:?}"
    );
}

#[tokio::test]
async fn conversion_rejection_distinguishes_rate_limited_compatible_deployments() {
    for cooldown in [false, true] {
        let (executor, adapter, _, _server) = fixture_with_models(
            Vec::new(),
            false,
            [None; 3],
            &[("model", &[0, 2])],
            llmux_types::QuotaSpec {
                rpm: (!cooldown).then_some(1),
                ..Default::default()
            },
        )
        .await;
        let result = executor.execute(request()).await.unwrap();
        assert_eq!(result.deployment.as_ref(), "dep0");
        if cooldown {
            executor.bindings[0]
                .limits
                .cool_down(Duration::from_secs(30));
        }
        let messages = |body| GatewayRequest {
            format: InboundFormat::AnthropicMessages,
            body: Bytes::from_static(body),
            ..request()
        };
        assert!(matches!(
            executor.execute(messages(b"document")).await,
            Err(GatewayError::InvalidRequest)
        ));
        assert_eq!(adapter.calls.lock().unwrap().len(), 1);
        assert!(matches!(
            executor.execute(messages(b"image")).await,
            Err(GatewayError::AllCandidatesExhausted { attempts: 0, retry_after })
                if retry_after.is_some_and(|wait| !wait.is_zero())
        ));
    }
}

#[tokio::test]
async fn token_quota_skips_a_deployment_without_calling_it() {
    let (executor, adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        llmux_types::QuotaSpec {
            tpm: Some(100),
            ..Default::default()
        },
    )
    .await;
    let sized = || GatewayRequest {
        est_input_tokens: 60,
        ..request()
    };
    executor.execute(sized()).await.unwrap();
    executor.execute(sized()).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        served,
        ["dep0", "dep2"],
        "60 + 60 tokens exceed tpm = 100 on dep0"
    );
}

#[tokio::test]
async fn after_a_cooldown_other_requests_fall_back_while_a_probe_is_open() {
    let (executor, adapter, _, _server) = fixture(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_millis(50)),
        }],
        false,
    )
    .await;
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep2"
    );
    elapse(Duration::from_millis(100)).await;
    let streaming = GatewayRequest {
        stream: true,
        ..request()
    };
    let probe = executor.execute(streaming).await.unwrap();
    assert_eq!(probe.deployment.as_ref(), "dep0");
    let held_back = executor.execute(request()).await.unwrap();
    assert_eq!(
        held_back.deployment.as_ref(),
        "dep2",
        "dep0 has a probe open"
    );
    drop(probe);
    assert_eq!(adapter.calls.lock().unwrap().len(), 4);
}

/// A credential window is a hard ceiling: a request whose estimate exceeds
/// the remaining budget is skipped even when the window is empty. dep2 is
/// routed first but its credential `tpd` is smaller than the request, so it
/// falls through to dep0, whose credential has no quota.
#[tokio::test]
async fn oversized_request_skips_deployment_on_a_full_or_empty_credential_window() {
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[2, 0])],
        Default::default(),
        llmux_types::QuotaSpec {
            tpd: Some(100),
            ..Default::default()
        },
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let oversized = || GatewayRequest {
        est_input_tokens: 150,
        ..request()
    };
    executor.execute(oversized()).await.unwrap();
    executor.execute(oversized()).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        served,
        ["dep0", "dep0"],
        "dep2's credential tpd = 100 is a hard ceiling: 150 never reaches it"
    );
}

#[tokio::test]
async fn credential_quota_limits_the_credentials_deployments() {
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[2])],
        Default::default(),
        llmux_types::QuotaSpec {
            rpm: Some(1),
            ..Default::default()
        },
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.execute(request()).await.unwrap();
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn exhausted_quota_cools_every_deployment_on_the_credential() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::QuotaExhausted {
            reset_at: None,
            body: Bytes::new(),
        }],
        false,
        [None; 3],
        &[("a", &[0]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let to = |model: &str| GatewayRequest {
        model: model.into(),
        ..request()
    };
    assert!(executor.execute(to("a")).await.is_err());
    executor.execute(to("b")).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        served,
        ["dep0", "dep2"],
        "dep1 shares dep0's exhausted credential"
    );
}

#[tokio::test]
async fn deployment_quota_exhaustion_cools_only_the_refusing_deployment() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::DeploymentQuotaExhausted {
            reset_at: None,
            body: bytes::Bytes::new(),
        }],
        false,
        [None; 3],
        &[("a", &[0]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let to = |model: &str| GatewayRequest {
        model: model.into(),
        ..request()
    };
    assert!(executor.execute(to("a")).await.is_err());
    executor.execute(to("b")).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        served,
        ["dep0", "dep1"],
        "deployment quota must not cool dep0's credential peer"
    );
    let now = Instant::now();
    assert_eq!(
        executor.bindings[0].limits.cooldown_scope(now),
        Some("deployment")
    );
    assert!(executor.bindings[1].limits.cooldown_until(now).is_none());
}

#[tokio::test]
async fn credential_peers_cool_only_until_the_quota_resets() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::QuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_millis(50)),
            body: Bytes::new(),
        }],
        false,
        [None; 3],
        &[("a", &[0]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    *adapter.observed.lock().unwrap() = Some(LimitObservation {
        remaining_requests: Some(0),
        reset_requests: Some(Duration::from_secs(10)),
        ..LimitObservation::default()
    });
    let to = |model: &str| GatewayRequest {
        model: model.into(),
        ..request()
    };
    assert!(executor.execute(to("a")).await.is_err());
    elapse(Duration::from_millis(100)).await;
    executor.execute(to("b")).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(
        served,
        ["dep0", "dep1"],
        "dep0's own route limit is not the key's"
    );
}

#[tokio::test]
async fn an_explicit_quota_reset_outlasts_the_backoff_cap() {
    // fixture cooldown: default 1s, max 5s, quota_max 10d. A provider reset
    // three days out is authoritative and must not clamp to `max`.
    // split_routes gives dep1 its own upstream model so the credential peer
    // path (not the shared-limits alias) carries the cooldown.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::QuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_secs(3 * 86_400)),
            body: Bytes::new(),
        }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    // dep0's credential quota is exhausted; dep1 shares the credential so dep2 serves.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    let now = Instant::now();
    for idx in [0, 1] {
        let until = executor.bindings[idx]
            .limits
            .cooldown_until(now)
            .expect("the credential's deployments cool together");
        assert!(
            until.duration_since(now) > Duration::from_secs(86_400),
            "an authoritative reset is honored beyond the backoff cap"
        );
        assert_eq!(
            executor.bindings[idx].limits.cooldown_scope(now),
            Some("credential"),
            "the cooldown reports the credential's shared reset"
        );
    }
    assert!(executor.bindings[2].limits.cooldown_until(now).is_none());
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_quota_reset_beyond_the_quota_cap_is_clamped_there() {
    let (executor, _, _, _server) = fixture_full(
        vec![UpstreamError::QuotaExhausted {
            reset_at: Some(SystemTime::now() + Duration::from_secs(40 * 86_400)),
            body: Bytes::new(),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    assert!(executor.execute(request()).await.is_err());
    let now = Instant::now();
    let until = executor.bindings[0].limits.cooldown_until(now).unwrap();
    let wait = until.duration_since(now);
    assert!(
        wait > Duration::from_secs(9 * 86_400) && wait <= Duration::from_secs(10 * 86_400),
        "a reset beyond the quota cap clamps there, not at the backoff cap: {wait:?}"
    );
}

#[tokio::test]
async fn a_rate_limit_never_cools_credential_peers() {
    // split_routes gives dep1 its own upstream model: dep0 and dep1 draw on
    // the same credential but not the same rate-limit bucket.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
        }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    let now = Instant::now();
    // The failing deployment cools — capped at the backoff cap, not the hint.
    let until = executor.bindings[0].limits.cooldown_until(now).unwrap();
    assert!(until.duration_since(now) <= Duration::from_secs(5));
    assert_eq!(
        executor.bindings[0].limits.cooldown_scope(now),
        Some("deployment")
    );
    // A rate limit is the deployment's own: the credential's other legs stay ready.
    assert!(executor.bindings[1].limits.cooldown_until(now).is_none());
    assert!(executor.bindings[2].limits.cooldown_until(now).is_none());
    // And dep1 serves the next request without waiting.
    executor.execute(request()).await.unwrap();
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(served, ["dep0", "dep1", "dep1"]);
}

/// An owned subscription's 429 parks the whole account for the provider's
/// `Retry-After`, honored up to `quota_max` as the provider-quota spec
/// promises, not cut short at the backoff cap `max`. The check counts the
/// upstream calls themselves: with `max` = 60s and `Retry-After` = 120s, a
/// sibling model on the same credential must not reach the provider at 90s
/// and must at 130s. A test that only read the cooldown timer would pass
/// while the retry still went out early.
#[tokio::test(start_paused = true)]
async fn an_owned_subscription_retry_after_outlasts_the_backoff_cap() {
    let (executor, adapter, _, _server) = fixture_full_billing_cooldown(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(120)),
        }],
        false,
        [None; 3],
        // dep0 and dep1 share credential "first" under separate upstream
        // models; dep2 draws on credential "second".
        &[("a", &[0, 2]), ("b", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
        [
            Billing::OwnedSubscription,
            Billing::OwnedSubscription,
            Billing::Billed,
        ],
        [None; 3],
        llmux_config::CooldownConfig {
            default: Duration::from_secs(1),
            max: Duration::from_secs(60),
            quota_max: Duration::from_secs(10 * 86_400),
        },
    )
    .await;
    let calls = |adapter: &Adapter| -> Vec<String> {
        adapter
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(dep, _)| dep.to_string())
            .collect()
    };
    let model = |name: &str| GatewayRequest {
        model: name.into(),
        ..request()
    };

    executor.execute(model("a")).await.unwrap();
    assert_eq!(calls(&adapter), ["dep0", "dep2"], "the 429 fails over");

    tokio::time::advance(Duration::from_secs(90)).await;
    executor.execute(model("b")).await.unwrap();
    assert_eq!(
        calls(&adapter),
        ["dep0", "dep2", "dep2"],
        "at 90s the account is still parked for its 120s Retry-After: the sibling model must not reach the provider"
    );

    tokio::time::advance(Duration::from_secs(40)).await;
    executor.execute(model("b")).await.unwrap();
    assert_eq!(
        calls(&adapter),
        ["dep0", "dep2", "dep2", "dep1"],
        "at 130s the Retry-After has passed and the sibling model reaches the provider"
    );
}

#[tokio::test]
async fn a_not_provisioned_deployment_is_skipped_until_reload() {
    // split_routes gives dep1 its own upstream model: a missing allowance on
    // dep0 parks only dep0, even though both draw on credential "first".
    let (mut executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN,
        }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    // dep0's plan does not cover it; the same credential's dep1 still serves.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert!(executor.bindings[0].limits.not_provisioned());
    assert!(!executor.bindings[1].limits.not_provisioned());
    // The next request skips dep0 without spending an attempt on it.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 1);
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(served, ["dep0", "dep1", "dep1"]);
    // Stats record the distinct class, not a transient 429.
    for binding in executor.bindings.iter_mut() {
        binding.stats = Some(Arc::default());
    }
    executor.execute(request()).await.unwrap();
    let stats = serde_json::to_value(executor.deployment_stats()).unwrap();
    let dep0 = stats
        .as_array()
        .unwrap()
        .iter()
        .find(|dep| dep["id"] == "dep0")
        .unwrap();
    assert_eq!(dep0["not_provisioned"], true);
    assert_eq!(dep0["skip_reasons"]["not_provisioned"], 1);
}

#[tokio::test]
async fn an_all_not_provisioned_model_exhausts_immediately() {
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN,
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::NotProvisioned {
            detail: llmux_types::not_provisioned::PLAN
        }))
    ));
    // Later requests short-circuit: no attempt, no retry hint.
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted {
            attempts: 0,
            retry_after: None
        })
    ));
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn request_log_records_each_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(1)),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    // The exhausted request reached dep0 before its cooldown; the next one
    // cannot even start an attempt.
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    tokio::time::advance(Duration::from_secs(2)).await;
    executor.execute(request()).await.unwrap();
    // A middle-out context rejection is a preliminary probe the server retries;
    // it must not produce a record.
    let probe = GatewayRequest {
        est_input_tokens: 10_000,
        context_overflow: Some(ContextOverflow::MiddleOut),
        ..request()
    };
    assert!(matches!(
        executor.execute(probe).await,
        Err(GatewayError::ContextLengthExceeded {
            middle_out: true,
            ..
        })
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["outcome"], "error");
    assert_eq!(lines[0]["error_kind"], "all_candidates_exhausted");
    assert_eq!(lines[0]["deployment"], "dep0");
    assert_eq!(lines[0]["provider"], "test");
    assert_eq!(lines[0]["attempts"], 1);
    assert_eq!(lines[1]["outcome"], "error");
    assert_eq!(lines[1]["attempts"], 0);
    assert!(lines[1].get("deployment").is_none());
    assert_eq!(lines[2]["outcome"], "routed");
    assert_eq!(lines[2]["model"], "model");
    assert_eq!(lines[2]["deployment"], "dep0");
    assert_eq!(lines[2]["attempts"], 1);
    assert!(lines[2]["latency_ms"].is_number());
    assert!(lines[2]["ts_ms"].is_number());
    // Client key, image inputs and the provider request id are recorded on
    // every record that reached an upstream.
    for line in &lines {
        assert_eq!(line["client_key"], "key_testfp");
        assert_eq!(line["image_count"], 2);
    }
    assert_eq!(lines[0]["upstream_request_id"], "req_fixture_1");
    assert!(lines[1].get("upstream_request_id").is_none());
    assert_eq!(lines[2]["upstream_request_id"], "req_fixture_1");
}

#[tokio::test]
async fn request_log_preserves_upstream_error_kind_when_auth_fatal_is_masked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    let error = executor
        .execute(request())
        .await
        .err()
        .expect("auth rejection must fail the request");
    assert!(
        matches!(
            &error,
            GatewayError::AllCandidatesExhausted { attempts: 1, .. }
        ),
        "{error:?}"
    );
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["error_kind"], "all_candidates_exhausted");
    assert_eq!(lines[0]["last_upstream_error_kind"], "auth");
}

#[tokio::test]
async fn request_log_explains_zero_attempt_free_only_billed_skip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    let error = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .err()
        .expect("a free-only request must not use the billed leg");
    assert!(matches!(
        &error,
        GatewayError::AllCandidatesExhausted { attempts: 0, .. }
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0]["candidate_selection"],
        serde_json::json!({
            "total": 1,
            "considered": 1,
            "max_attempts": 4,
            "free_only": true,
            "skip_reasons": {"free_only_billed": 1},
        })
    );
}

/// K: a leg marked free whose provider meter draws a prepaid balance is
/// money, not an allowance. A free-only key must not reach it, and the
/// request log must name why (J) instead of filing the refusal as an
/// unclassified model.
#[tokio::test]
async fn balance_gate_a_free_only_request_never_uses_a_leg_that_spends_a_balance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (mut executor, adapter, _credential, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].balance_consuming = true;
    }

    let error = executor
        .execute(GatewayRequest {
            free_only: true,
            ..request()
        })
        .await
        .err()
        .expect("a free-only request must not spend a prepaid balance");
    assert!(
        matches!(
            &error,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "{error:?}"
    );
    let calls = adapter.calls.lock().unwrap().clone();
    assert!(calls.is_empty(), "no leg was called: {calls:?}");
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0]["candidate_selection"],
        serde_json::json!({
            "total": 3,
            "considered": 3,
            "max_attempts": 4,
            "free_only": true,
            "skip_reasons": {"free_only_billed": 2, "free_only_balance_consuming": 1},
        })
    );
}

/// K's boundary: `Included` capacity is already paid for as a flat rate,
/// so it stays free supply for a free-only key.
#[tokio::test]
async fn balance_gate_an_included_leg_still_serves_a_free_only_request() {
    let (executor, adapter, _credential, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Included; 3],
        [None; 3],
    )
    .await;

    let response = executor
        .execute(GatewayRequest {
            free_only: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

/// K's boundary: a request that is not free-only may still use a leg that
/// draws a prepaid balance, exactly as before.
#[tokio::test]
async fn balance_gate_an_ordinary_request_still_uses_a_leg_that_spends_a_balance() {
    let (mut executor, adapter, _credential, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].balance_consuming = true;
    }

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

/// J: a refusal before routing carries a reason per candidate, and a name
/// the config does not know carries none, so statistics can tell a
/// structural free-only refusal from an unknown model.
#[tokio::test]
async fn balance_gate_a_free_only_refusal_records_why_each_leg_was_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (mut executor, _adapter, _credential, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].balance_consuming = true;
        // A catch-all lets `resolve_model` answer for a name `model_names`
        // does not hold, but the server's pre-routing check never admits
        // such a name. The refusal record for it must stay without
        // candidates instead of borrowing the catch-all's supply.
        cfg.catch_all = Some(0);
    }

    executor.record_refusal(
        &GatewayRequest {
            free_only: true,
            ..request()
        },
        &GatewayError::UnknownModel,
    );
    executor.record_refusal(
        &GatewayRequest {
            model: "unconfigured-model".into(),
            free_only: true,
            ..request()
        },
        &GatewayError::UnknownModel,
    );
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["error_kind"], "unknown_model");
    assert_eq!(
        lines[0]["candidate_selection"],
        serde_json::json!({
            "total": 3,
            "considered": 0,
            "max_attempts": 4,
            "free_only": true,
            "skip_reasons": {"free_only_billed": 2, "free_only_balance_consuming": 1},
        })
    );
    assert!(
        lines[1].get("candidate_selection").is_none(),
        "a name the config does not know has no selection: {}",
        lines[1]
    );
}

/// A fixed token window on a free leg is a hard ceiling even when a billed
/// sibling shares the same upstream route: whichever binding is built first
/// must not decide whether the free leg may be overspent.
#[tokio::test]
async fn a_free_leg_keeps_its_token_ceiling_when_a_billed_sibling_shares_the_route() {
    // dep0 and dep1 serve one upstream route under one fixed token
    // quota of 1,000. The free leg's window is a ceiling; the billed
    // leg's is soft. Whichever binding comes first must not decide the
    // other's admission.
    let quota = llmux_types::QuotaSpec {
        fixed: vec![llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Tokens,
            max: 1_000,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        }],
        ..Default::default()
    };
    let build = |billing: [Billing; 3]| {
        let quota = quota.clone();
        async move {
            fixture_full_billing(
                Vec::new(),
                false,
                [None; 3],
                &[("model", &[0, 1])],
                quota,
                Default::default(),
                false,
                None,
                [None; 3],
                [None; 3],
                billing,
                [None; 3],
            )
            .await
        }
    };
    // Free first: the free leg is the only candidate for a free-only
    // request, and its ceiling refuses an oversized request before any
    // upstream call.
    let (executor, adapter, _, _server) =
        build([Billing::Free, Billing::Billed, Billing::Billed]).await;
    let error = executor
        .execute(GatewayRequest {
            free_only: true,
            max_output_tokens: Some(2_000),
            ..request()
        })
        .await
        .err()
        .expect("an oversized request is refused on the free ceiling");
    assert!(
        matches!(
            error,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "{error:?}"
    );
    assert!(adapter.calls.lock().unwrap().is_empty());
    drop(executor);

    // Billed first: the same free leg, now the second binding.
    let (executor, adapter, _, _server) =
        build([Billing::Billed, Billing::Free, Billing::Billed]).await;
    let error = executor
        .execute(GatewayRequest {
            free_only: true,
            max_output_tokens: Some(2_000),
            ..request()
        })
        .await
        .err()
        .expect("an oversized request is refused on the free ceiling");
    assert!(
        matches!(
            error,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "the billed sibling must not soften the free ceiling: {error:?}"
    );
    assert!(
        adapter.calls.lock().unwrap().is_empty(),
        "no oversized request reaches the free upstream"
    );
}

#[tokio::test]
async fn a_free_only_request_too_long_for_the_stated_free_leg_uses_the_wider_unknown_one() {
    // dep0 is free with an 8K context and a stated token allowance; dep1
    // is free with a 128K context and no allowance stated. The unknown
    // allowance lowers dep1's rank but does not hide it, so a 16K prompt
    // fails over to dep1 instead of stopping at dep0's context limit.
    let quota = llmux_types::QuotaSpec {
        fixed: vec![llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Tokens,
            max: 1_000_000,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        }],
        ..Default::default()
    };
    // Both free legs state an allowance through the shared quota at
    // build time; the 128K one loses it afterwards while its windows stay
    // built.
    let (mut executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [Some(8_000), Some(128_000), None],
        &[("model", &[0, 1])],
        quota,
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    Arc::get_mut(&mut executor.cfg)
        .expect("the test holds the only reference to the config")
        .deployments[1]
        .quota = Default::default();
    let oversized = GatewayRequest {
        free_only: true,
        est_input_tokens: 16_000,
        ..request()
    };
    assert!(
        executor.free_allowance_known(DeploymentIdx(0), SystemTime::now()),
        "dep0 states an allowance"
    );
    assert!(
        !executor.free_allowance_known(DeploymentIdx(1), SystemTime::now()),
        "dep1 states none"
    );
    let response = executor
        .execute(oversized)
        .await
        .expect("the wider unknown-allowance free leg serves");
    assert_eq!(response.deployment.as_ref(), "dep1");
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep1"], "dep0 cannot fit the request");
}

#[tokio::test]
async fn a_route_cooldown_reaches_the_sibling_binding_with_other_billing() {
    // dep0 (billed) and dep1 (free) share one upstream route. A 429 on the
    // route must cool the route for both bindings: the second must not
    // keep sending to a rate-limited upstream.
    let (executor, adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::RateLimited { retry_after: None }],
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    let first = executor
        .execute(request())
        .await
        .err()
        .expect("the route is rate limited");
    assert!(
        matches!(first, GatewayError::AllCandidatesExhausted { .. }),
        "{first:?}"
    );
    let served = adapter.calls.lock().unwrap().len();
    assert_eq!(served, 1, "one 429 cools the route for both bindings");
}

#[tokio::test]
async fn siblings_with_other_billing_draw_on_one_route_window() {
    // dep0 (billed) and dep1 (free) share one upstream route with a
    // two-request window. The window is the route's: after two requests
    // neither binding may take a third, whichever binding they went to.
    let quota = llmux_types::QuotaSpec {
        rpm: Some(2),
        ..Default::default()
    };
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        quota,
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    for _ in 0..2 {
        executor.execute(request()).await.unwrap();
    }
    let third = executor
        .execute(request())
        .await
        .err()
        .expect("the route's window is spent");
    assert!(
        matches!(
            third,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "{third:?}"
    );
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn free_only_uses_a_free_leg_without_a_stated_allowance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;

    let response = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .expect("a free leg with no stated allowance still serves free-only traffic");
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
    drop(executor);
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0]["candidate_selection"]["skip_reasons"]
            .get("free_allowance_unknown")
            .is_none(),
        "an unknown allowance is a lower rank, not a skip: {}",
        lines[0]
    );

    // With a token cap the same free leg is advertised and serves the request.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        },
        Default::default(),
        false,
        Some(path),
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    let response = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .expect("a capped free leg serves free-only traffic");
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

/// An allowance the config cannot state lowers the free leg below every
/// free leg with a stated allowance; it does not hide it. The unknown leg
/// has the better configured priority here, so priority alone would try it
/// first. The stated leg is still first, and when it times out the unknown
/// leg is the same-request failover instead of being skipped.
#[tokio::test]
async fn an_unknown_allowance_free_leg_is_failover_after_stated_free_legs() {
    let (mut executor, adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::Timeout],
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    let executor = {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
        // dep1 states no allowance and has the better priority. The stated
        // allowance on dep0 must still outrank it for free-only traffic.
        cfg.deployments[0].priority = 1;
        cfg.deployments[1].priority = 0;
        rebuild(
            executor,
            adapter.clone(),
            HashMap::from([
                (Arc::from("first"), credential()),
                (Arc::from("second"), credential()),
            ]),
            None,
        )
    };

    let response = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .expect("the unknown-allowance free leg is the failover");
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(response.attempts, 2);
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

/// The request log masks an upstream error body with the credential the
/// request was sent with, not with whatever the credential source answers
/// when the summary is written. A token that expired or was rotated between
/// the send and the response must not let the sent token through in plain
/// text.
#[tokio::test]
async fn an_error_summary_masks_the_token_the_request_was_sent_with() {
    for swap in ["rotated", "expired"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        let (executor, adapter, credential, _server) = fixture_full_billing(
            Vec::new(),
            false,
            [None; 3],
            &[("model", &[0])],
            Default::default(),
            Default::default(),
            false,
            Some(path.clone()),
            [None; 3],
            [None; 3],
            [Billing::Billed, Billing::Billed, Billing::Billed],
            [None; 3],
        )
        .await;
        adapter.echo_auth_error.store(true, Ordering::Relaxed);
        // The sent token is `live-SENT-KEY-0` (the label plus the refresh
        // count), and the answer is parsed only after the swap below.
        let _ = credential.label.set("live-SENT-KEY-");
        assert_eq!(credential.refreshes.load(Ordering::Relaxed), 0);
        let swapped = credential.clone();
        *adapter.on_parse.lock().unwrap() = Some(Box::new(move || match swap {
            "rotated" => {
                swapped.refreshes.store(7, Ordering::Relaxed);
            }
            _ => swapped.dead.store(true, Ordering::Relaxed),
        }));
        let error = executor
            .execute(request())
            .await
            .err()
            .expect("an echoed-key 400 fails the request");
        assert!(
            matches!(
                error,
                GatewayError::Client(UpstreamError::BadRequest { .. })
            ),
            "{swap}: {error:?}"
        );
        // The writer thread drains on drop; the record is on disk after it.
        drop(executor);
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let summary = lines[0]["legs"][0]["error_summary"]
            .as_object()
            .expect("the failed leg carries an error summary");
        let logged = serde_json::to_string(summary).unwrap();
        let sent = adapter.calls.lock().unwrap()[0].1.to_string();
        assert_eq!(
            sent, "live-SENT-KEY-0",
            "the request was sent with this token"
        );
        assert!(
            !logged.contains(&sent),
            "{swap}: the sent token must be masked in {logged}"
        );
        assert!(
            logged.contains("Incorrect API key: <masked>"),
            "{swap}: {logged}"
        );
        assert!(logged.contains("<masked>"), "{swap}: {logged}");
    }
}

/// A deployment may authenticate through a static `Authorization` header on
/// an `auth = "none"` credential. That header is what was sent, so an error
/// body echoing its key must be masked like a bearer token would be, at both
/// places a leg's summary is built: the recorded leg and the repair path.
/// A secret that reaches the wire only because the adapter added it (a
/// header the deployment's config does not list) is masked like a
/// configured one: the per-request secrets and the leg's summary are taken
/// from what the built request carried, not from `dep.headers`.
#[tokio::test]
async fn a_secret_header_added_by_the_adapter_is_masked_from_the_refusal_and_the_log() {
    let key = "live-ADAPTER-ADDED-KEY-51";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full_billing(
        vec![UpstreamError::ProviderRejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: Bytes::from(format!(r#"{{"error":{{"message":"bad key {key}"}}}}"#)),
        }],
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    adapter
        .extra_sensitive_header
        .lock()
        .unwrap()
        .replace((http::header::HeaderName::from_static("x-api-key"), key));
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the refusal ends the request");
    let GatewayError::Client(UpstreamError::ProviderRejected { body, .. }) = &error else {
        panic!("the refusal ends the request: {error:?}")
    };
    assert!(
        !String::from_utf8_lossy(body).contains(key),
        "the refusal carries the adapter-added key: {body:?}"
    );
    let log = std::fs::read_to_string(&path).unwrap();
    assert!(
        !log.contains(key),
        "the request log carries the adapter-added key"
    );
}

#[tokio::test]
async fn an_error_summary_masks_the_key_sent_in_a_deployment_header() {
    let key = "live-HEADER-KEY-77";
    for repair in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        let (mut executor, adapter, _, _server) = fixture_full_billing(
            Vec::new(),
            false,
            [Some(1024); 3],
            &[("model", &[0])],
            Default::default(),
            Default::default(),
            false,
            Some(path.clone()),
            [None; 3],
            [None; 3],
            [Billing::Billed, Billing::Billed, Billing::Billed],
            [None; 3],
        )
        .await;
        // dep0 authenticates by header only: no named credential and the
        // key in `headers`, the combination the config loader allows for
        // `auth = "none"`.
        {
            let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
            cfg.deployments[0].credential = "".into();
            // The config loader marks every deployment header value
            // sensitive (`validate_deployment_header`); the built request
            // carries that flag, which is what redaction reads.
            let mut value = http::HeaderValue::from_str(&format!("Bearer {key}")).unwrap();
            value.set_sensitive(true);
            let mut headers = HeaderMap::new();
            headers.insert(http::header::AUTHORIZATION, value);
            cfg.deployments[0].headers = headers;
        }
        // The executor is rebuilt the way the fixture builds it, with the
        // edited config. dep1 and dep2 keep their named credentials; dep0
        // now has none.
        let executor = rebuild(
            executor,
            adapter.clone(),
            HashMap::from([
                (Arc::from("first"), credential()),
                (Arc::from("second"), credential()),
            ]),
            Some(&path),
        );
        adapter.echo_auth_error.store(true, Ordering::Relaxed);
        if repair {
            // The rejected send is repaired and resent (the resend fails the
            // same way), so the rejected leg's summary is built on the
            // repair path. Repairing without cooling dep0 itself.
            *adapter.cool_on_repair.lock().unwrap() = Some(Arc::new(DeploymentLimits::new(
                llmux_types::QuotaSpec::default(),
            )));
        }
        let error = executor
            .execute(request())
            .await
            .err()
            .expect("an echoed-key 400 fails the request");
        assert!(
            matches!(
                error,
                GatewayError::Client(UpstreamError::BadRequest { .. })
            ),
            "repair={repair}: {error:?}"
        );
        let wire = adapter.wire_calls.load(Ordering::Relaxed);
        drop(executor);
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let legs = lines[0]["legs"]
            .as_array()
            .expect("the failed request is logged");
        assert_eq!(legs.len(), if repair { 2 } else { 1 }, "repair={repair}");
        let logged = legs
            .iter()
            .map(|leg| serde_json::to_string(&leg["error_summary"]).unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(wire, if repair { 2 } else { 1 }, "repair={repair}");
        assert!(
            !logged.contains(key),
            "repair={repair}: the header key must be masked in {logged}"
        );
        assert!(
            logged.contains("Incorrect API key: <masked>"),
            "repair={repair}: {logged}"
        );
    }
}

/// A free leg's fixed token window is a ceiling: a free-only request that
/// needs more tokens than the leg's whole free allowance is refused before
/// any upstream call, even when the window is empty.
#[tokio::test]
async fn a_free_only_request_larger_than_the_free_leg_token_cap_never_reaches_upstream() {
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        },
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    let error = executor
        .execute(GatewayRequest {
            est_input_tokens: 2_000,
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .err()
        .expect("a request twice the free allowance is refused");
    assert!(
        matches!(
            &error,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "{error:?}"
    );
    assert_eq!(
        adapter.wire_calls.load(Ordering::Relaxed),
        0,
        "an oversized free request is refused before the upstream is called"
    );
    assert!(
        adapter.calls.lock().unwrap().is_empty(),
        "and before a request is even built on the free credential"
    );
}

fn credential() -> Arc<dyn CredentialSource> {
    Arc::new(Credential {
        refreshes: AtomicUsize::new(0),
        fail: false,
        stale: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        held: AtomicBool::new(false),
        label: std::sync::OnceLock::new(),
    })
}

/// Rebuilds the fixture's executor over an edited config: `Executor::new`
/// recomputes bindings (shared windows, limits) from the config it is given.
fn rebuild(
    executor: Executor,
    adapter: Arc<Adapter>,
    credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>>,
    log: Option<&std::path::Path>,
) -> Executor {
    let log = log.map(|path| crate::RequestLog::open(path).unwrap());
    let mut registry = ProviderRegistry::default();
    registry.register(adapter);
    let cfg = executor.cfg.clone();
    Executor::new(cfg, &registry, &credentials, log).unwrap()
}

/// Two bindings of one route (same credential, URL, upstream model and
/// quota) share one set of route-local windows. When one binding is billed
/// and the other free, the shared token windows must be the free binding's
/// hard ceiling: a free-only request larger than the whole allowance is
/// refused before any upstream call, even though the billed binding, built
/// first, would have admitted it on an idle soft window.
#[tokio::test]
async fn a_shared_route_window_is_hard_when_a_free_binding_uses_it() {
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        },
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        // dep0 (billed) is built first and owns the shared windows; dep1
        // is the free binding on the same route.
        [Billing::Billed, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    assert!(
        std::ptr::eq(
            executor.bindings[0].limits.as_ref(),
            executor.bindings[1].limits.as_ref()
        ),
        "the two bindings share one route-local window set"
    );
    let error = executor
        .execute(GatewayRequest {
            est_input_tokens: 2_000,
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .err()
        .expect("a request twice the free allowance is refused");
    assert!(
        matches!(
            &error,
            GatewayError::AllCandidatesExhausted { attempts: 0, .. }
        ),
        "{error:?}"
    );
    assert_eq!(
        adapter.wire_calls.load(Ordering::Relaxed),
        0,
        "an oversized free request is refused before the upstream is called"
    );
}

/// A free leg whose allowance is not stated still counts for the request's
/// context limit: it is lower in rank than a stated free leg, not hidden.
/// Here the stated leg is too narrow and the wider unknown-allowance leg is
/// the one that can serve, so the request reaches it instead of failing as
/// `ContextLengthExceeded` at the narrower leg.
#[tokio::test]
async fn a_free_leg_without_an_allowance_can_widen_the_context_limit() {
    let (mut executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        // dep0: free, 1,000 tokens. dep1: free, 10,000 tokens.
        [Some(1_000), Some(10_000), None],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    // dep0 states its allowance (a fixed token cap on its own quota); dep1
    // states none. The two legs share a credential, so the rebuilt executor
    // keeps the fixture's sources.
    let executor = {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
        rebuild(
            executor,
            adapter.clone(),
            HashMap::from([
                (Arc::from("first"), credential()),
                (Arc::from("second"), credential()),
            ]),
            None,
        )
    };
    for context_overflow in [None, Some(ContextOverflow::MiddleOut)] {
        let response = executor
            .execute(GatewayRequest {
                context_overflow,
                free_only: true,
                owned_subscription: false,
                ..sized_request(2_000, None)
            })
            .await
            .expect("the wider unknown-allowance free leg fits and serves");
        assert_eq!(response.deployment.as_ref(), "dep1");
    }
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

/// A free-only request fails over to an idle free sibling whose allowance
/// is unstated when the stated free leg's fixed allowance is spent. The
/// sibling is lower in rank, not ineligible, so the request is served
/// instead of waiting for the spent leg's reset.
#[tokio::test]
async fn a_free_leg_without_an_allowance_serves_when_the_stated_leg_is_spent() {
    let (mut executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        // dep0: free, states a fixed token cap. dep1: free, states none.
        [None, None, None],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Free, Billing::Billed],
        [None; 3],
    )
    .await;
    let executor = {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
        rebuild(
            executor,
            adapter.clone(),
            HashMap::from([
                (Arc::from("first"), credential()),
                (Arc::from("second"), credential()),
            ]),
            None,
        )
    };
    // Spend the stated leg's whole allowance with one request.
    executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..sized_request(1_000, None)
        })
        .await
        .expect("the capped free leg serves the first request");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);

    let response = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..sized_request(1, None)
        })
        .await
        .expect("the unknown-allowance sibling serves the follow-up");
    assert_eq!(response.deployment.as_ref(), "dep1");
    let calls: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(calls, ["dep0", "dep1"]);
}

/// A free-only request's `billed_allow` exception reaches the billed leg
/// although the key is free-only: allowance unknowns matter only to free
/// offers, and a billed leg makes no free offer.
#[tokio::test]
async fn a_billed_allow_exception_reaches_the_billed_leg_of_a_free_only_request() {
    let (executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    let response = executor
        .execute_attributed_with_billing(
            GatewayRequest {
                free_only: true,
                owned_subscription: false,
                ..request()
            },
            None,
            true,
        )
        .await
        .expect("a billed_allow exception reaches the billed leg");
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(adapter.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn request_log_names_the_admission_window_that_zeroed_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        llmux_types::QuotaSpec {
            rpm: Some(1),
            ..Default::default()
        },
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    executor.execute(request()).await.unwrap();
    let error = executor
        .execute(request())
        .await
        .err()
        .expect("the spent rpm window must reject the next request");
    assert!(matches!(
        &error,
        GatewayError::AllCandidatesExhausted { attempts: 0, .. }
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    let selection = &lines[1]["candidate_selection"];
    assert_eq!(selection["total"], 1);
    assert_eq!(selection["considered"], 1);
    assert_eq!(
        selection["skip_reasons"],
        serde_json::json!({"rpm_limited": 1})
    );
    assert!(selection["retry_after_ms"].is_number());
}

#[tokio::test]
async fn request_log_records_complete_response_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    *adapter.complete_body.lock().unwrap() = Some(Bytes::from_static(
        br#"{"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18,"prompt_tokens_details":{"cached_tokens":5}}}"#,
    ));

    executor.execute(request()).await.unwrap();
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["usage"]["input_tokens"], 11);
    assert_eq!(record["usage"]["output_tokens"], 7);
    assert_eq!(record["usage"]["cached_input_tokens"], 5);
}

#[tokio::test]
async fn request_log_records_stream_usage_after_completion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.stream_events.lock().unwrap().extend([
        SseEvent {
            event: None,
            data: r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
        },
        SseEvent {
            event: None,
            data: r#"{"choices":[],"usage":{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"output_tokens":6}}"#.into(),
        },
    ]);

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(events.iter().all(Result::is_ok));
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    // Anthropic-shaped `input_tokens` excludes its cache counters; the
    // record's `input_tokens` is total input, so 10 + 4 + 3.
    assert_eq!(record["usage"]["input_tokens"], 17);
    assert_eq!(record["usage"]["output_tokens"], 6);
    assert_eq!(record["usage"]["cached_input_tokens"], 4);
    assert_eq!(record["usage"]["cache_creation_input_tokens"], 3);
    // The deferred stream record keeps the candidate-selection accounting
    // that an immediate record carries.
    assert_eq!(
        record["candidate_selection"],
        serde_json::json!({
            "total": 1,
            "considered": 1,
            "max_attempts": 4,
            "free_only": false,
        })
    );
}

/// The request log records the usage a stream reported even when the
/// stream ends without a completion marker: the log describes what was
/// observed. Only the spend settlement waits for completion (pinned by
/// `a_stream_cut_short_of_its_completion_keeps_the_spend_reservation`).
#[tokio::test]
async fn request_log_records_the_usage_of_a_stream_cut_short_of_its_completion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    // Anthropic opens with a usage block; the stream then ends before any
    // `message_delta` states completion.
    adapter.stream_events.lock().unwrap().push_back(SseEvent {
        event: Some("message_start".into()),
        data:
            r#"{"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":0}}}"#
                .into(),
    });

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(events.iter().all(Result::is_ok));
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["usage"]["input_tokens"], 3);
    assert_eq!(record["usage"]["output_tokens"], 0);
}

#[tokio::test]
async fn request_log_records_nested_responses_stream_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.stream_events.lock().unwrap().extend([SseEvent {
        event: Some("response.completed".into()),
        data: r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":13,"output_tokens":5,"input_tokens_details":{"cached_tokens":7}}}}"#.into(),
    }]);

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(events.iter().all(Result::is_ok));
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["usage"]["input_tokens"], 13);
    assert_eq!(record["usage"]["output_tokens"], 5);
    assert_eq!(record["usage"]["cached_input_tokens"], 7);
}

#[tokio::test]
async fn request_log_merges_split_anthropic_stream_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.stream_events.lock().unwrap().extend([
        SseEvent {
            event: Some("message_start".into()),
            data: r#"{"type":"message_start","message":{"usage":{"input_tokens":21,"cache_read_input_tokens":8,"cache_creation_input_tokens":4}}}"#.into(),
        },
        SseEvent {
            event: Some("message_delta".into()),
            data: r#"{"type":"message_delta","usage":{"output_tokens":9}}"#.into(),
        },
    ]);

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    let events: Vec<_> = events.collect().await;
    assert!(events.iter().all(Result::is_ok));
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["usage"]["input_tokens"], 21 + 8 + 4);
    assert_eq!(record["usage"]["output_tokens"], 9);
    assert_eq!(record["usage"]["cached_input_tokens"], 8);
    assert_eq!(record["usage"]["cache_creation_input_tokens"], 4);
}

#[tokio::test]
async fn a_stream_settles_its_spend_estimate_with_logging_off() {
    use std::sync::{Arc, Mutex};
    let settled: Arc<Mutex<Vec<crate::request_log::TokenUsage>>> = Arc::default();
    let sink = Arc::clone(&settled);
    let settle: crate::limits::SettleHook =
        Box::new(move |usage: &crate::request_log::TokenUsage| {
            sink.lock().unwrap().push(usage.clone());
        });
    let mut step = 0usize;
    let inner: llmux_types::BoxStream<'static, Result<SseEvent, UpstreamError>> = Box::pin(
        futures_util::stream::poll_fn(move |_cx| {
            step += 1;
            match step {
                // The closing chunk of an OpenAI stream carries both the
                // finish reason and the final usage; a stream that states
                // no completion keeps its reservation (the test below).
                1 => std::task::Poll::Ready(Some(Ok(SseEvent {
                    event: None,
                    data: r#"{"choices":[{"index":0,"finish_reason":"stop"}],"usage":{"prompt_tokens":31,"completion_tokens":8}}"#
                        .into(),
                }))),
                _ => std::task::Poll::Ready(None),
            }
        }),
    );
    let mut events = crate::request_log::SettleStream::new(inner, Some(settle));
    assert!(events.next().await.unwrap().is_ok());
    assert!(events.next().await.is_none());
    // The hook is consumed once, with the usage the stream reported.
    assert_eq!(settled.lock().unwrap().len(), 1);
    assert_eq!(settled.lock().unwrap()[0].input_tokens, Some(31));
    assert_eq!(settled.lock().unwrap()[0].output_tokens, Some(8));
}

#[tokio::test]
async fn a_stream_cut_short_of_its_completion_keeps_the_spend_reservation() {
    use std::sync::{Arc, Mutex};
    let settled = Arc::new(Mutex::new(0usize));
    let sink = Arc::clone(&settled);
    let settle: crate::limits::SettleHook =
        Box::new(move |_usage: &crate::request_log::TokenUsage| {
            *sink.lock().unwrap() += 1;
        });
    // Anthropic opens with a usage block whose output count is zero; the
    // stream then breaks before `message_delta` reports the real count.
    let input = [
        r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":3,"output_tokens":0}}}"#.to_owned(),
    ];
    let mut events = crate::request_log::SettleStream::new(
        Box::pin(
            futures_util::stream::iter(
                input
                    .into_iter()
                    .map(|data| Ok(SseEvent { event: None, data })),
            )
            .chain(futures_util::stream::once(async {
                Err(UpstreamError::StreamBroken { bytes_sent: 40 })
            })),
        ),
        Some(settle),
    );
    assert!(events.next().await.unwrap().is_ok());
    assert!(matches!(
        events.next().await,
        Some(Err(UpstreamError::StreamBroken { bytes_sent: 40 }))
    ));
    assert_eq!(
        *settled.lock().unwrap(),
        0,
        "a cut-short stream must not settle"
    );
}

#[tokio::test]
async fn request_log_writes_stream_record_on_first_upstream_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let log = Arc::new(RequestLog::open(&path).unwrap());
    let mut step = 0usize;
    let inner: llmux_types::BoxStream<'static, Result<SseEvent, UpstreamError>> = Box::pin(
        futures_util::stream::poll_fn(move |_cx| {
            step += 1;
            match step {
                1 => std::task::Poll::Ready(Some(Ok(SseEvent {
                    event: None,
                    data: r#"{"choices":[],"usage":{"prompt_tokens":31,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":6}}}"#.into(),
                }))),
                2 => std::task::Poll::Ready(Some(Err(UpstreamError::StreamBroken {
                    bytes_sent: 17,
                }))),
                _ => std::task::Poll::Pending,
            }
        }),
    );
    let pending = crate::request_log::PendingStreamRecord {
        log: log.clone(),
        ts_ms: 0,
        request_id: "test".into(),
        model: "model".into(),
        deployment: Some("dep0".into()),
        provider: Some("test".into()),
        upstream_model: None,
        client_key: None,
        image_count: 0,
        upstream_request_id: None,
        attempts: 1,
        legs: vec![],
        latency_ms: 0,
        candidate_selection: None,
        quota_remaining: None,
        settle: None,
    };
    let mut events = crate::request_log::UsageCaptureStream::new(inner, pending);

    assert!(events.next().await.unwrap().is_ok());
    assert!(matches!(
        events.next().await,
        Some(Err(UpstreamError::StreamBroken { bytes_sent: 17 }))
    ));

    let mut written = String::new();
    for _ in 0..200 {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            if !contents.trim().is_empty() {
                written = contents;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !written.is_empty(),
        "first upstream stream error did not durably write the request record"
    );
    let record: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
    assert_eq!(record["outcome"], "routed");
    assert_eq!(record["usage"]["input_tokens"], 31);
    assert_eq!(record["usage"]["output_tokens"], 8);
    assert_eq!(record["usage"]["cached_input_tokens"], 6);
    drop(events);
    drop(log);
}

#[tokio::test]
async fn request_log_writes_partial_stream_record_on_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.stream_events.lock().unwrap().extend([
        SseEvent {
            event: None,
            data: r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
        },
        SseEvent {
            event: None,
            data: r#"{"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2,"total_tokens":11}}"#.into(),
        },
    ]);

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(mut events) = routed.response else {
        panic!("expected stream")
    };
    assert!(events.next().await.unwrap().is_ok());
    drop(events);
    drop(executor);

    let line = std::fs::read_to_string(&path).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["outcome"], "routed");
    assert_eq!(record["deployment"], "dep0");
    assert!(record.get("usage").is_none());
}

#[tokio::test(start_paused = true)]
async fn request_log_lists_every_attempt_leg() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(1)),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0, 2])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    assert_eq!(response.attempts, 2);
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    let record = &lines[0];
    // The record names the serving deployment as before; the legs list keeps
    // the failed leg's provider and deployment too.
    assert_eq!(record["outcome"], "routed");
    assert_eq!(record["deployment"], "dep2");
    assert_eq!(record["attempts"], 2);
    assert_eq!(
        record["legs"],
        serde_json::json!([
            {"deployment": "dep0", "provider": "test", "upstream_model": "upstream", "outcome": "rate_limited", "status": 200, "upstream_request_id": "req_fixture_1"},
            {"deployment": "dep2", "provider": "test", "upstream_model": "upstream", "outcome": "routed", "status": 200, "upstream_request_id": "req_fixture_1"},
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn request_log_omits_legs_when_nothing_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    // dep0 is now cooling past the request deadline's budget: the next request
    // makes no upstream attempt at all.
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["attempts"], 0);
    assert!(lines[1].get("deployment").is_none());
    assert_eq!(lines[1]["legs"], serde_json::json!([]));
}

#[tokio::test]
async fn request_log_lists_repair_resends_for_one_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::new(),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    // Repair without cooling dep0 itself.
    *adapter.cool_on_repair.lock().unwrap() = Some(Arc::new(DeploymentLimits::new(
        llmux_types::QuotaSpec::default(),
    )));

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 1);
    assert_eq!(adapter.wire_calls.load(Ordering::Relaxed), 2);
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0]["legs"],
        serde_json::json!([
            {"deployment": "dep0", "provider": "test", "upstream_model": "upstream", "outcome": "bad_request", "status": 200, "upstream_request_id": "req_fixture_1"},
            {"deployment": "dep0", "provider": "test", "upstream_model": "upstream", "outcome": "routed", "status": 200, "upstream_request_id": "req_fixture_1"},
        ])
    );
}

#[tokio::test]
async fn request_log_uses_adapter_attempt_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    *adapter.wire_model.lock().unwrap() = Some("adapter-wire".into());

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["upstream_model"], "adapter-wire");
    assert_eq!(lines[0]["legs"][0]["upstream_model"], "adapter-wire");
}

#[tokio::test]
async fn request_log_leg_records_exact_upstream_http_status() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.status.store(403, Ordering::Relaxed);

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { .. })
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["legs"][0]["outcome"], "auth");
    assert_eq!(lines[0]["legs"][0]["status"], 403);
}

#[tokio::test]
async fn request_log_leg_distinguishes_model_not_found_from_bad_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::ModelNotFound {
            status: StatusCode::NOT_FOUND,
            body: Bytes::new(),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter.status.store(404, Ordering::Relaxed);

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::ModelNotFound { .. }))
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["legs"][0]["outcome"], "bad_request");
    assert_eq!(lines[0]["legs"][0]["error_detail"], "model_not_found");
    assert_eq!(lines[0]["legs"][0]["status"], 404);
}

#[tokio::test]
async fn request_log_omits_legs_when_the_build_never_sent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    adapter
        .build_errors
        .lock()
        .unwrap()
        .push_back(BuildError::InvalidRequest(
            http::Request::builder()
                .uri("http://[::1")
                .body(())
                .unwrap_err(),
        ));

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Internal)
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["attempts"], 1);
    assert_eq!(lines[0]["error_kind"], "internal");
    assert_eq!(lines[0]["build_error"], "invalid_request");
    assert_eq!(lines[0]["legs"], serde_json::json!([]));
}

#[tokio::test]
async fn deployment_stats_count_outgoing_handoffs() {
    let (mut executor, _adapter, _, _server) = fixture_full(
        vec![
            UpstreamError::Server {
                status: StatusCode::BAD_GATEWAY,
                body: Bytes::new(),
            },
            UpstreamError::RateLimited {
                retry_after: Some(Duration::from_secs(1)),
            },
        ],
        false,
        [Some(1024); 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    for binding in &mut executor.bindings {
        binding.stats = Some(Default::default());
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    let handoffs = |executor: &Executor| {
        executor
            .deployment_stats()
            .iter()
            .map(|dep| serde_json::to_value(dep).unwrap()["handoffs"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        serde_json::json!(handoffs(&executor)),
        serde_json::json!([1, 1, 0])
    );
    executor.execute(request()).await.unwrap();
    assert_eq!(
        serde_json::json!(handoffs(&executor)),
        serde_json::json!([1, 1, 0]),
        "a first-attempt route hands nothing off"
    );
}

#[tokio::test]
async fn request_log_prefers_response_header_over_error_body() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, _adapter, _, _server) = fixture_full(
        vec![UpstreamError::BadRequest {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(br#"{"request_id":"req_body_9"}"#),
        }],
        false,
        [Some(1024); 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;

    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Client(UpstreamError::BadRequest { .. }))
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["upstream_request_id"], "req_fixture_1");
}

#[tokio::test]
async fn convert_deployment_cooled_during_build_is_skipped_at_the_gate() {
    let (executor, adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 2])],
        Default::default(),
    )
    .await;
    *adapter.cool_on_build.lock().unwrap() = Some(executor.bindings[0].limits.clone());
    let result = executor
        .execute(GatewayRequest {
            format: InboundFormat::AnthropicMessages,
            body: Bytes::from_static(b"plain"),
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(result.deployment.as_ref(), "dep2");
    assert_eq!(adapter.calls.lock().unwrap().len(), 2);
}

/// Unlike a convert deployment, a passthrough deployment already holds its
/// permit when the build starts — the gate must recall even a granted permit
/// when a cooldown lands during the build, or the cooling deployment is sent
/// traffic the spec forbids.
#[tokio::test]
async fn passthrough_deployment_cooled_during_build_is_recalled_at_the_gate() {
    let (executor, adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 2])],
        Default::default(),
    )
    .await;
    *adapter.cool_on_build.lock().unwrap() = Some(executor.bindings[0].limits.clone());
    let result = executor.execute(request()).await.unwrap();
    assert_eq!(result.deployment.as_ref(), "dep2");
}

fn budget_guard(credential: &str, deployments: &[&str]) -> llmux_config::BudgetGuard {
    llmux_config::BudgetGuard {
        id: "internal".into(),
        credential: credential.into(),
        deployments: deployments.iter().map(|dep| Arc::from(*dep)).collect(),
        usage_url: "https://usage.example/api/v1/account/usage"
            .parse()
            .unwrap(),
        usage_format: llmux_config::UsageFormat::Morph,
        internal_budget_usd: 10.0,
        external_models: Box::new([]),
        prices: HashMap::new(),
        poll_interval: Duration::from_secs(600),
    }
}

struct HangingCredential;

#[async_trait]
impl CredentialSource for HangingCredential {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        Ok(AuthMaterial::Bearer("0".into()))
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn budget_park_skips_the_credential_scope_and_logs_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [None; 3],
        [None; 3],
    )
    .await;
    let until = SystemTime::now() + Duration::from_secs(3600);

    assert_eq!(
        executor.park_budget_guard(&budget_guard("first", &[]), until),
        2
    );
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep2");
    assert_eq!(routed.attempts, 1);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep2".into(), "0".into())],
        "parked legs must not reach the upstream"
    );
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines[0]["candidate_selection"]["skip_reasons"],
        serde_json::json!({"budget_parked": 2})
    );
}

#[tokio::test]
async fn budget_park_covers_listed_deployments_and_lapses_at_reset() {
    let (executor, _adapter, _, _server) = fixture(Vec::new(), false).await;
    let now = SystemTime::now();
    let until = now + Duration::from_secs(3600);
    // Credential "second" is dep2; dep0 rides along as an extra listed leg.
    assert_eq!(
        executor.park_budget_guard(&budget_guard("second", &["dep0"]), until),
        2
    );
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(executor.budget_parked_until("dep0", now), Some(until));
    assert_eq!(executor.budget_parked_until("dep2", now), Some(until));
    assert_eq!(executor.budget_parked_until("dep1", now), None);
    // A shorter re-park never shortens an active park.
    executor.park_budget_guard(
        &budget_guard("second", &["dep0"]),
        now + Duration::from_secs(60),
    );
    assert_eq!(executor.budget_parked_until("dep2", now), Some(until));
    // At the reset instant the park has lapsed without any further call.
    assert_eq!(executor.budget_parked_until("dep2", until), None);
    assert_eq!(executor.budget_parked_until("unknown", now), None);
    assert!(!executor.deployment_available(DeploymentIdx(2), InboundFormat::OpenAiChat, 0));
}

/// The closed-until-read park that an allowance guard installs before its
/// first read, and after a failed one, has no expiry. A successful read is
/// the only thing that replaces it: with an open leg, or with a park until
/// the provider's reset. A park decided by another guard on the same legs
/// is kept.
#[tokio::test]
async fn closed_until_read_park_is_replaced_only_by_a_successful_read() {
    let (executor, _adapter, _, _server) = fixture(Vec::new(), false).await;
    let now = SystemTime::now();
    let reset = now + Duration::from_secs(3_600);
    let closed = crate::budget_guard::closed_until_read();
    let allowance = llmux_config::BudgetGuard {
        usage_format: llmux_config::UsageFormat::MorphUltraAllowance,
        ..budget_guard("second", &["dep0"])
    };

    // Startup: the allowance guard closes its legs before the first read.
    assert_eq!(executor.park_budget_guard(&allowance, closed), 2);
    assert_eq!(
        executor.budget_parked_until(
            "dep0",
            SystemTime::now() + Duration::from_secs(86_400 * 400)
        ),
        Some(closed),
        "the closed park does not lapse with time"
    );

    // A read at or below the reserve replaces it with a park to the reset,
    // which then lapses on its own.
    assert_eq!(executor.release_budget_guard(&allowance, reset), 2);
    assert_eq!(
        executor.budget_parked_until("dep2", reset - Duration::from_secs(1)),
        Some(reset)
    );
    assert_eq!(executor.budget_parked_until("dep2", reset), None);

    // A failed read closes the legs again ...
    executor.park_budget_guard(&allowance, closed);
    assert!(executor
        .budget_parked_until(
            "dep2",
            SystemTime::now() + Duration::from_secs(86_400 * 400)
        )
        .is_some());
    // ... and only a successful read opens them.
    assert_eq!(
        executor.release_budget_guard(&allowance, SystemTime::UNIX_EPOCH),
        2
    );
    assert_eq!(executor.budget_parked_until("dep2", now), None);
    assert_eq!(executor.budget_parked_until("dep0", now), None);

    // A park until a real instant, decided by another guard on the same
    // legs, outlives a read that would open them sooner.
    let later = SystemTime::now() + Duration::from_secs(600);
    executor.park_budget_guard(&budget_guard("other", &["dep0"]), later);
    assert_eq!(
        executor.release_budget_guard(&allowance, SystemTime::UNIX_EPOCH),
        0
    );
    assert_eq!(executor.budget_parked_until("dep0", now), Some(later));
}

#[tokio::test]
async fn budget_park_landing_during_spool_read_is_honored_before_send() {
    let dir = tempfile::tempdir().unwrap();
    let store = llmux_types::SpoolStore::open(dir.path(), 4096).unwrap();
    let replay = store
        .spool_bytes(br#"{"model":"model","messages":[]}"#)
        .unwrap();
    let (executor, adapter, _credential, _server) = fixture(vec![], false).await;
    let executor = Arc::new(executor);
    let replay_path = replay.path().to_path_buf();
    let (started, release) = install_materialize_gate(&replay_path);
    let routing = tokio::spawn({
        let executor = executor.clone();
        let mut req = request();
        req.body = Bytes::new();
        async move {
            executor
                .execute_attributed_with_replay(req, Some(replay))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    // dep0 was selected and is reading its body when the guard parks it.
    executor.park_budget_guard(
        &budget_guard("second", &["dep0"]),
        SystemTime::now() + Duration::from_secs(3600),
    );
    release.notify_one();
    // The fallback leg rereads the spooled body through the same gate.
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("the request moves on to the next leg");
    release.notify_one();
    let routed = routing.await.unwrap().unwrap();
    clear_materialize_gate(&replay_path);
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(
        adapter.wire_calls.load(Ordering::Relaxed),
        1,
        "only the fallback leg reaches the upstream; the parked leg was built but never sent"
    );
}

#[tokio::test]
async fn budget_parked_legs_do_not_count_as_context_fits() {
    let (executor, adapter, _, _server) =
        fixture_with_context(Vec::new(), false, [Some(1000), Some(1000), Some(100_000)]).await;
    executor.park_budget_guard(
        &budget_guard("second", &[]),
        SystemTime::now() + Duration::from_secs(3600),
    );
    let error = executor
        .execute(sized_request(5000, None))
        .await
        .err()
        .expect("only the parked leg fits");
    assert!(
        matches!(
            error,
            GatewayError::ContextLengthExceeded { limit: 1000, .. }
        ),
        "the caller needs the context error to truncate for the smaller legs, got {error:?}"
    );
    assert!(adapter.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_park_sets_the_retry_hint() {
    // Only leg parked for an hour: the hint is the reset, not "ready now".
    let (executor, _adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
    )
    .await;
    executor.park_budget_guard(
        &budget_guard("first", &[]),
        SystemTime::now() + Duration::from_secs(3600),
    );
    let Err(GatewayError::AllCandidatesExhausted {
        attempts: 0,
        retry_after: Some(wait),
    }) = executor.execute(request()).await
    else {
        panic!("expected exhaustion with a retry hint")
    };
    assert!(wait > Duration::from_secs(3590), "{wait:?}");

    // A sooner unparked fallback still drives the hint (its cooldown is
    // capped by the fixture's 5 s `cooldown.max`).
    let (executor, _adapter, _, _server) = fixture_with_models(
        vec![UpstreamError::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
        }],
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
    )
    .await;
    executor.park_budget_guard(
        &budget_guard("second", &["dep0"]),
        SystemTime::now() + Duration::from_secs(3600),
    );
    let Err(GatewayError::AllCandidatesExhausted {
        retry_after: Some(wait),
        ..
    }) = executor.execute(request()).await
    else {
        panic!("expected exhaustion with a retry hint")
    };
    assert!(
        wait > Duration::ZERO && wait <= Duration::from_secs(5),
        "{wait:?}"
    );
}

#[tokio::test]
async fn retry_hint_keeps_both_the_observed_budget_wait_and_the_park_clamp() {
    // The merge of the observed-budget change and this guard changed the same
    // line of the hint. Each side alone silently drops the other wait, so the
    // hint must be the later of the two on one leg.
    let parked_until = |secs: u64| SystemTime::now() + Duration::from_secs(secs);
    let observed_spent = |binding: &Binding, secs: u64| {
        binding.observed.observe(
            LimitObservation {
                remaining_requests: Some(0),
                reset_requests: Some(Duration::from_secs(secs)),
                ..LimitObservation::default()
            },
            Duration::from_secs(86_400),
        );
    };

    // Observed budget outlasts the park: the hint is the observed reset.
    let (executor, _adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
    )
    .await;
    executor.park_budget_guard(&budget_guard("second", &["dep0"]), parked_until(10));
    observed_spent(&executor.bindings[0], 60);
    let Err(GatewayError::AllCandidatesExhausted {
        retry_after: Some(wait),
        ..
    }) = executor.execute(request()).await
    else {
        panic!("expected exhaustion with a retry hint")
    };
    assert!(wait > Duration::from_secs(50), "{wait:?}");

    // Park outlasts the observed budget: the hint is the park end.
    let (executor, _adapter, _, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
    )
    .await;
    executor.park_budget_guard(&budget_guard("second", &["dep0"]), parked_until(3600));
    observed_spent(&executor.bindings[0], 60);
    let Err(GatewayError::AllCandidatesExhausted {
        retry_after: Some(wait),
        ..
    }) = executor.execute(request()).await
    else {
        panic!("expected exhaustion with a retry hint")
    };
    assert!(wait > Duration::from_secs(3590), "{wait:?}");
}

fn leg_state_cfg() -> llmux_types::LegStateFile {
    let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    llmux_types::LegStateFile {
        leg: vec![
            llmux_types::LegRow::parked("dep0", ParkReason::Gone, None, observed),
            llmux_types::LegRow::candidate("dep1", ParkReason::CorrectionToFree, observed),
            llmux_types::LegRow {
                id: "dep2".into(),
                state: LegState::Active,
                reason: None,
                park_cause: None,
                drift_cause: None,
                parked_until: None,
                free_until: None,
                free_until_source: None,
                upstream_model: None,
                credential: None,
                quarantine: false,
                missing_model_park: false,
                observed_at: observed,
            },
        ],
        auth: Vec::new(),
        ledger: Vec::new(),
    }
}

async fn fixture_with_leg_state(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    fixture_with_leg_state_full(leg_state, credential_disabled, [None; 3]).await
}

/// The leg-state fixture with `billing[i]` dep i's billing and `quota` the
/// allowance every leg states, so free-only traffic can rely on it.
async fn fixture_with_leg_state_billing(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
    billing: [Billing; 3],
    quota: llmux_types::QuotaSpec,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        quota.clone(),
        quota.clone(),
        false,
        None,
        [None; 3],
        [None; 3],
        billing,
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.credential_disabled = credential_disabled
        .iter()
        .map(|id| Arc::from(*id))
        .collect();
    let cfg = executor.cfg.clone();
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = HashMap::from([
        (
            Arc::from("first"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }) as Arc<dyn CredentialSource>,
        ),
        (
            Arc::from("second"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }),
        ),
    ]);
    let executor =
        Executor::with_leg_state(cfg, &registry, &credentials, None, None, Some(leg_state))
            .unwrap();
    (executor, adapter, server)
}

/// The fixture with the ledger re-check interval the server would run
/// with: the ledgers take it at construction, so a test that waits for a
/// re-check park to lapse sets it here and not on the executor afterwards.
async fn fixture_with_leg_state_recheck(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
    ledger_recheck: Duration,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    fixture_with_leg_state_full_billing_recheck(
        leg_state,
        credential_disabled,
        [None; 3],
        [Billing::Billed; 3],
        ledger_recheck,
    )
    .await
}

/// The leg-state fixture with every leg marked free: row `free_until` is
/// a free offer's end, so the expiry gate applies only to these legs.
async fn fixture_with_free_leg_state(
    leg_state: llmux_types::LegStateFile,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    fixture_with_leg_state_full_billing(leg_state, &[], [None; 3], [Billing::Free; 3]).await
}

/// The same fixture with the three legs' config `expires_at` set to `expiry`.
async fn fixture_with_leg_state_full(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
    expiry: [Option<SystemTime>; 3],
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    fixture_with_leg_state_full_billing(
        leg_state,
        credential_disabled,
        expiry,
        [Billing::Billed; 3],
    )
    .await
}

async fn fixture_with_leg_state_full_billing(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
    expiry: [Option<SystemTime>; 3],
    billing: [Billing; 3],
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    fixture_with_leg_state_full_billing_recheck(
        leg_state,
        credential_disabled,
        expiry,
        billing,
        Duration::from_secs(6 * 3600),
    )
    .await
}

async fn fixture_with_leg_state_full_billing_recheck(
    leg_state: llmux_types::LegStateFile,
    credential_disabled: &[&str],
    expiry: [Option<SystemTime>; 3],
    billing: [Billing; 3],
    ledger_recheck: Duration,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        expiry,
        [None; 3],
        billing,
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.credential_disabled = credential_disabled
        .iter()
        .map(|id| Arc::from(*id))
        .collect();
    cfg.server.ledger_recheck = ledger_recheck;
    let cfg = executor.cfg.clone();
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = HashMap::from([
        (
            Arc::from("first"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }) as Arc<dyn CredentialSource>,
        ),
        (
            Arc::from("second"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }),
        ),
    ]);
    let executor =
        Executor::with_leg_state(cfg, &registry, &credentials, None, None, Some(leg_state))
            .unwrap();
    (executor, adapter, server)
}

/// A `free_until` on the leg state row is the offer's end when the config
/// states none (the discovery overlay writes it from the provider's
/// `expiration_date`). Past it, the leg is not selected: the row is the
/// same gate the config's `free_until` is.
#[tokio::test]
async fn a_leg_state_free_until_that_has_passed_is_not_selected() {
    let mut file = leg_state_cfg();
    // dep2 is the active leg; give it a lapsed free offer.
    file.leg[2].free_until = Some(SystemTime::now() - Duration::from_secs(60));
    let (executor, adapter, _server) = fixture_with_free_leg_state(file).await;
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Parked),
        "a lapsed free offer parks the leg"
    );
    assert!(!executor.deployment_available(DeploymentIdx(2), InboundFormat::OpenAiChat, 0));
    // dep0 is parked `gone`, dep1 is an eligible candidate: the request
    // lands on dep1 alone.
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(&*routed.deployment, "dep1");
    assert_eq!(
        adapter
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        vec!["dep1".into()]
    );
}

/// A future `free_until` on the row keeps the leg eligible; the config's
/// own `free_until`, when it states one, is still the earlier gate.
#[tokio::test]
async fn a_leg_state_free_until_in_the_future_keeps_the_leg_eligible() {
    let mut file = leg_state_cfg();
    file.leg[2].free_until = Some(SystemTime::now() + Duration::from_secs(3600));
    let (executor, _adapter, _server) = fixture_with_free_leg_state(file).await;
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
}

/// Reloading the state file changes the `free_until` input to expiry even
/// when no park bit changed: a lapsed offer can be extended back open, and
/// a newly lapsed offer closes the leg on the next reload.
#[tokio::test]
async fn sync_leg_state_replaces_the_free_until_used_by_leg_expiry() {
    let mut file = leg_state_cfg();
    file.leg[2].free_until = Some(SystemTime::now() - Duration::from_secs(60));
    let (executor, _adapter, _server) = fixture_with_free_leg_state(file.clone()).await;
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Parked));

    file.leg[2].free_until = Some(SystemTime::now() + Duration::from_secs(3600));
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Active),
        "the reloaded later free end reopens the leg"
    );

    file.leg[2].free_until = Some(SystemTime::now() - Duration::from_secs(1));
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Parked),
        "the reloaded lapsed free end closes the leg"
    );
}

/// A park set by another cause outlives the file's park. The budget guard
/// parks dep0 until an hour from now; the state file then parks it for a
/// day and the row is dropped an hour later. The guard's park — still
/// live — must keep the leg parked, not be erased with the file's.
#[tokio::test]
async fn removing_a_file_park_keeps_a_live_park_from_another_cause() {
    let mut file = leg_state_cfg();
    file.leg[0] = llmux_types::LegRow::parked(
        "dep0",
        ParkReason::Gone,
        Some(SystemTime::now() + Duration::from_secs(86_400)),
        SystemTime::now(),
    );
    let (executor, _adapter, _server) = fixture_with_leg_state(file.clone(), &[]).await;
    let now = SystemTime::now();
    // The budget guard parks the route for an hour, under the file's day.
    executor.park_budget_guard(&budget_guard("first", &[]), now + Duration::from_secs(3600));
    // The operator drops the file's park.
    file.leg[0] = llmux_types::LegRow {
        id: "dep0".into(),
        state: LegState::Active,
        reason: None,
        park_cause: None,
        drift_cause: None,
        parked_until: None,
        free_until: None,
        free_until_source: None,
        upstream_model: None,
        credential: None,
        quarantine: false,
        missing_model_park: false,
        observed_at: now,
    };
    assert_eq!(executor.sync_leg_state(&file), 1);
    assert!(
        executor
            .budget_parked_until("dep0", now)
            .is_some_and(|until| until > now + Duration::from_secs(1800)),
        "the budget guard's park must outlive the file's park"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

#[tokio::test]
async fn leg_state_file_parks_a_leg_until_recovery_and_revives_it() {
    let (executor, _adapter, _server) = fixture_with_leg_state(leg_state_cfg(), &[]).await;
    // A parked leg is not selected: the request lands on an unparked leg
    // (dep1 or dep2).
    let routed = executor.execute(request()).await.unwrap();
    assert_ne!(
        routed.deployment.as_ref(),
        "dep0",
        "the parked leg is never selected"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // The candidate is not a park; the executor keeps its file row so G2-d
    // can assert it. A candidate leg is a config leg that discovery has not
    // adopted: it stays eligible exactly as the config says.
    assert_eq!(
        executor.leg_state_file.load().leg("dep1").unwrap().state,
        LegState::Candidate
    );
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    // until = None is a far-future park, so `deployment_available` and
    // `budget_parked_until` agree with selection.
    let now = SystemTime::now();
    let until = executor.budget_parked_until("dep0", now).expect("parked");
    assert!(
        until > now + Duration::from_secs(9 * 365 * 86_400),
        "until = None parks until a recovery signal, not for a timed span"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // Recovery clears the park on the same slot.
    assert!(executor.recover_deployment("dep0"));
    assert_eq!(executor.budget_parked_until("dep0", now), None);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(
        !executor.recover_deployment("dep0"),
        "nothing left to clear"
    );
    assert!(!executor.recover_deployment("unknown"));
    // After recovery the leg is eligible again and wins on priority.
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
}

#[tokio::test]
async fn park_deployment_shares_the_instant_with_the_budget_guard() {
    let (executor, _adapter, _server) = fixture_with_leg_state(Default::default(), &[]).await;
    let until = SystemTime::now() + Duration::from_secs(3600);
    assert!(executor.park_deployment("dep1", ParkReason::Quota90, Some(until)));
    // Same slot, same instant: budget_parked_until reports what the caller set.
    assert_eq!(
        executor.budget_parked_until("dep1", SystemTime::now()),
        Some(until)
    );
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    // A later park never shortens a longer one already in place.
    let later = until + Duration::from_secs(3600);
    executor.park_deployment("dep1", ParkReason::Manual, Some(later));
    assert_eq!(
        executor.budget_parked_until("dep1", SystemTime::now()),
        Some(later)
    );
    let sooner = SystemTime::now() + Duration::from_secs(1);
    executor.park_deployment("dep1", ParkReason::Manual, Some(sooner));
    assert_eq!(
        executor.budget_parked_until("dep1", SystemTime::now()),
        Some(later),
        "a shorter park never cuts a longer one"
    );
    assert!(!executor.park_deployment("unknown", ParkReason::Gone, None));
    // until = None parks until the recovery signal (far future), and the
    // real fact lives in the reason, which stays in the file.
    assert!(executor.park_deployment("dep2", ParkReason::Gone, None));
    let now = SystemTime::now();
    let until = executor.budget_parked_until("dep2", now).expect("parked");
    assert!(until > now + Duration::from_secs(9 * 365 * 86_400));
}

#[tokio::test]
async fn recovering_a_config_disabled_leg_keeps_it_disabled() {
    let (executor, _adapter, _server) =
        fixture_with_leg_state(Default::default(), &["second"]).await;
    // dep2 rides on "second", which the config disables; dep0/dep1 on "first".
    assert!(executor.park_deployment("dep2", ParkReason::Manual, None));
    assert!(executor.leg_state("dep2") == Some(LegState::Parked));
    // Recovery clears the park slot, but config `disabled = true` is not a
    // park and is never touched: the call reports that nothing revived, the
    // leg stays closed for routing, and the state file can never enable
    // what the config disables.
    assert!(
        !executor.recover_deployment("dep2"),
        "a config-disabled leg is not revived"
    );
    assert_eq!(
        executor.budget_parked_until("dep2", SystemTime::now()),
        None
    );
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Parked),
        "config still wins"
    );
    assert!(!executor.deployment_available(DeploymentIdx(2), InboundFormat::OpenAiChat, 0));
    let routed = executor.execute(request()).await.unwrap();
    assert_ne!(
        routed.deployment.as_ref(),
        "dep2",
        "a config-disabled leg never serves"
    );
    assert!(executor.credential_disabled("second") == Some(true));
}

#[tokio::test]
async fn leg_state_file_park_times_out_on_its_own_like_the_budget_guard() {
    let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let until = SystemTime::now() + Duration::from_secs(1);
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow::parked(
            "dep0",
            ParkReason::Quota90,
            Some(until),
            observed,
        )],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(
        executor.budget_parked_until("dep0", SystemTime::now()),
        Some(until)
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        executor.budget_parked_until("dep0", SystemTime::now()),
        None,
        "a timed park lapses by itself once the wall clock passes it"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

#[tokio::test]
async fn leg_state_file_candidates_are_not_parks() {
    let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow::candidate(
            "dep0",
            ParkReason::CorrectionToFree,
            observed,
        )],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    // A candidate row is not a park: the leg is still eligible, the file
    // only records that discovery saw it. Adoption is a reviewed decision
    // made elsewhere (G2-d), never made by loading the file.
    assert_eq!(
        executor.budget_parked_until("dep0", SystemTime::now()),
        None
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

/// A config and registry for building an executor from `leg_state_path`
/// through `with_leg_state(.., None)`, the way `Executor::new` does.
async fn executor_from_leg_state_path(path: std::path::PathBuf) -> Result<Executor, InitError> {
    let (mut executor, adapter, _credential, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.server.leg_state_path = Some(path);
    let cfg = executor.cfg.clone();
    let mut registry = ProviderRegistry::default();
    registry.register(adapter);
    let credentials = test_credentials();
    Executor::with_leg_state(cfg, &registry, &credentials, None, None, None)
}

/// The two credentials the fixtures declare, for a build outside
/// `fixture_full`.
fn test_credentials() -> HashMap<Arc<str>, Arc<dyn CredentialSource>> {
    let credential = || {
        Arc::new(Credential {
            refreshes: AtomicUsize::new(0),
            fail: false,
            stale: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            held: AtomicBool::new(false),
            label: std::sync::OnceLock::new(),
        }) as Arc<dyn CredentialSource>
    };
    HashMap::from([
        (Arc::from("first"), credential()),
        (Arc::from("second"), credential()),
    ])
}

#[tokio::test]
async fn building_from_a_malformed_leg_state_file_is_an_error_not_no_park() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    // Malformed TOML: the server refuses this file; the constructor that
    // reads `leg_state_path` itself must refuse it too, instead of
    // starting with every parked leg serving.
    std::fs::write(
        &path,
        "[[leg]\nid = \"dep0\"\nstate = \"parked\"\nreason = \"gone\"\n",
    )
    .unwrap();
    // `Executor` is not `Debug`, so the error is matched by hand rather
    // than with `expect_err`.
    let err = match executor_from_leg_state_path(path.clone()).await {
        Err(err) => err,
        Ok(_) => panic!("a malformed leg state file must not load as no park"),
    };
    assert!(
        matches!(err, InitError::LegState(_)),
        "malformed TOML is a leg state error, got {err:?}"
    );
    assert!(err.to_string().contains("leg-state.toml"), "{err}");

    // A file an older or newer version wrote: an unknown key is tolerated
    // and the park in the same row still applies.
    std::fs::write(
        &path,
        "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\nreason = \"gone\"\nparked_untill = 2036-01-01T00:00:00Z\nobserved_at = 2026-12-04T00:00:00Z\n",
    )
    .unwrap();
    let executor = executor_from_leg_state_path(path.clone()).await.unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));

    // A missing file is still no park: nothing to read, nothing to refuse.
    let missing = dir.path().join("absent.toml");
    let executor = executor_from_leg_state_path(missing).await.unwrap();
    assert_eq!(
        executor.budget_parked_until("dep0", SystemTime::now()),
        None
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));

    // A well-formed park is honoured on the same path.
    std::fs::write(
        &path,
        "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\nreason = \"gone\"\nobserved_at = 2026-12-04T00:00:00Z\n",
    )
    .unwrap();
    let executor = executor_from_leg_state_path(path).await.unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
}

#[tokio::test]
async fn sync_leg_state_skips_rows_for_unregistered_ids() {
    let (executor, _adapter, _server) = fixture_with_leg_state(Default::default(), &[]).await;
    let mut file = llmux_types::LegStateFile::default();
    file.upsert_leg(llmux_types::LegRow::parked(
        "not-configured",
        ParkReason::Gone,
        None,
        SystemTime::now(),
    ));
    file.upsert_leg(llmux_types::LegRow::parked(
        "dep0",
        ParkReason::Gone,
        None,
        SystemTime::now(),
    ));
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("not-configured"), None);
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
}

#[tokio::test]
async fn a_candidate_marker_never_parks_in_any_build() {
    let (executor, _adapter, _server) = fixture_with_leg_state(Default::default(), &[]).await;
    // A candidate marker is not a park reason: the call refuses in every
    // build, not only where `debug_assert` is active, and the slot stays
    // clear so the leg keeps serving exactly as the config says.
    for reason in [
        ParkReason::CorrectionToFree,
        ParkReason::OutOfSubstitutionRange,
    ] {
        assert!(
            !executor.park_deployment("dep0", reason, None),
            "{reason:?} must not park a leg"
        );
    }
    assert_eq!(
        executor.budget_parked_until("dep0", SystemTime::now()),
        None
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

fn ledger_file(cap: u64, unit: llmux_types::LedgerUnit, used: u64) -> llmux_types::LegStateFile {
    llmux_types::LegStateFile {
        leg: Vec::new(),
        auth: Vec::new(),
        ledger: vec![llmux_types::LedgerRow {
            id: "first".into(),
            ledger: llmux_types::FreeQuotaLedger {
                cap,
                unit,
                reset: llmux_types::LedgerReset::DailyUtc,
                free_until: None,
                account_requirement: None,
                account_eligible: None,
                daily_checkin_required: false,
                hourly_cap: None,
            },
            used,
            window_start: None,
            checked_in_window: None,
        }],
    }
}

/// A ledger file whose `used` was counted in a window that started at
/// `window_start`.
fn ledger_file_from(used: u64, window_start: SystemTime) -> llmux_types::LegStateFile {
    let mut file = ledger_file(1_000, llmux_types::LedgerUnit::Tokens, used);
    file.ledger[0].window_start = Some(
        window_start
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    );
    file
}

fn usage_body(input: u64) -> Bytes {
    Bytes::from(format!(
        r#"{{"usage":{{"prompt_tokens":{input},"completion_tokens":0}}}}"#
    ))
}

/// Alibaba Cloud Model Studio: each model has its own free allowance
/// (1M tokens) and its own expiry. The ledger row is per leg, so a model
/// that spent its allowance parks alone; the key's other models keep
/// serving. A spent allowance is a park, not a removal: the park lasts one
/// re-check interval, and when the console shows the allowance again the
/// leg is a free candidate again with no code change.
#[tokio::test]
async fn a_model_scoped_ledger_parks_the_spent_model_alone_and_recovers_at_the_recheck() {
    let allowance = llmux_types::FreeQuotaLedger {
        cap: 1_000_000,
        unit: llmux_types::LedgerUnit::Tokens,
        reset: llmux_types::LedgerReset::None,
        free_until: None,
        account_requirement: None,
        account_eligible: Some(true),
        daily_checkin_required: false,
        hourly_cap: None,
    };
    let file = llmux_types::LegStateFile {
        leg: Vec::new(),
        auth: Vec::new(),
        ledger: vec![
            // dep0 (kimi-k2.7-code-shaped): 1M of 1M used.
            llmux_types::LedgerRow {
                id: "dep0".into(),
                ledger: allowance.clone(),
                used: 1_000_000,
                window_start: None,
                checked_in_window: None,
            },
            // dep1: 800K of 1M used, below the 90% park line.
            llmux_types::LedgerRow {
                id: "dep1".into(),
                ledger: allowance,
                used: 800_000,
                window_start: None,
                checked_in_window: None,
            },
        ],
    };
    let (executor, adapter, _server) =
        fixture_with_leg_state_recheck(file, &[], Duration::from_millis(600)).await;
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    // The spent model is parked, with the 90% reason; the key's other
    // model (same credential) is active and serves the request.
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    // The re-check lets the spent leg out for one attempt: a park, not a
    // removal. The server's ledger loop ticks; the test ticks by hand.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(executor.ledger_tick(SystemTime::now()), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // The console shows a fresh allowance for dep0: the operator's update
    // zeroes the row's usage and the leg stays a free candidate.
    executor.ledger_of("dep0").unwrap().reset_used();
    // One token on a fresh allowance parks nothing.
    assert!(!executor.charge_ledger("dep0", 1));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert_eq!(executor.ledger_park_reason("dep0"), None);
}

#[tokio::test]
async fn ledger_parks_the_credential_legs_at_ninety_percent_and_recovers_at_reset() {
    // A token ledger of 1,000 on credential "first" (dep0 and dep1), 80%
    // used. The next request's usage takes it to 80.1%: still serving.
    let (executor, adapter, _server) = fixture_with_leg_state(
        ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 800),
        &[],
    )
    .await;
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep0",
        "below 90% the leg serves"
    );
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 801);
    assert_eq!(executor.ledger_park_reason("dep0"), None);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // 99 more tokens reach exactly 90%: both legs on the credential park,
    // because they draw on one ledger.
    assert!(executor.charge_ledger("dep0", 99));
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 900);
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    // The leg on "second" has no ledger and is untouched.
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
    assert!(executor.ledger_of("dep2").is_none());
    // The park is timed to the ledger's next reset, so it recovers then.
    let until = executor
        .budget_parked_until("dep0", SystemTime::now())
        .expect("parked");
    let reset = llmux_types::LedgerReset::DailyUtc
        .next_reset(SystemTime::now())
        .unwrap();
    assert_eq!(until, reset);
    // Routing skips the parked legs and lands on dep2.
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep2");
    // The reset instant starts a new window: usage is zero and the legs
    // are eligible again.
    assert_eq!(executor.ledger_tick(reset), 1);
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        None,
        "a lapsed park carries no reason"
    );

    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
}

#[tokio::test]
async fn leg_state_reports_a_leg_closed_by_config_expiry_as_parked() {
    let observed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow {
            id: "dep0".into(),
            state: LegState::Active,
            reason: None,
            park_cause: None,
            drift_cause: None,
            parked_until: None,
            free_until: None,
            free_until_source: None,
            upstream_model: None,
            credential: None,
            quarantine: false,
            missing_model_park: false,
            observed_at: observed,
        }],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    // dep0 expired by config and the file says "active"; dep1 has not.
    let (executor, _adapter, _server) =
        fixture_with_leg_state_full(file, &[], [Some(SystemTime::UNIX_EPOCH), None, None]).await;
    // `leg_state`, `deployment_available` and selection agree: an expired
    // leg is not Active, whatever the state file says about it.
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    let routed = executor.execute(request()).await.unwrap();
    assert_ne!(routed.deployment.as_ref(), "dep0");
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
}

#[tokio::test]
async fn a_ledger_past_ninety_percent_stays_parked_across_a_restart() {
    // The state file records the day's usage; a restart must not forget the
    // park and send traffic into a spent free quota.
    let built = SystemTime::now();
    let file = ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 950);
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
    // The row has no `window_start`: the window is taken as still open, so
    // the park lasts until the next reset, not one re-check interval.
    let now = SystemTime::now();
    let reset = llmux_types::LedgerReset::DailyUtc
        .next_reset(now)
        .expect("a daily ledger always has a next reset");
    if llmux_types::LedgerReset::DailyUtc.next_reset(built) == Some(reset) {
        let parked = executor
            .budget_parked_until("dep0", now)
            .expect("parked at startup");
        assert!(
            within_a_second(parked, reset),
            "parked until {parked:?}, expected the reset at {reset:?}"
        );
    }
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep2");
}

#[tokio::test]
async fn a_restart_after_the_reset_does_not_park_on_yesterdays_usage() {
    // The file's usage belongs to a window that is over: the server came up
    // after the reset (say at 00:01). The first tick starts a new window,
    // and the legs must be free to serve it.
    let now = SystemTime::now();
    let file = ledger_file_from(950, now - Duration::from_secs(25 * 3600));
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.ledger_tick(now), 1);
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    assert_eq!(executor.ledger_park_reason("dep0"), None);
}

#[tokio::test]
async fn a_restart_after_the_reset_parks_until_the_first_tick() {
    // Rule 2: the file says the window is over. The legs are parked from
    // startup until the first tick starts the new window; a tick-less read
    // must not find them free while the old usage is still on the ledger.
    let now = SystemTime::now();
    let file = ledger_file_from(950, now - Duration::from_secs(25 * 3600));
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
}

#[tokio::test]
async fn a_restart_before_the_reset_keeps_the_park() {
    // The usage belongs to the window that is still open: the park is
    // re-seeded, and a tick in the same window changes nothing.
    let now = SystemTime::now();
    let file = ledger_file_from(950, now - Duration::from_secs(60));
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
    assert_eq!(executor.ledger_tick(now), 0);
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 950);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_restart_on_a_row_without_window_start_parks_until_the_next_reset() {
    // A hand-written `[[ledger]]` row carries `used` but not when its
    // window started. The window is then taken as still open: the legs stay
    // parked until the next reset, so the cap holds. (A restart right after
    // the reset costs availability, never an overage.)
    let built = SystemTime::now();
    let file = ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 950);
    assert_eq!(file.ledger[0].window_start, None);
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    let now = SystemTime::now();
    let reset = llmux_types::LedgerReset::DailyUtc
        .next_reset(now)
        .expect("a daily ledger always has a next reset");
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
    if llmux_types::LedgerReset::DailyUtc.next_reset(built) == Some(reset) {
        let parked = executor
            .budget_parked_until("dep0", now)
            .expect("parked at startup");
        assert!(
            within_a_second(parked, reset),
            "parked until {parked:?}, expected the reset at {reset:?}"
        );
    }
    // A tick before the reset is not a new window: the park stays.
    let before_reset = reset - Duration::from_secs(1);
    if now < before_reset {
        assert_eq!(executor.ledger_tick(before_reset), 0);
        assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    }
}

#[tokio::test]
async fn a_restart_on_a_reset_free_row_without_window_start_parks_for_a_recheck() {
    // No `window_start` and no reset: there is no reset to wait for, so the
    // park lasts one re-check interval and the next charge parks again.
    let now = SystemTime::now();
    let mut file = ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 950);
    file.ledger[0].ledger.reset = llmux_types::LedgerReset::None;
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    let recheck = now + Duration::from_secs(6 * 3600);
    let parked = executor
        .budget_parked_until("dep0", now)
        .expect("parked at startup");
    assert!(
        within_a_second(parked, recheck),
        "parked until {parked:?}, expected the re-check at {recheck:?}"
    );
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
    assert_eq!(executor.ledger_tick(now), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

/// Whether two instants are at most a second apart.
fn within_a_second(a: SystemTime, b: SystemTime) -> bool {
    a.duration_since(b).unwrap_or_else(|err| err.duration()) <= Duration::from_secs(1)
}

#[tokio::test]
async fn a_request_ledger_counts_requests_not_tokens() {
    // CanTrust-style: 10 requests a day. Each completed request costs one,
    // whatever its token count.
    let (executor, adapter, _server) =
        fixture_with_leg_state(ledger_file(10, llmux_types::LedgerUnit::Requests, 9), &[]).await;
    *adapter.complete_body.lock().unwrap() = Some(usage_body(500_000));
    assert!(executor.charge_ledger("dep0", 500_000));
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 10);
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Quota90)
    );
}

#[tokio::test]
async fn a_ledger_meters_a_leg_by_its_credential_or_its_shared_family() {
    // The ledger row "first" is found by credential for dep0 and dep1. A
    // leg with no credential is not metered by it, and a leg on another
    // credential is metered only when it names the row as its shared family.
    let state = ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 0);
    let (mut executor, adapter, server) = fixture_with_leg_state(state.clone(), &[]).await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.deployments[1].credential = "".into();
    cfg.deployments[2].shared_quota = Some("first".into());
    cfg.shared_quotas
        .insert(Arc::from("first"), llmux_types::QuotaSpec::default());
    let cfg = executor.cfg.clone();
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = HashMap::from([
        (
            Arc::from("first"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }) as Arc<dyn CredentialSource>,
        ),
        (
            Arc::from("second"),
            Arc::new(Credential {
                refreshes: AtomicUsize::new(0),
                fail: false,
                stale: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                held: AtomicBool::new(false),
                label: std::sync::OnceLock::new(),
            }) as Arc<dyn CredentialSource>,
        ),
    ]);
    let executor = Executor::with_leg_state(
        cfg,
        &registry,
        &credentials,
        None,
        None,
        Some(state.clone()),
    )
    .unwrap();
    let _ = server;
    assert!(executor.ledger_of("dep0").is_some());
    // No credential and no family: nothing meters dep1.
    assert!(executor.ledger_of("dep1").is_none());
    assert!(!executor.charge_ledger("dep1", 10));
    // dep2 is on "second" but draws on the "first" family's ledger.
    assert_eq!(
        executor
            .ledger_of("dep2")
            .map(|ledger| ledger.scope.as_str()),
        Some("first")
    );
    // The charge lands on the family ledger (under the line: no park).
    assert!(!executor.charge_ledger("dep2", 10));
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 10);
}

#[tokio::test]
async fn an_unknown_cap_is_not_enforced() {
    // Google Free Tier: the cap is not public. Nothing is counted, nothing
    // parks on an invented number.
    let (executor, adapter, _server) =
        fixture_with_leg_state(ledger_file(0, llmux_types::LedgerUnit::Requests, 0), &[]).await;
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
    assert!(!executor.charge_ledger("dep0", 1_000_000));
    assert_eq!(executor.ledger_of("dep0").unwrap().used(), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

#[tokio::test]
async fn balance_402_parks_the_credential_and_the_recheck_revives_it() {
    // A ledger on "first" (dep0 and dep1) records the park's reason; dep2
    // rides on "second", which has none.
    let (mut executor, adapter, _server) =
        fixture_with_leg_state(ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 0), &[]).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::new(),
        });
    executor.ledger_recheck = Duration::from_millis(600);
    let routed = executor.execute(request()).await.unwrap();
    // The 402 fails the leg over to the next candidate, as a spent quota does.
    assert_eq!(routed.deployment.as_ref(), "dep2");
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::Balance402)
    );
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
    // Before the re-check the legs stay parked.
    assert_eq!(executor.ledger_tick(SystemTime::now()), 0);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // The re-check instant releases them for one attempt: the park lapses.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        None,
        "released: no reason in force"
    );
    // The next 402 parks them again.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::new(),
        });
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep2");
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test(start_paused = true)]
async fn resetless_402_escalates_then_parks_only_the_refusing_free_leg() {
    let (executor, adapter, _, _server) = fixture_full_billing(
        vec![],
        false,
        [None; 3],
        &[("model", &[0, 2]), ("sibling", &[1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free; 3],
        [None; 3],
    )
    .await;
    let refuse = |reset_at| {
        adapter.status.store(402, Ordering::Relaxed);
        adapter
            .errors
            .lock()
            .unwrap()
            .push_back(UpstreamError::QuotaExhausted {
                reset_at,
                body: Bytes::new(),
            });
    };
    let sibling = || GatewayRequest {
        model: "sibling".into(),
        ..request()
    };
    let routed_to = async |req| executor.execute(req).await.unwrap().deployment;
    let open_probe_stream = async || {
        let routed = executor
            .execute(GatewayRequest {
                stream: true,
                ..request()
            })
            .await
            .unwrap();
        assert_eq!(routed.deployment.as_ref(), "dep0");
        let GatewayResponse::Stream(events) = routed.response else {
            panic!("expected a stream");
        };
        events
    };
    refuse(None);
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    tokio::time::advance(Duration::from_secs(1)).await;
    refuse(Some(SystemTime::now() + Duration::from_secs(30)));
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    adapter.status.store(200, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(
        routed_to(sibling()).await.as_ref(),
        "dep2",
        "the explicit reset applies to the credential"
    );
    tokio::time::advance(Duration::from_secs(25)).await;

    let old_events = open_probe_stream().await;
    for wait in [1, 2, 4] {
        refuse(None);
        assert_eq!(routed_to(request()).await.as_ref(), "dep2");
        adapter.status.store(200, Ordering::Relaxed);
        if wait > 1 {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(
                routed_to(request()).await.as_ref(),
                "dep2",
                "a repeated 402 must cool the refusing leg longer than the initial wait"
            );
        }
        tokio::time::advance(Duration::from_secs(if wait == 1 { 1 } else { wait - 1 })).await;
    }
    refuse(None);
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    adapter.status.store(200, Ordering::Relaxed);
    assert!(old_events
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .all(|event| event.is_ok()));
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "an older stream cannot reopen a parked leg"
    );
    tokio::time::advance(Duration::from_secs(3_600)).await;
    assert_eq!(routed_to(sibling()).await.as_ref(), "dep1");
    let mut trace = RouteTrace::default();
    let parked = executor
        .route(request(), None, true, &mut trace)
        .await
        .unwrap();
    assert_eq!(parked.deployment.as_ref(), "dep2");
    assert_eq!(
        trace.candidate_skip_reasons.get("quota_402_parked"),
        Some(&1)
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials = HashMap::from([
        ("first".into(), executor.bindings[0].auth.clone().unwrap()),
        ("second".into(), executor.bindings[2].auth.clone().unwrap()),
    ]);
    let reloaded = Executor::new(executor.cfg.clone(), &registry, &credentials, None).unwrap();
    assert_eq!(
        reloaded
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );

    tokio::time::advance(Duration::from_secs(5 * 3_600)).await;
    let probe = open_probe_stream().await;
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    drop(probe);
    refuse(None);
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    adapter.status.store(200, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(5 * 3_600)).await;
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    tokio::time::advance(Duration::from_secs(3_600)).await;
    let probe = open_probe_stream().await;
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    assert!(probe
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .all(|event| event.is_ok()));

    refuse(None);
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    adapter.status.store(200, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        routed_to(request()).await.as_ref(),
        "dep0",
        "a successful probe resets the streak"
    );

    refuse(None);
    assert_eq!(routed_to(request()).await.as_ref(), "dep2");
    tokio::time::advance(Duration::from_secs(1)).await;
    adapter.status.store(200, Ordering::Relaxed);
    adapter
        .stream_errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::Timeout);
    let events = open_probe_stream().await.collect::<Vec<_>>().await;
    assert!(matches!(
        events.as_slice(),
        [Ok(_), Err(UpstreamError::Timeout)]
    ));
    assert_eq!(
        routed_to(request()).await.as_ref(),
        "dep0",
        "a failed stream releases its probe"
    );
}

#[tokio::test]
async fn a_free_tier_402_parks_only_the_leg_that_answered() {
    // Google Free Tier: a 402 whose body carries the free-tier quota
    // metric says this model is not served on the free tier of this key
    // (or its free allowance is used up). That is the provider refusing
    // the model, not the buyer: the leg parks for a re-check, the next
    // candidate is tried, and the credential's other legs keep serving.
    let (mut executor, adapter, _server) =
        fixture_with_leg_state(ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 0), &[]).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::from_static(
                br#"{"error":{"code":400,"message":"..._free_tier_input_token_count, limit: 0"}}"#,
            ),
        });
    executor.ledger_recheck = Duration::from_millis(600);
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let routed = executor.execute(request()).await.unwrap();
    // The request is served, by the next candidate: no buyer refusal.
    assert_eq!(routed.deployment.as_ref(), "dep1");
    // Only the leg that answered parks, named for what it was: a free-tier
    // refusal, not a spent balance (the doctor and the leg-state file say
    // which one).
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::FreeTierRefused)
    );
    // The same credential's other leg is untouched.
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    assert_eq!(executor.ledger_park_reason("dep1"), None);
    // The re-check releases the leg for one attempt.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

#[tokio::test]
async fn subscription_only_402_is_never_revived_by_the_recheck() {
    let (mut executor, adapter, _server) =
        fixture_with_leg_state(ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 0), &[]).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: true,
            body: Bytes::new(),
        });
    executor.ledger_recheck = Duration::from_millis(100);
    executor.execute(request()).await.unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        executor.ledger_park_reason("dep0"),
        Some(ParkReason::SubscriptionOnly)
    );
    // Long past the re-check period the leg is still parked: only an
    // operator revives a subscription-only park.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
}

#[tokio::test]
async fn the_ledger_never_enables_a_credential_a_human_switched_off() {
    // "second" is `disabled = true` in config; dep2 rides on it.
    let (mut executor, _adapter, _server) =
        fixture_with_leg_state(llmux_types::LegStateFile::default(), &["second"]).await;
    assert_eq!(executor.park_balance_spent("second", false), 1);
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Parked));
    // A re-check (the timed park lapsing) clears the ledger's park slot,
    // but config still wins: the leg is never selected.
    executor.ledger_recheck = Duration::from_millis(100);
    assert_eq!(executor.park_balance_spent("second", false), 1);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Parked),
        "config `disabled = true` outlives the ledger park"
    );
    assert_eq!(executor.credential_disabled("second"), Some(true));
    let routed = executor.execute(request()).await.unwrap();
    assert_ne!(routed.deployment.as_ref(), "dep2");
    // A 90% park on a disabled leg does not enable it either.
    assert!(!executor.charge_ledger("dep0", 0));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Parked));
}

#[tokio::test]
async fn refresh_cut_off_by_request_deadline_does_not_disable_credential() {
    let (mut executor, _adapter, _credential, _server) =
        fixture(vec![UpstreamError::Auth { refreshable: true }], false).await;
    Arc::get_mut(&mut executor.cfg)
        .expect("fixture owns its config")
        .server
        .request_timeout = Duration::from_millis(300);
    executor.bindings[0].auth = Some(Arc::new(HangingCredential));

    let result = executor.execute(request()).await;

    assert!(
        matches!(result, Err(GatewayError::Client(UpstreamError::Timeout))),
        "deadline, not a rejected refresh"
    );
    assert!(
        !executor.bindings[0].disabled.load(Ordering::Relaxed),
        "a refresh still running when the request deadline passes is not proof the credential is dead"
    );
}

#[tokio::test]
async fn request_log_names_every_candidate_skip_reason() {
    // Pins the request record's observability points across the route:
    // each skipped candidate is counted under its own key, a request that
    // sent nothing reports zero attempts, and an expired leg keeps the
    // verdict at exhaustion rather than invalid input.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let (executor, adapter, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        Some(path.clone()),
        [
            None,
            Some(SystemTime::now() - Duration::from_secs(60)),
            None,
        ],
        [None; 3],
    )
    .await;
    for _ in 0..2 {
        adapter
            .build_errors
            .lock()
            .unwrap()
            .push_back(BuildError::UnsupportedConversion);
    }
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::AllCandidatesExhausted { attempts: 0, .. })
    ));
    drop(executor);

    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["error_kind"], "all_candidates_exhausted");
    assert_eq!(
        lines[0]["candidate_selection"],
        serde_json::json!({
            "total": 3,
            "considered": 3,
            "max_attempts": 4,
            "free_only": false,
            "skip_reasons": {"expired": 1, "unsupported_conversion": 2},
        })
    );
}

/// `free_until` is provenance only: the leg is still gated by one instant,
/// the earlier of `free_until` and `expires_at`, so a leg whose free offer
/// lapsed is never selected even though `expires_at` is unset or later.
#[tokio::test]
async fn free_until_in_the_past_is_never_selected() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].free_until = Some(SystemTime::now() - Duration::from_secs(60));
        cfg.deployments[1].billing = Billing::Free;
    }
    let response = executor.execute(request()).await.unwrap();
    assert_ne!(
        response.deployment.as_ref(),
        "dep0",
        "a lapsed free offer must be skipped"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );
}

/// The earlier of the two dates wins: a `free_until` ahead of `expires_at`
/// never extends the leg past `expires_at`, and vice versa.
#[tokio::test]
async fn effective_expiry_is_the_earlier_of_free_until_and_expires_at() {
    let (mut executor, _adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        // dep0: free_until later than an already-past expires_at.
        let past = SystemTime::now() - Duration::from_secs(60);
        cfg.deployments[0].expires_at = Some(past);
        cfg.deployments[0].free_until = Some(SystemTime::now() + Duration::from_secs(3600));
        // dep1: expires_at later than an already-past free_until.
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(3600));
        cfg.deployments[1].free_until = Some(past);
        // dep2: both in the future, stays eligible.
        cfg.deployments[2].expires_at = Some(SystemTime::now() + Duration::from_secs(3600));
        cfg.deployments[2].free_until = Some(SystemTime::now() + Duration::from_secs(1800));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
}

/// A near `free_until` promotes the leg through the existing boost fields
/// and the promotion stops at the instant, when the leg also stops being
/// eligible.
#[tokio::test]
async fn priority_boost_from_free_until_applies_before_and_stops_at_the_instant() {
    let future = SystemTime::now() + Duration::from_secs(3600);
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].free_until = Some(future);
        cfg.deployments[1].priority_boost = Some(-1);
        cfg.deployments[1].priority_boost_until = Some(future);
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "boosted before the instant"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );

    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    let lapsed = SystemTime::now() - Duration::from_secs(1);
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].free_until = Some(lapsed);
        cfg.deployments[1].priority_boost = Some(-1);
        cfg.deployments[1].priority_boost_until = Some(lapsed);
    }
    let response = executor.execute(request()).await.unwrap();
    assert_ne!(
        response.deployment.as_ref(),
        "dep1",
        "lapsed free_until is parked"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into())]
    );
}

/// A tracker whose source is a value the test moves by hand: `refresh()`
/// hands out whatever the source holds now, exactly as a feed-backed tracker
/// would after re-reading it.
struct FakeTracker {
    header: &'static str,
    value: Mutex<Option<Arc<str>>>,
    source: Mutex<Option<&'static str>>,
    refreshes: AtomicUsize,
}

#[async_trait]
impl ClientVersionTracker for FakeTracker {
    fn header(&self) -> &'static str {
        self.header
    }

    fn current(&self) -> Option<Arc<str>> {
        self.value.lock().unwrap().clone()
    }

    async fn refresh(&self) -> Result<Option<Arc<str>>, llmux_types::TrackerError> {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        match *self.source.lock().unwrap() {
            Some(value) => {
                let value: Arc<str> = value.into();
                *self.value.lock().unwrap() = Some(value.clone());
                Ok(Some(value))
            }
            None => Err(llmux_types::TrackerError::Unavailable),
        }
    }
}

fn fake_tracker(initial: &'static str, source: Option<&'static str>) -> Arc<FakeTracker> {
    Arc::new(FakeTracker {
        header: "x-client-version",
        value: Mutex::new(Some(initial.into())),
        source: Mutex::new(source),
        refreshes: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn client_version_refusal_refreshes_tracker_once_and_recovers() {
    // The upstream refuses the lane version (426). The executor re-reads the
    // tracker, sends the new value once, and the retry succeeds. The tracker
    // is consulted exactly once and the leg is never parked.
    let (executor, adapter, credential, _server) =
        fixture(vec![UpstreamError::ClientVersion], false).await;
    let tracker = fake_tracker("7", Some("8"));
    *adapter.tracker.lock().unwrap() = Some(tracker.clone());
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(response.attempts, 2);
    assert_eq!(tracker.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(tracker.current().as_deref(), Some("8"));
    // A version refresh never touches the credential.
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 0);
    assert!(!executor.bindings[0].limits.not_provisioned());
}

#[tokio::test]
async fn client_version_refusal_with_unavailable_source_parks_the_leg() {
    // The source cannot be re-read: no retry is sent, the leg parks and the
    // request moves on to the next candidate. dep1 serves another upstream
    // model: legs of one route share a ledger, and a park on it would take
    // dep1 down with dep0, which is not this test's subject.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::ClientVersion],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let tracker = fake_tracker("7", None);
    *adapter.tracker.lock().unwrap() = Some(tracker.clone());
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "{:?}",
        adapter.calls.lock().unwrap()
    );
    // dep0's single refusal plus dep1's success: no retry was sent to dep0.
    assert_eq!(response.attempts, 2);
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(served, ["dep0", "dep1"]);
    assert_eq!(tracker.refreshes.load(Ordering::Relaxed), 1);
    assert!(executor.bindings[0].limits.not_provisioned());
    assert!(!executor.bindings[1].limits.not_provisioned());
    // The parked leg is skipped without an attempt or a second refresh.
    let served = adapter.calls.lock().unwrap().len();
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    assert_eq!(adapter.calls.lock().unwrap().len(), served + 1);
    assert_eq!(tracker.refreshes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn client_version_refusal_that_persists_after_refresh_parks_the_leg() {
    // The tracker hands out a new value but the upstream still refuses: one
    // retry only, then the leg parks and the request moves on.
    let (executor, adapter, _, _server) = fixture_full(
        vec![UpstreamError::ClientVersion, UpstreamError::ClientVersion],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let tracker = fake_tracker("7", Some("8"));
    *adapter.tracker.lock().unwrap() = Some(tracker.clone());
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep1");
    // dep0 was refused, retried once with the new value and refused again,
    // then dep1 served: three attempts in all.
    assert_eq!(response.attempts, 3);
    let served: Vec<_> = adapter
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(dep, _)| dep.to_string())
        .collect();
    assert_eq!(served, ["dep0", "dep0", "dep1"]);
    assert_eq!(tracker.refreshes.load(Ordering::Relaxed), 1);
    assert!(executor.bindings[0].limits.not_provisioned());
}

// --- WO-SUPPLY-REPAIR: a runtime auth park and a manual disable are two states ---

/// The leg state file path a test gives its executor.
fn state_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("llmux-leg-state.toml")
}

/// Hold the same exclusive file lock the leg-state writer uses. The file
/// guard releases it on drop.
fn hold_state_lock(path: &std::path::Path) -> std::fs::File {
    use std::os::unix::io::AsRawFd;

    let mut lock_name = path.file_name().unwrap().to_owned();
    lock_name.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_file_name(lock_name))
        .unwrap();
    let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "the test must hold the writer lock");
    lock
}

/// A fatal auth answer parks the credential in the runtime leg state file
/// with reason `auth`, on every leg the credential serves. The file is what
/// keeps the park across a redeploy; a flag in memory cannot.
#[tokio::test]
async fn a_fatal_auth_answer_parks_the_credential_in_the_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(state_file(&dir));
    // dep0 answers with the fatal auth error; the request then moves to dep2,
    // on another credential, and succeeds. dep1 is never tried: it parks
    // with dep0's credential.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    // The file write is queued; wait for both rows.
    wait_for_park_row(&state_file(&dir), "dep0").await;
    wait_for_park_row(&state_file(&dir), "dep1").await;
    let file = llmux_types::LegStateFile::load(&state_file(&dir)).unwrap();
    let mut ids: Vec<_> = file.auth.iter().map(|row| row.id.as_str()).collect();
    ids.sort_unstable();
    // dep0 answered; dep1 is on the same credential and parks with it.
    // dep2 is on another credential and is untouched.
    assert_eq!(ids, ["dep0", "dep1"], "{file:?}");
    for row in &file.auth {
        assert!(
            row.parked_until.is_some(),
            "an auth park ends at a re-check, not by a signal alone: {row:?}"
        );
    }
    assert!(
        file.leg.is_empty(),
        "an auth park is not the leg's own row: {file:?}"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
}

/// The park outlives the process: a redeploy is a new executor reading the
/// same file, and the credential starts parked, not open.
#[tokio::test]
async fn an_auth_park_survives_a_redeploy() {
    let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let until = SystemTime::now() + Duration::from_secs(6 * 3_600);
    let file = llmux_types::LegStateFile {
        leg: vec![
            llmux_types::LegRow::parked("dep0", ParkReason::Auth, Some(until), seen),
            llmux_types::LegRow::parked("dep1", ParkReason::Auth, Some(until), seen),
        ],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
    assert_eq!(
        executor.credential_disabled("first"),
        Some(false),
        "a park is not a disable: the credential is closed by its park, and the doctor can tell the two apart"
    );
}

/// The re-check is the recovery signal: once the park's time has passed the
/// legs are open again without anyone acting, and take one more attempt.
#[tokio::test]
async fn an_auth_park_ends_at_its_recheck() {
    let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow::parked(
            "dep0",
            ParkReason::Auth,
            Some(past),
            seen,
        )],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// A credential the config disables is not revived by the runtime: a
/// recovery signal, a lapsed park or an auth park on a peer never opens it,
/// and it gets no park row. The config is a person's decision. The admin
/// API's explicit re-enable is a person's decision too, and is the one
/// path that overrides it until the next reload.
#[tokio::test]
async fn a_config_disabled_credential_is_never_revived_by_the_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _server) =
        fixture_with_leg_state(Default::default(), &["first"]).await;
    executor.set_leg_state_path(state_file(&dir));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert!(executor.credential_config_disabled("first"));
    assert!(!executor.credential_config_disabled("second"));
    // A recovery signal for the leg revives nothing.
    assert!(!executor.recover_deployment("dep0"), "nothing revived");
    // An auth park names the credential and covers none of its legs.
    assert_eq!(executor.park_credential_auth("first"), 0);
    // An admin re-enable opens it until the next reload.
    assert!(executor.set_credential_disabled("first", false));
    assert!(executor.credential_admin_enabled("first"));
    assert!(executor.credential_disabled("first") == Some(false));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert!(executor.leg_state("dep0") == Some(LegState::Active));
    // Once an admin has enabled it the credential runs, so an auth failure
    // on it is a runtime condition and parks like any other. Before that it
    // never runs, and the config disable alone wrote no row.
    assert!(
        !state_file(&dir).exists(),
        "a manual disable writes no park row"
    );
    assert_eq!(executor.park_credential_auth("first"), 2);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // The row names the runtime reason, never the config disable.
    let row = wait_for_park_row(&state_file(&dir), "dep0").await;
    assert_eq!(row.park_reason(), Some(ParkReason::Auth));
    // Disabling again closes it, and the config is still what it was.
    executor.set_credential_disabled("first", true);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert!(executor.credential_config_disabled("first"));
}

// --- A free leg is parked after consecutive upstream 5xx ---------------
//
// A free upstream that answers 5xx again and again is out, not busy. The
// gateway counts the consecutive 5xx of each free or included leg and parks
// it for a while once the count reaches `FREE_5XX_PARK_AFTER`; a success or
// any other outcome resets the count. A billed or owned-subscription leg
// keeps today's behaviour (fall back, cool down, no park).

/// A 503 from the upstream, the shape of the aihorde incident.
fn service_unavailable() -> UpstreamError {
    UpstreamError::Server {
        status: StatusCode::SERVICE_UNAVAILABLE,
        body: Bytes::new(),
    }
}

/// Three legs on one model: `dep0` first, `dep1` and `dep2` after it, all
/// on the test adapter. `dep0` and `dep1` are free, `dep2` is billed.
/// `dep1` and `dep2` serve model "other" only, so a request for "model"
/// reaches `dep0` alone and the test counts its 5xx exactly. The upstream
/// the legs send to is returned too: it stops as soon as it is dropped, and
/// every request would then fail to connect instead of reaching the queued
/// answers.
async fn free_leg_fixture() -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0]), ("other", &[1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    for idx in [0, 1] {
        cfg.deployments[idx].billing = Billing::Free;
        // A free-only request is served by a free leg with a stated
        // allowance (main #303); the park under test is independent of
        // it, so both free legs state a token window.
        cfg.deployments[idx].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
    }
    // The billing of a leg is read from the config at route time; the
    // executor built above already carries that config, so no rebuild is
    // needed.
    (executor, adapter, server)
}

/// Build the next routing generation over the same config, provider and
/// upstream endpoint, the shape a reload or catalog-driven rebuild takes.
fn rebuild_executor_with_leg_state(
    executor: &Executor,
    adapter: &Arc<Adapter>,
    leg_state: Option<llmux_types::LegStateFile>,
) -> Executor {
    let mut registry = ProviderRegistry::default();
    registry.register(adapter.clone());
    let credentials: HashMap<Arc<str>, Arc<dyn CredentialSource>> = ["first", "second"]
        .into_iter()
        .map(|id| {
            (
                Arc::from(id),
                Arc::new(Credential {
                    refreshes: AtomicUsize::new(0),
                    fail: false,
                    stale: AtomicBool::new(false),
                    dead: AtomicBool::new(false),
                    held: AtomicBool::new(false),
                    label: std::sync::OnceLock::new(),
                }) as Arc<dyn CredentialSource>,
            )
        })
        .collect();
    Executor::with_leg_state(
        Arc::clone(&executor.cfg),
        &registry,
        &credentials,
        None,
        None,
        leg_state,
    )
    .unwrap()
}

fn rebuild_free_leg_executor(executor: &Executor, adapter: &Arc<Adapter>) -> Executor {
    rebuild_executor_with_leg_state(executor, adapter, None)
}

/// One request for "model" while `dep0` answers one 503. `dep0` is the
/// only candidate, and a transient error moves a request on to the next
/// candidate rather than retrying the same leg, so one request draws
/// exactly one answer from `dep0`. The park count is per 5xx answer, not
/// per request: the helpers below send one request per answer.
async fn one_503(executor: &mut Executor, adapter: &Arc<Adapter>) {
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(service_unavailable());
    let _ = executor.execute(request()).await;
    assert!(
        adapter.errors.lock().unwrap().is_empty(),
        "the queued 503 was answered by dep0"
    );
}

/// `n` consecutive 5xx from `dep0`, one request each, then a request it
/// answers with a success. Returns the deployment that served the request
/// that succeeded.
async fn n_503_then_ok(executor: &mut Executor, adapter: &Arc<Adapter>, n: usize) -> Arc<str> {
    for _ in 0..n {
        one_503(executor, adapter).await;
    }
    executor.execute(request()).await.unwrap().deployment
}

/// Enough consecutive 5xx from `dep0` to park it, one request each.
async fn all_503(executor: &mut Executor, adapter: &Arc<Adapter>) {
    for _ in 0..FREE_5XX_PARK_AFTER {
        one_503(executor, adapter).await;
    }
}

#[tokio::test]
async fn a_free_leg_is_parked_after_consecutive_5xx() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    // A 5xx answered, then a success: the success resets the count, so
    // the leg stays a candidate.
    for _ in 0..FREE_5XX_PARK_AFTER - 2 {
        n_503_then_ok(&mut executor, &adapter, 1).await;
        assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    }
    // The threshold reached without a success in between parks the leg.
    all_503(&mut executor, &adapter).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the 5xx that reaches the threshold parks the leg"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // The parked leg sends nothing: the next request for "model" has no
    // candidate and is refused without an upstream call.
    let before = adapter.calls.lock().unwrap().len();
    assert!(executor.execute(request()).await.is_err());
    assert_eq!(adapter.calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn a_consecutive_5xx_count_survives_an_executor_rebuild() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    for _ in 0..FREE_5XX_PARK_AFTER - 1 {
        one_503(&mut executor, &adapter).await;
    }
    let mut rebuilt = rebuild_free_leg_executor(&executor, &adapter);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.adopt_runtime_usage(&executor);
    one_503(&mut rebuilt, &adapter).await;
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a rebuild is not a success or another upstream outcome, so it must not reset the streak"
    );
}

#[tokio::test]
async fn a_success_after_rebuild_resets_the_carried_5xx_count() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    for _ in 0..FREE_5XX_PARK_AFTER - 1 {
        one_503(&mut executor, &adapter).await;
    }
    let mut rebuilt = rebuild_free_leg_executor(&executor, &adapter);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.adopt_runtime_usage(&executor);
    // A request already in flight through the rebuild succeeds on the prior
    // routing generation. That upstream outcome is newer than the rebuild.
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
    one_503(&mut rebuilt, &adapter).await;
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "the success after the rebuild resets the streak before the later 5xx"
    );
}

#[tokio::test]
async fn a_late_threshold_5xx_parks_the_rebuilt_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    for _ in 0..FREE_5XX_PARK_AFTER - 1 {
        one_503(&mut executor, &adapter).await;
    }
    let mut rebuilt = rebuild_free_leg_executor(&executor, &adapter);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.adopt_runtime_usage(&executor);
    // The threshold-crossing answer belongs to a request that was already in
    // flight through the rebuild, so it lands on the retired executor.
    one_503(&mut executor, &adapter).await;
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "the park is a fact of the upstream leg, not only of the retired routing generation"
    );
}

#[tokio::test]
async fn a_5xx_park_merged_into_a_legacy_auth_row_still_cools_the_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    let mut legacy_auth =
        llmux_types::LegRow::parked("dep0", ParkReason::Auth, None, SystemTime::now());
    legacy_auth.credential = Some("old-key".into());
    llmux_types::LegStateFile::extend_park(&path, legacy_auth).unwrap();
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").unwrap();
    assert_eq!(row.park_reason(), Some(ParkReason::Auth));
    assert_eq!(row.credential.as_deref(), Some("old-key"));
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "an auth row for another credential must not swallow the automatic 5xx cooldown"
    );
}

#[tokio::test]
async fn an_unwritten_threshold_5xx_park_survives_a_rebuild() {
    use std::os::unix::io::AsRawFd;

    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    // Hold the state writer lock so the threshold crossing is a fact in
    // memory and in the writer queue, but not yet a row in the file.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.path().join("llmux-leg-state.toml.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    all_503(&mut executor, &adapter).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!path.exists(), "the park row is still unwritten");
    let leg_state = llmux_types::LegStateFile::load(&path).unwrap();
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(leg_state));
    rebuilt.set_leg_state_path(path.clone());
    rebuilt.adopt_runtime_usage(&executor);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a threshold crossing already in flight through the rebuild must not wait for another streak"
    );
    drop(lock);
    super::park_writes_idle(&path).await;
    let written = llmux_types::LegStateFile::load(&path).unwrap();
    rebuilt.sync_leg_state(&written);
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn deleting_a_persisted_5xx_park_recovers_without_a_rebuild() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "the state file owns the persisted park once its row has committed"
    );
}

#[tokio::test]
async fn deleting_a_persisted_5xx_park_and_rebuilding_recovers_the_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let leg_state = llmux_types::LegStateFile::load(&path).unwrap();
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(leg_state));
    rebuilt.set_leg_state_path(path);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "the empty runtime-state file builds the replacement active"
    );
    rebuilt.adopt_runtime_usage(&executor);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "dropping the persisted park row is a manual recovery, not input to the streak carry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_new_threshold_after_a_file_release_check_is_not_cleared() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());

    // Start the threshold-crossing loopback request while the leg is active
    // and hold it after the upstream answer, before the outcome is counted.
    let parse_entered = Arc::new(std::sync::Barrier::new(2));
    let parse_resume = Arc::new(std::sync::Barrier::new(2));
    let hook_entered = Arc::clone(&parse_entered);
    let hook_resume = Arc::clone(&parse_resume);
    *adapter.on_parse.lock().unwrap() = Some(Box::new(move || {
        tokio::task::block_in_place(|| {
            hook_entered.wait();
            hook_resume.wait();
        });
    }));
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(service_unavailable());
    let executor = Arc::new(executor);
    let inflight_executor = Arc::clone(&executor);
    let inflight = tokio::spawn(async move { inflight_executor.execute(request()).await });
    let wait_entered = Arc::clone(&parse_entered);
    tokio::task::spawn_blocking(move || wait_entered.wait())
        .await
        .unwrap();

    // While that request is in flight, an earlier automatic park commits and
    // an operator removes its row. Other in-flight failures have already
    // brought the new streak to one below the threshold.
    let first_until = SystemTime::now() + Duration::from_secs(1800);
    executor.record_5xx_park("dep0", "upstream", first_until);
    assert!(executor.park_deployment("dep0", ParkReason::Server5xx, Some(first_until)));
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let recovered = llmux_types::LegStateFile::load(&path).unwrap();
    executor.bindings[0]
        .consecutive_5xx
        .store(FREE_5XX_PARK_AFTER - 1, Ordering::Relaxed);

    let entered = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    super::SERVER_5XX_RELEASE_TEST_GATE.lock().unwrap().push((
        path.clone(),
        "dep0".to_owned(),
        entered.clone(),
        resume.clone(),
    ));
    let release_executor = Arc::clone(&executor);
    let release_file = recovered.clone();
    let release = std::thread::spawn(move || release_executor.sync_leg_state(&release_file));
    let wait_release_entered = Arc::clone(&entered);
    tokio::task::spawn_blocking(move || wait_release_entered.wait())
        .await
        .unwrap();

    // Let the in-flight 5xx reach the threshold while the release decision
    // is paused before its clear. Its row registers before the memory park.
    let release_parse = Arc::clone(&parse_resume);
    tokio::task::spawn_blocking(move || release_parse.wait())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !super::server_5xx_write_pending(&path, "dep0") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let resume_release = Arc::clone(&resume);
    tokio::task::spawn_blocking(move || resume_release.wait())
        .await
        .unwrap();
    release.join().unwrap();
    assert!(inflight.await.unwrap().is_err());
    super::park_writes_idle(&path).await;
    super::SERVER_5XX_RELEASE_TEST_GATE
        .lock()
        .unwrap()
        .retain(|(gate_path, gate_id, _, _)| !(*gate_path == path && gate_id == "dep0"));

    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "a release decision taken before the newer threshold crossing must not clear it"
    );
}

#[tokio::test]
async fn a_retired_generations_poll_cannot_unpark_the_replacement() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());

    // A reload publishes the replacement while the server poller keeps the
    // retired executor it captured. The replacement then reaches the 5xx
    // threshold through the loopback upstream and its row commits.
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, None);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.set_leg_state_path(path.clone());
    rebuilt.adopt_runtime_usage(&executor);
    all_503(&mut rebuilt, &adapter).await;
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(file
        .leg("dep0")
        .is_some_and(|row| row.state == LegState::Parked));
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));

    // Applying that committed file on the retired generation may park the
    // retired generation itself, but it must not retract the shared outcome
    // before the serving replacement has applied the file.
    executor.sync_leg_state(&file);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a retired executor's poll must not unpark the serving replacement"
    );
}

#[tokio::test]
async fn a_shortened_committed_5xx_cooldown_ends_the_park_at_its_new_end() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));

    // The operator shortens the committed cooldown: its new end has already
    // passed when the poll applies it, while the original end has not.
    let shortened = SystemTime::now() - Duration::from_secs(1);
    llmux_types::LegStateFile::replace_locked(&path, |mut file| {
        for row in &mut file.leg {
            if row.id == "dep0" {
                row.parked_until = Some(shortened);
            }
        }
        (file, ())
    })
    .unwrap();
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a shortened committed cooldown ends the automatic park at its new end"
    );
}

#[tokio::test]
async fn a_reload_pointing_at_a_new_state_file_starts_the_5xx_channel_fresh() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first-leg-state.toml");
    executor.set_leg_state_path(first.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&first).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));

    // The reload points at another state file. None of the first file's
    // rows ever committed there, so that file can neither own nor release
    // the carried park: the replacement starts the channel fresh instead.
    let second = dir.path().join("second-leg-state.toml");
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, None);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.set_leg_state_path(second);
    rebuilt.adopt_runtime_usage(&executor);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "a state file the park never committed to cannot own or release it"
    );
}

#[tokio::test]
async fn a_retired_poll_applying_a_merged_manual_row_keeps_the_replacement_parked() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());

    // The replacement crosses the threshold and its reasonless row commits.
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, None);
    rebuilt.free_5xx_park = Duration::from_secs(3600);
    rebuilt.set_leg_state_path(path.clone());
    rebuilt.adopt_runtime_usage(&executor);
    all_503(&mut rebuilt, &adapter).await;
    super::park_writes_idle(&path).await;
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));

    // A longer manual park then merges with the automatic outcome on disk:
    // the row keeps the manual park's reason and later end.
    let manual_end = SystemTime::now() + Duration::from_secs(7200);
    llmux_types::LegStateFile::extend_park(
        &path,
        llmux_types::LegRow::parked(
            "dep0",
            ParkReason::Balance402,
            Some(manual_end),
            SystemTime::now(),
        ),
    )
    .unwrap();
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").unwrap();
    assert_eq!(row.park_reason(), Some(ParkReason::Balance402));

    // A poll captured on the retired executor applies that file. The manual
    // row parks the retired executor's own file slot, but it must not retract
    // the shared automatic outcome the serving replacement still uses.
    executor.sync_leg_state(&file);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a merged manual row must not unpark the serving replacement"
    );
}

#[tokio::test]
async fn a_shortened_merged_row_ends_the_automatic_park_at_its_new_end() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));

    // A longer manual park merges with the automatic outcome on disk, then
    // the operator shortens the merged row's end below the original
    // automatic deadline: its new end has already passed when the poll
    // applies it.
    let manual_end = SystemTime::now() + Duration::from_secs(7200);
    llmux_types::LegStateFile::extend_park(
        &path,
        llmux_types::LegRow::parked(
            "dep0",
            ParkReason::Balance402,
            Some(manual_end),
            SystemTime::now(),
        ),
    )
    .unwrap();
    let shortened = SystemTime::now() - Duration::from_secs(1);
    llmux_types::LegStateFile::replace_locked(&path, |mut file| {
        for row in &mut file.leg {
            if row.id == "dep0" {
                row.parked_until = Some(shortened);
            }
        }
        (file, ())
    })
    .unwrap();
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a shortened merged row ends the automatic park at its new end"
    );
}

#[tokio::test]
async fn a_rebuilt_free_ledger_still_enforces_its_cap() {
    let (executor, adapter, _server) = fixture_with_leg_state_full_billing_recheck(
        ledger_file(1_000, llmux_types::LedgerUnit::Tokens, 899),
        &[],
        [None; 3],
        [Billing::Free; 3],
        Duration::from_secs(3600),
    )
    .await;
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let leg_state = executor.leg_state_file.load().as_ref().clone();
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(leg_state));
    rebuilt.adopt_runtime_usage(&executor);
    let routed = rebuilt.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "the rebuilt executor's ledger must park the slot its own routing reads"
    );
}

#[tokio::test]
async fn a_budget_park_does_not_survive_an_executor_rebuild() {
    let (executor, adapter, _server) = free_leg_fixture().await;
    assert!(executor.park_deployment("dep0", ParkReason::Balance402, None));
    let mut rebuilt = rebuild_free_leg_executor(&executor, &adapter);
    rebuilt.adopt_runtime_usage(&executor);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "budget parks belong to their guard or ledger generation, not to the automatic 5xx carry"
    );
}

#[tokio::test]
async fn upstream_accounts_distinguish_static_credential_headers() {
    let (executor, _adapter, _server) = free_leg_fixture().await;
    let first = route_leg(0, "", "Bearer account-one", 10);
    let second = route_leg(0, "", "Bearer account-two", 10);
    let first_account = upstream_account(&first, &executor.bindings[0]);
    let second_account = upstream_account(&second, &executor.bindings[0]);
    assert!(
        !first_account.same_as(&second_account),
        "rotating a static credential header changes the upstream account"
    );
}

#[tokio::test]
async fn upstream_accounts_distinguish_organization_headers() {
    let (executor, _adapter, _server) = free_leg_fixture().await;
    let first = route_leg(0, "named", "org-one", 10);
    let second = route_leg(0, "named", "org-two", 10);
    let first_account = upstream_account(&first, &executor.bindings[0]);
    let second_account = upstream_account(&second, &executor.bindings[0]);
    assert!(
        !first_account.same_as(&second_account),
        "changing an organization header changes the upstream account"
    );
}

#[tokio::test]
async fn a_billed_leg_that_becomes_free_starts_a_fresh_5xx_streak() {
    let (mut billed, adapter, _credential, server) =
        fixture_with_restricted_routes([Billing::Billed; 3], |cfg, _| {
            cfg.models[0].deployments = vec![DeploymentIdx(0)].into();
        })
        .await;
    billed.free_5xx_park = Duration::from_secs(3600);
    let base_url = server.url();
    let (free_cfg, _unused_adapter, _unused_credential, _unused_server) =
        fixture_with_restricted_routes(
            [Billing::Free, Billing::Free, Billing::Billed],
            |cfg, _| {
                cfg.models[0].deployments = vec![DeploymentIdx(0)].into();
                for dep in cfg.deployments.iter_mut() {
                    dep.base_url = base_url.parse().unwrap();
                }
            },
        )
        .await;
    let mut free = rebuild_free_leg_executor(&free_cfg, &adapter);
    free.free_5xx_park = Duration::from_secs(3600);
    free.adopt_runtime_usage(&billed);
    for _ in 0..FREE_5XX_PARK_AFTER - 1 {
        one_503(&mut free, &adapter).await;
    }
    // A request already in flight through the reload fails on the retired,
    // still-billed generation. That old-generation outcome must not erase the
    // new free leg's own streak.
    one_503(&mut billed, &adapter).await;
    one_503(&mut free, &adapter).await;
    assert_eq!(
        free.leg_state("dep0"),
        Some(LegState::Parked),
        "the billed-to-free reload starts a fresh streak rather than sharing one outcome stream"
    );
}

#[tokio::test]
async fn a_free_leg_is_not_parked_before_the_5xx_threshold() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    // One below the threshold, then a success.
    let n = FREE_5XX_PARK_AFTER as usize - 1;
    assert_eq!(
        n_503_then_ok(&mut executor, &adapter, n).await,
        Arc::from("dep0")
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    super::park_writes_idle(&path).await;
    assert!(!path.exists(), "below the threshold no park row is written");
}

#[tokio::test]
async fn a_parked_free_leg_is_a_candidate_again_when_the_park_expires() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_millis(400);
    all_503(&mut executor, &adapter).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // Past the park the leg is a candidate again, by itself.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // And it takes the next request: the upstream is healthy again.
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
}

#[tokio::test]
async fn a_success_resets_the_consecutive_5xx_count_of_a_free_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    // Two in a row, a success, three times: without a success in between
    // the answers would reach the threshold and park the leg.
    let n = FREE_5XX_PARK_AFTER as usize - 1;
    for _ in 0..3 {
        assert_eq!(
            n_503_then_ok(&mut executor, &adapter, n).await,
            Arc::from("dep0")
        );
        assert_eq!(
            executor.leg_state("dep0"),
            Some(LegState::Active),
            "a success in between keeps the leg a candidate"
        );
    }
    // The threshold reached without a success in between does park it.
    all_503(&mut executor, &adapter).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_billed_leg_is_never_parked_for_consecutive_5xx() {
    // Billed legs keep today's behaviour: a 503 fails over, no park.
    let (mut executor, adapter, _credential, _server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0]), ("other", &[1, 2])],
        Default::default(),
    )
    .await;
    executor.free_5xx_park = Duration::from_secs(3600);
    for _ in 0..4 {
        all_503(&mut executor, &adapter).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

#[tokio::test]
async fn a_5xx_park_writes_a_parked_row_with_its_reason_and_end() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a park row for the parked leg");
    assert_eq!(row.state, LegState::Parked);
    assert!(row
        .parked_until
        .is_some_and(|until| until > SystemTime::now()));
    // The park is a reason the gateway keeps to itself: the file says
    // only "parked, until then", so a build whose `ParkReason` has no
    // `server_5xx` reads the same park (see
    // `a_5xx_park_row_loads_in_a_build_without_the_server_5xx_reason`).
    assert_eq!(row.reason, None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("server_5xx"),
        "the file must not name a reason an older build cannot parse: {text}"
    );
}

/// The rollback shape of a 5xx park: the leg is parked in memory with its
/// own reason, and the file carries no reason at all. An older binary
/// parks the leg until the same instant and releases it then, because a
/// build reads `state` and `parked_until` and nothing else to park.
#[tokio::test]
async fn a_5xx_park_row_loads_in_a_build_without_the_server_5xx_reason() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    let text = std::fs::read_to_string(&path).unwrap();

    // The row names no reason: a `reason` value is the one thing an older
    // build refuses the whole file for. (A build before this PR had no
    // `server_5xx` in `ParkReason`; the text must not carry it.)
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").unwrap();
    assert!(
        row.reason.is_none(),
        "a 5xx park row names no reason an older build cannot parse: {text}"
    );
    assert!(
        !text.contains("server_5xx"),
        "the file must not name a reason an older build cannot parse: {text}"
    );

    // This build reads the file back and parks the leg for the same time.
    assert_eq!(row.state, LegState::Parked);
    assert!(row
        .parked_until
        .is_some_and(|until| until > SystemTime::now()));
}

// --- A free leg whose model the upstream does not know is parked after
// --- three consecutive 404s --------------------------------------------
//
// Some providers answer a model they cannot serve with a plain HTTP 404
// and no `model_not_found` code, so the classifier files it as
// `ProviderRejected` and the leg keeps its place in routing while every
// request fails over from it. The incident this unit answers: the kilo.ai
// gateway answered the nemotron free id with
// `{"status":404,"title":"Not Found","detail":"Function '…': Not found for
// account '…'"}` from two unrelated accounts, while three other free
// models on the same key answered 200 at cost 0.
//
// The rule is the automatic 5xx park's shape with a different piece of
// evidence: consecutive 404 refusals on one free or included-capacity,
// non-catch-all leg park it (timed, self-healing). One 404, a 422, a
// billed leg, or a success in between parks nothing.

/// The 404 the kilo.ai gateway answered, as the classifier hands it to the
/// router: no `model_not_found` code, so `ProviderRejected`.
fn model_not_here() -> UpstreamError {
    UpstreamError::ProviderRejected {
        status: StatusCode::NOT_FOUND,
        body: Bytes::from_static(
            br#"{"status":404,"title":"Not Found","detail":"Function '8c5526a6-8d5f': Not found for account 'sxpm0VR-9d2e'"}"#,
        ),
    }
}

/// A provider-side refusal of the request's shape, not a missing model.
fn refused_shape() -> UpstreamError {
    UpstreamError::ProviderRejected {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        body: Bytes::from_static(br#"{"error":{"message":"request shape refused"}}"#),
    }
}

/// `dep0` and `dep1` both serve "model" and are both free: a request `dep0`
/// cannot serve fails over to `dep1`, so the buyer is served while `dep0`'s
/// streak grows.
async fn free_leg_model_not_here_fixture() -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    for idx in [0, 1] {
        cfg.deployments[idx].billing = Billing::Free;
        cfg.deployments[idx].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
    }
    (executor, adapter, server)
}

/// One request for "model" while `dep0` answers one queued refusal. The
/// request fails over to `dep1` and succeeds, so the answer is consumed by
/// `dep0` alone and the buyer's request is still served.
async fn one_refusal(executor: &mut Executor, adapter: &Arc<Adapter>, error: UpstreamError) {
    adapter.errors.lock().unwrap().push_back(error);
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep1",
        "the refusal of dep0 does not end the buyer's request"
    );
    assert!(
        adapter.errors.lock().unwrap().is_empty(),
        "dep0 answered the queued refusal"
    );
}

/// A request-level refusal the classifier files as `BadRequest`: terminal,
/// so the machine aborts the request instead of trying the next leg.
fn fatal_request_refusal() -> UpstreamError {
    UpstreamError::BadRequest {
        status: StatusCode::BAD_REQUEST,
        body: Bytes::from_static(br#"{"error":{"message":"bad input"}}"#),
    }
}

/// One request `dep0` ends with a fatal upstream answer (an HTTP 400 the
/// classifier calls `BadRequest`, or a context-length refusal): the request
/// stops there instead of failing over, so only the leg's own bookkeeping
/// changes.
async fn one_abort(executor: &mut Executor, adapter: &Arc<Adapter>, error: UpstreamError) {
    adapter.errors.lock().unwrap().push_back(error);
    let result = executor.execute(request()).await;
    assert!(
        matches!(result, Err(GatewayError::Client(_))),
        "a fatal upstream answer ends the request instead of failing over"
    );
    assert!(
        adapter.errors.lock().unwrap().is_empty(),
        "dep0 answered the fatal refusal"
    );
}

#[tokio::test]
async fn a_free_leg_is_parked_after_consecutive_model_not_here_404s() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    // Two 404s in a row: still a candidate.
    for _ in 0..2 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
        assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
        assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    }
    // The third in a row reaches the threshold and parks the leg.
    one_refusal(&mut executor, &adapter, model_not_here()).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the missing-model 404 that reaches the threshold parks the leg"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // The parked leg sends nothing: the next request goes straight to dep1.
    let before = adapter.calls.lock().unwrap().len();
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        before + 1,
        "the parked leg sent nothing"
    );
}

#[tokio::test]
async fn a_single_model_not_here_404_does_not_park_a_free_leg() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    one_refusal(&mut executor, &adapter, model_not_here()).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "one 404 refuses one request; it is not proof the model is gone"
    );
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // And the leg takes the next request: no park was installed.
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
}

#[tokio::test]
async fn a_success_resets_the_model_not_here_count_of_a_free_leg() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    // Two 404s, then a success on dep0, three times: without the success in
    // between the answers would reach the threshold.
    for _ in 0..3 {
        for _ in 0..2 {
            one_refusal(&mut executor, &adapter, model_not_here()).await;
        }
        assert_eq!(
            executor
                .execute(request())
                .await
                .unwrap()
                .deployment
                .as_ref(),
            "dep0"
        );
        assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    }
    // The threshold reached without a success in between does park it.
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_fatal_answer_between_model_not_here_404s_breaks_the_streak() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..2 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    // A 400 that ends the request is an answered attempt like a 404: it
    // breaks the run, so the 404 after it starts the streak again at one.
    one_abort(&mut executor, &adapter, fatal_request_refusal()).await;
    one_refusal(&mut executor, &adapter, model_not_here()).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "two 404s, a fatal 400 and one more 404 are not three consecutive 404s"
    );
    super::park_writes_idle(&path).await;
    assert!(
        !path.exists(),
        "a streak broken by a fatal answer writes no park row"
    );
    // The counter is broken, not gone: a fresh run of 404s still parks it.
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER - 1 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_build_that_never_reached_the_leg_does_not_break_the_streak() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER - 1 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    // A request this leg never received — its build fails here, before the
    // upstream is called — is not an upstream answer: the two 404s are still
    // consecutive upstream answers.
    adapter
        .build_errors
        .lock()
        .unwrap()
        .push_back(BuildError::InvalidRequest(
            http::Request::builder()
                .uri("http://[::1")
                .body(())
                .unwrap_err(),
        ));
    assert!(matches!(
        executor.execute(request()).await,
        Err(GatewayError::Internal)
    ));
    one_refusal(&mut executor, &adapter, model_not_here()).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "an unsent build failure is no reason to forget the refusals the leg answered"
    );
}

#[tokio::test]
async fn a_422_refusal_never_parks_a_free_leg() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..4 {
        one_refusal(&mut executor, &adapter, refused_shape()).await;
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a 422 refuses the request's shape, not the model: it never parks a leg"
    );
    super::park_writes_idle(&path).await;
    assert!(
        !path.exists(),
        "a refused request shape writes no park row: the model is not the problem"
    );
}

#[tokio::test]
async fn a_billed_leg_with_consecutive_model_not_here_404s_is_never_parked() {
    // Billed legs keep today's behaviour: the 404 fails over, no park.
    let (mut executor, adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..4 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    super::park_writes_idle(&path).await;
    assert!(!path.exists(), "a billed leg writes no park row");
}

#[tokio::test]
async fn a_catch_all_free_leg_with_model_not_here_404s_is_not_parked() {
    // A catch-all leg serves many models: one 404 does not close it.
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].upstream_model = Arc::from("*");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..4 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    super::park_writes_idle(&path).await;
    assert!(
        !path.exists(),
        "a catch-all leg's one missing model writes no park row"
    );
}

#[tokio::test]
async fn a_model_not_here_park_writes_a_reasonless_parked_row_with_an_end() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    assert!(
        path.exists(),
        "a missing-model park writes its row to the runtime leg state file"
    );
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .leg("dep0")
        .expect("a park row for the leg whose model the upstream does not know");
    assert_eq!(row.state, LegState::Parked);
    assert!(row
        .parked_until
        .is_some_and(|until| until > SystemTime::now()));
    assert_eq!(row.upstream_model.as_deref(), Some("upstream"));
    // The park is a reason the gateway keeps to itself: the file says only
    // "parked, until then", so a build whose `ParkReason` has no
    // `model_missing` reads the same park (the 5xx row's rule).
    assert_eq!(row.reason, None);
    assert_eq!(row.park_cause, None);
    assert_eq!(row.drift_cause, None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("model_missing"),
        "the file must not name a reason an older build cannot parse: {text}"
    );
}

/// A reload onto the same leg id with another `upstream_model` is another
/// upstream target: the retired target's automatic park must not follow it,
/// in the build that reads the file or in a poll of the same file.
#[tokio::test]
async fn a_corrected_upstream_model_does_not_inherit_the_old_targets_park() {
    let (mut old, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    old.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut old, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let parked_file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        parked_file
            .leg("dep0")
            .is_some_and(|row| row.state == LegState::Parked),
        "the retired model's park is in the file: {parked_file:?}"
    );

    // The operator corrects the leg's upstream model and reloads the server:
    // the same leg id and the same runtime leg state file, another target.
    let (mut corrected, corrected_adapter, _server) = free_leg_model_not_here_fixture().await;
    {
        let cfg = Arc::get_mut(&mut corrected.cfg).expect("the replacement owns its config");
        cfg.deployments[0].upstream_model = Arc::from("corrected-model");
    }
    let mut rebuilt =
        rebuild_executor_with_leg_state(&corrected, &corrected_adapter, Some(parked_file.clone()));
    rebuilt.set_leg_state_path(path.clone());
    rebuilt.adopt_runtime_usage(&old);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "a park that names the retired model is not the corrected leg's park"
    );
    assert!(rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // A poll of the same file reaches the same decision as the build.
    rebuilt.sync_leg_state(&parked_file);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "a poll must not park the corrected leg from the retired target's row"
    );
    // And the corrected leg serves the next request.
    assert_eq!(
        rebuilt
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
}

/// The missing-model park commits through the same state file as the 5xx
/// park, so a rebuild owes it the same confirmation: an operator who drops
/// the row is the recovery, and the in-memory deadline must not outlive it.
#[tokio::test]
async fn dropping_a_persisted_missing_model_park_and_rebuilding_recovers_the_leg() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let leg_state = llmux_types::LegStateFile::load(&path).unwrap();
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(leg_state));
    rebuilt.set_leg_state_path(path);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "the empty runtime-state file builds the replacement active"
    );
    rebuilt.adopt_runtime_usage(&executor);
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Active),
        "dropping the persisted missing-model park row is a manual recovery, not input to the streak carry"
    );
    assert!(rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(
        rebuilt
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
}

/// A reload that confirms the state file because another leg holds an
/// automatic park must reach the same decision as the build: the retired
/// model's row is not the corrected leg's park, even on the second reload.
#[tokio::test]
async fn a_later_reload_does_not_repark_a_corrected_leg() {
    let (mut old, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    old.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut old, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let parked_file = llmux_types::LegStateFile::load(&path).unwrap();

    // The first reload onto the corrected model keeps the retired row on
    // disk and parks nothing with it.
    let (mut corrected, corrected_adapter, _server) = free_leg_model_not_here_fixture().await;
    {
        let cfg = Arc::get_mut(&mut corrected.cfg).expect("the replacement owns its config");
        cfg.deployments[0].upstream_model = Arc::from("corrected-model");
    }
    let mut first =
        rebuild_executor_with_leg_state(&corrected, &corrected_adapter, Some(parked_file));
    first.set_leg_state_path(path.clone());
    first.adopt_runtime_usage(&old);
    assert_eq!(first.leg_state("dep0"), Some(LegState::Active));

    // Another leg earns a live automatic park, so the next reload confirms
    // the file again; the retired row is still there and still parks nothing.
    let until = SystemTime::now() + Duration::from_secs(3_600);
    first.record_5xx_park("dep1", "upstream", until);
    assert!(first.park_deployment("dep1", ParkReason::Server5xx, Some(until)));
    super::park_writes_idle(&path).await;
    let confirmed_file = llmux_types::LegStateFile::load(&path).unwrap();
    let mut second =
        rebuild_executor_with_leg_state(&first, &corrected_adapter, Some(confirmed_file));
    second.set_leg_state_path(path);
    second.adopt_runtime_usage(&first);
    assert_eq!(
        second.leg_state("dep0"),
        Some(LegState::Active),
        "a reload that confirms the file must not install a row that names the retired model"
    );
    assert!(second.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// A reasonless row with no end parks until its recovery signal, so a model
/// change must not read it as the retired target's timed park.
#[tokio::test]
async fn a_reasonless_park_without_an_end_survives_a_model_change() {
    let (mut corrected, adapter, _server) = free_leg_model_not_here_fixture().await;
    {
        let cfg = Arc::get_mut(&mut corrected.cfg).expect("the replacement owns its config");
        cfg.deployments[0].upstream_model = Arc::from("corrected-model");
    }
    let mut row =
        llmux_types::LegRow::parked("dep0", ParkReason::ModelMissing, None, SystemTime::now());
    row.reason = None;
    row.upstream_model = Some("retired-model".into());
    let file = llmux_types::LegStateFile {
        leg: vec![row],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let rebuilt = rebuild_executor_with_leg_state(&corrected, &adapter, Some(file));
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a reasonless row without an end is an indefinite park, not another model's timed one"
    );
    assert!(!rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

#[tokio::test]
async fn a_model_not_here_count_survives_an_executor_rebuild() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    for _ in 0..2 {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    let mut rebuilt = rebuild_free_leg_executor(&executor, &adapter);
    rebuilt.adopt_runtime_usage(&executor);
    one_refusal(&mut rebuilt, &adapter, model_not_here()).await;
    assert_eq!(
        rebuilt.leg_state("dep0"),
        Some(LegState::Parked),
        "a rebuild is not a success or another upstream outcome, so it must not reset the streak"
    );
}

#[tokio::test]
async fn deleting_a_persisted_model_not_here_park_recovers_without_a_rebuild() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "the state file owns the persisted park once its row has committed"
    );
}

#[tokio::test]
async fn a_model_not_here_park_expires_and_the_leg_is_a_candidate_again() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // Past the park the leg is a candidate again, by itself: nobody has to
    // delete a row or reload a config for the upstream to be tried again.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
}

/// A free leg that earns a second automatic missing-model park without
/// having answered one request in between is not given another window: the
/// leg state file says its last automatic park was never followed by a
/// success, so the second park is a quarantine that ends only on a real
/// success. The buyer listing and buyer routing lose the leg until that
/// success arrives.
#[tokio::test]
async fn a_repeated_model_not_here_park_with_no_success_between_is_quarantined() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    // The first park is the timed park this unit already had, and it ends by itself.
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let first = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        first
            .leg("dep0")
            .is_some_and(|row| row.parked_until.is_some()),
        "the first park is timed: {first:?}"
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // No request served the leg in between: the second park of the same model
    // is a repeat with no success between the two.
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a quarantine row for the leg");
    assert_eq!(row.state, LegState::Parked);
    assert!(
        row.parked_until.is_none(),
        "a repeated park names no end to wait for: {row:?}"
    );
    assert_eq!(row.reason, None, "the file still names no reason: {row:?}");
    assert_eq!(row.upstream_model.as_deref(), Some("upstream"));
    // Past the first park's window again the leg stays out: only a real
    // success ends a quarantine.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // A buyer request does not reach the quarantined leg.
    let before = adapter.calls.lock().unwrap().len();
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        before + 1,
        "the quarantined leg sent nothing"
    );
}

/// A real success between the two parks empties the repeat evidence, so the
/// next missing-model park is the timed park this unit already had: the rule
/// is "no success since the last automatic park", not "parked twice ever".
#[tokio::test]
async fn a_success_between_two_model_not_here_parks_leaves_the_second_park_timed() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    // The window is over and the leg takes a request: a real success.
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
    super::park_writes_idle(&path).await;
    // The same 404 streak again, now with a success behind it.
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the second park writes a row");
    assert!(!row.quarantine, "a success since the last park: {row:?}");
    assert!(
        row.parked_until.is_some(),
        "the second park is timed again: {row:?}"
    );
}

/// A quarantine is a park buyers cannot see past, but the probe that can
/// prove the leg alive still reaches it. One real success on the probe's
/// request ends the quarantine, and the file row the restart would read
/// goes with it.
#[tokio::test]
async fn a_probe_reaches_a_quarantined_leg_and_its_success_releases_it() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // A buyer request routes around the quarantined leg and sends it nothing.
    let before = adapter.calls.lock().unwrap().len();
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        before + 1,
        "the quarantined leg sent nothing"
    );
    // The probe view is the one exemption: it reaches the leg and succeeds.
    let probe = GatewayRequest {
        probe: true,
        ..request()
    };
    assert_eq!(
        executor.execute(probe).await.unwrap().deployment.as_ref(),
        "dep0",
        "the probe is what produces the success that releases the quarantine"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    super::park_writes_idle(&path).await;
    assert!(
        llmux_types::LegStateFile::load(&path)
            .unwrap()
            .leg("dep0")
            .is_none(),
        "the release drops the automatic row a restart would rebuild the quarantine from"
    );
}

/// A recovery ends the park, not the provider's free-offer deadline. The
/// discovery overlay's row is the only record of when this leg stops being
/// free, and a row that also parks the leg must not take that deadline with
/// it: after the release, the next poll publishes the leg without it and the
/// route it should have closed at that instant stays open.
#[tokio::test]
async fn a_recovered_quarantine_keeps_the_providers_free_offer_deadline() {
    let (mut executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    let deadline = SystemTime::now() + Duration::from_secs(3600);
    let mut row = llmux_types::LegRow::quarantined("dep0", "upstream", SystemTime::now());
    row.free_until = Some(deadline);
    std::fs::write(
        &path,
        llmux_types::LegStateFile {
            leg: vec![row],
            ..Default::default()
        }
        .to_toml(),
    )
    .unwrap();
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // One real success on the probe is the release.
    assert_eq!(
        executor
            .execute(GatewayRequest {
                probe: true,
                ..request()
            })
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep0"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    super::park_writes_idle(&path).await;
    // The row the next poll reads is still the same leg and still carries the
    // deadline the provider recorded.
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .leg("dep0")
        .cloned()
        .expect("the deadline keeps a row of its own");
    assert_eq!(row.state, LegState::Active, "{row:?}");
    assert_eq!(row.free_until, Some(deadline), "{row:?}");
    assert!(row.park_reason().is_none(), "{row:?}");
    // What the release must not do is take the deadline away: the next poll
    // applies this file with the row and its deadline intact, and routing
    // reads the same instant from it. Where that instant closes the route is
    // the expiry rule's own test, not this finding's.
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_expiry(&executor.cfg.deployments[0]),
        Some(deadline),
        "routing reads the deadline the provider recorded"
    );
}

/// A quarantine names no end a client could wait for: the only recovery is a
/// success the health sweep has to produce, and no buyer can schedule that.
/// Its untimed park is a ten-year instant internally, and handing that to a
/// client as `Retry-After` is an instruction to stop calling the model.
#[tokio::test]
async fn a_quarantine_alone_gives_the_buyer_no_retry_after_hint() {
    let (executor, _, _, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow::quarantined(
            "dep0",
            "upstream",
            SystemTime::now(),
        )],
        ..Default::default()
    };
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    let Err(GatewayError::AllCandidatesExhausted { retry_after, .. }) =
        executor.execute(request()).await
    else {
        panic!("the only leg is quarantined")
    };
    assert_eq!(
        retry_after, None,
        "no time-based recovery exists for quarantine: {retry_after:?}"
    );
}

/// The sweep's request is the only traffic a quarantined leg can answer, and
/// the day's own order can put a healthy sibling of the same model ahead of
/// it: a leg whose offer lapses today drains first. The probe's success then
/// lands on the sibling, the quarantined leg answers nothing, and no run
/// produces the success that would end its quarantine. A probe is for the leg
/// buyers cannot reach, so it is tried before the ones already serving.
#[tokio::test]
async fn a_probe_tries_the_quarantined_leg_before_a_healthy_sibling() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        // The sibling's free offer lapses within the day, which is the case
        // the day's order drains first.
        cfg.deployments[1].free_until = Some(SystemTime::now() + Duration::from_secs(3600));
    }
    // Buyers keep reaching the sibling, as they must.
    let before = adapter.calls.lock().unwrap().len();
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(adapter.calls.lock().unwrap().len(), before + 1);
    // The sweep is for the leg buyers cannot reach.
    let routed = executor
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep0",
        "the probe exists to prove the quarantined leg alive"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

/// A quarantine ends on a success and on nothing else. The re-check park a
/// free-tier 402 writes is a park of its own, and it must not stand in for
/// the missing success: the marker stays, buyers stay out, and the probe is
/// the only traffic the refusal's own window gates.
#[tokio::test]
async fn a_free_tier_402_on_a_probe_does_not_lift_the_quarantine() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    executor.ledger_recheck = Duration::from_millis(100);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::from_static(
                br#"{"error":{"code":400,"message":"..._free_tier_input_token_count, limit: 0"}}"#,
            ),
        });
    let routed = executor
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep1",
        "the probe's own refusal moves to the sibling"
    );
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the refusal writes a row");
    assert!(
        row.quarantine,
        "a refusal is not the success that ends a quarantine: {row:?}"
    );
    assert!(
        row.parked_until.is_some(),
        "the refusal keeps its own end: {row:?}"
    );
    // The re-check window lapses and the next poll applies the file.
    tokio::time::sleep(Duration::from_millis(200)).await;
    executor.sync_leg_state(&llmux_types::LegStateFile::load(&path).unwrap());
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "no request has succeeded on this leg"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// A quarantine row that also carries the refused probe's own end is still
/// this rule's row: the refusal merged onto the marker, it is not a person's
/// decision. A success on its target therefore takes the row with it. A row
/// no success can drop would rebuild the quarantine at the next poll and hide
/// a healthy leg from every buyer for good.
#[tokio::test]
async fn a_probe_success_releases_a_quarantine_that_carries_a_refusal_deadline() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    executor.ledger_recheck = Duration::from_millis(100);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // The probe meets a free-tier refusal: the marker stays, and the refusal
    // merged onto it states when the probe may try again.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::BalanceSpent {
            subscription_only: false,
            body: Bytes::from_static(
                br#"{"error":{"code":400,"message":"..._free_tier_input_token_count, limit: 0"}}"#,
            ),
        });
    let routed = executor
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    super::park_writes_idle(&path).await;
    {
        let row = llmux_types::LegStateFile::load(&path)
            .unwrap()
            .leg("dep0")
            .cloned()
            .expect("the refusal writes a row");
        assert!(row.quarantine, "{row:?}");
        assert!(
            row.park_reason().is_some(),
            "the refusal names its own family on the marker row: {row:?}"
        );
    }
    // The refused window lapses, and the probe answers: that success is the
    // release, marker and refused row alike.
    tokio::time::sleep(Duration::from_millis(200)).await;
    executor.sync_leg_state(&llmux_types::LegStateFile::load(&path).unwrap());
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let routed = executor
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep0",
        "the probe produces the success that ends the quarantine"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        file.leg
            .iter()
            .all(|row| row.id != "dep0" || row.state != LegState::Parked),
        "a success on the target drops the row it answers: {file:?}"
    );
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "the next poll does not rebuild the quarantine"
    );
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// The release ends the marker, not a park another fact wrote on it. A scan
/// records the price restriction on the row the marker is on, and its
/// recovery is the price returning to zero, not a request that served: a
/// probe success that lands before the gateway polls that record must not
/// take it away, or free-only routing admits a model the catalog reports as
/// priced.
#[tokio::test]
async fn a_probe_success_keeps_the_price_park_the_scan_wrote_on_the_marker() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    let marker = llmux_types::LegRow::quarantined("dep0", "upstream", SystemTime::now());
    std::fs::write(
        &path,
        llmux_types::LegStateFile {
            leg: vec![marker.clone()],
            ..Default::default()
        }
        .to_toml(),
    )
    .unwrap();
    let loaded = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&loaded);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // The scan's write: the same target, the marker kept, the price park with
    // its own signal (no end) merged onto the row. The gateway has not polled
    // it yet, so its running state is still the marker alone.
    let mut priced = marker;
    priced.reason = Some(ParkReason::PaidNow);
    priced.parked_until = None;
    std::fs::write(
        &path,
        llmux_types::LegStateFile {
            leg: vec![priced],
            ..Default::default()
        }
        .to_toml(),
    )
    .unwrap();
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let routed = executor
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep0",
        "the probe reaches the marked leg"
    );
    super::park_writes_idle(&path).await;
    // The success answers the marker; the price park waits for its own
    // signal and stays on the row.
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .leg("dep0")
        .cloned()
        .expect("the price park survives the success");
    assert_eq!(row.state, LegState::Parked, "{row:?}");
    assert_eq!(row.park_reason(), Some(ParkReason::PaidNow), "{row:?}");
    assert!(
        !row.quarantine,
        "the marker the success answers is gone: {row:?}"
    );
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the price park still parks the leg"
    );
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// A restart reads the same two facts a poll applies: the marker parks buyers
/// until a success, and the refused probe's own end gates the probe alone.
/// Putting that end into the marker's slot would open the buyers' block
/// without a success, and would let the probe through before the refusal's
/// window it was given.
#[tokio::test]
async fn a_restart_keeps_a_refused_probes_window_on_a_quarantined_leg() {
    let (executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let window = SystemTime::now() + Duration::from_secs(600);
    let mut row = llmux_types::LegRow::quarantined("dep0", "upstream", SystemTime::now());
    row.reason = Some(ParkReason::FreeTierRefused);
    row.parked_until = Some(window);
    let file = llmux_types::LegStateFile {
        leg: vec![row],
        ..Default::default()
    };
    let rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(file));
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));
    *adapter.complete_body.lock().unwrap() = Some(usage_body(1));
    let before = adapter.calls.lock().unwrap().len();
    let routed = rebuilt
        .execute(GatewayRequest {
            probe: true,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep1",
        "the refused probe's window still gates the probe after a restart"
    );
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        before + 1,
        "the quarantined leg sent nothing"
    );
}

/// The repeat evidence is one upstream model's. A leg the file quarantines
/// under a model it no longer sends is a corrected leg, and the correction
/// is the recovery; the same row under the model it does send still parks.
#[tokio::test]
async fn a_quarantine_row_does_not_apply_to_a_corrected_upstream_model() {
    let (mut executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    let write = |model: &str| {
        std::fs::write(
            &path,
            llmux_types::LegStateFile {
                leg: vec![llmux_types::LegRow::quarantined(
                    "dep0",
                    model,
                    SystemTime::now(),
                )],
                ..Default::default()
            }
            .to_toml(),
        )
        .unwrap();
    };
    write("retired-model");
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // The same row under the leg's own model parks it.
    write("upstream");
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// A run of 5xx is another cause, and the repeat evidence is written only
/// for the missing-model family: a 5xx park whose window is long over does
/// not make the next missing-model park a quarantine.
#[tokio::test]
async fn a_5xx_park_does_not_make_the_next_model_not_here_park_a_quarantine() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    let until = SystemTime::now() + Duration::from_millis(20);
    assert!(executor.park_deployment("dep0", ParkReason::Server5xx, Some(until)));
    tokio::time::sleep(Duration::from_millis(40)).await;
    let repeats = executor.automatic_park_repeats(&executor.cfg.deployments[0], SystemTime::now());
    assert!(
        !repeats,
        "a 5xx park is not the missing-model family's evidence"
    );
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the first missing-model park writes a row");
    assert!(!row.quarantine, "{row:?}");
    assert!(
        row.parked_until.is_some(),
        "the first missing-model park is timed: {row:?}"
    );
}

/// The default poll reads a leg's row every minute, so the file is the
/// normal path, not a corner: both automatic families write the same
/// reasonless timed row there. A 5xx park read back from the file must not
/// count as the missing-model family's evidence, or the next group of plain
/// 404s would quarantine a live leg whose only fault was one transient
/// upstream failure.
#[tokio::test]
async fn a_5xx_park_read_from_the_file_does_not_make_the_next_model_not_here_park_a_quarantine() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    executor.free_5xx_park = Duration::from_millis(30);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    all_503(&mut executor, &adapter).await;
    super::park_writes_idle(&path).await;
    let written = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the 5xx park writes a row");
    assert_eq!(
        written.reason, None,
        "the automatic park names no reason: {written:?}"
    );
    assert!(written.parked_until.is_some(), "{written:?}");
    // A poll applies that row: this is now the leg's last automatic park, as
    // the file tells it.
    executor.sync_leg_state(&llmux_types::LegStateFile::load(&path).unwrap());
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the missing-model park writes a row");
    assert!(
        !row.quarantine,
        "a 5xx park is not this family's evidence: {row:?}"
    );
    assert!(
        row.parked_until.is_some(),
        "the first missing-model park is timed: {row:?}"
    );
}

/// The family marker survives the file, so the rule holds across the poll
/// that reads every leg's row each minute: a timed missing-model park read
/// back from it is this family's evidence, and the next group of the same
/// plain 404s quarantines the leg with no success between the two.
#[tokio::test]
async fn a_model_missing_park_read_from_the_file_still_makes_the_next_one_a_quarantine() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let written = llmux_types::LegStateFile::load(&path).unwrap();
    let row = written.leg("dep0").cloned().expect("the park writes a row");
    assert!(row.missing_model_park, "the row names its family: {row:?}");
    assert!(row.parked_until.is_some(), "{row:?}");
    assert!(!row.quarantine, "{row:?}");
    executor.sync_leg_state(&llmux_types::LegStateFile::load(&path).unwrap());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the repeat writes a row");
    assert!(row.quarantine, "{row:?}");
    assert_eq!(
        row.parked_until, None,
        "a repeat names no end to wait for: {row:?}"
    );
}

/// A free-billed leg whose calls spend the balance is not free capacity, and
/// a fixed window is what PR #397 gives a paying buyer of such a model. It
/// keeps that window, and only the open-ended quarantine is refused: an
/// untimed hold is a verdict about a leg the configuration already flags as
/// mis-billed, and traffic evidence is not what should decide it forever.
#[tokio::test]
async fn a_free_leg_that_spends_the_balance_keeps_its_timed_park_and_is_never_quarantined() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].balance_consuming = true;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the fixed window PR #397 had for this class"
    );
    super::park_writes_idle(&path).await;
    let first = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the park writes a row");
    assert!(first.parked_until.is_some(), "{first:?}");
    assert!(!first.quarantine, "{first:?}");
    // The window ends and the same plain 404s come again: a repeat of the
    // timed park, never an open end.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    super::park_writes_idle(&path).await;
    let row = llmux_types::LegStateFile::load(&path)
        .unwrap()
        .leg("dep0")
        .cloned()
        .expect("the repeat writes a row");
    assert!(
        !row.quarantine,
        "a leg that spends the balance is never quarantined: {row:?}"
    );
    assert!(row.parked_until.is_some(), "{row:?}");
}

/// The counter this rule reads is fed by one answer shape only: a plain
/// 404 from the provider. An explicit model_not_found, a 410 and a
/// catch-all leg are outside it, and a billed leg is outside its billing
/// gate, so none of them can ever end in a quarantine row.
#[tokio::test]
async fn a_quarantine_is_not_written_for_5xx_410_model_not_found_billed_or_catch_all() {
    let missing = FREE_MODEL_MISSING_PARK_AFTER;
    let plain_404 = || {
        Err(GatewayError::Client(UpstreamError::ProviderRejected {
            status: http::StatusCode::NOT_FOUND,
            body: Bytes::new(),
        }))
    };
    let gone = || {
        Err(GatewayError::Client(UpstreamError::ProviderRejected {
            status: http::StatusCode::GONE,
            body: Bytes::new(),
        }))
    };
    let not_found = || {
        Err(GatewayError::Client(UpstreamError::ModelNotFound {
            status: http::StatusCode::NOT_FOUND,
            body: Bytes::new(),
        }))
    };
    // A free leg, no catch-all: the 410 and the explicit model_not_found
    // are the controls. Both are refused more times than the park needs.
    let (executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
    for _ in 0..(missing + 2) {
        executor.count_model_missing(&executor.cfg.deployments[0], &executor.bindings[0], &gone());
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active), "a 410");
    for _ in 0..(missing + 2) {
        executor.count_model_missing(
            &executor.cfg.deployments[0],
            &executor.bindings[0],
            &not_found(),
        );
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "an explicit model_not_found keeps its own park"
    );
    for _ in 0..(missing + 2) {
        executor.count_model_missing(
            &executor.cfg.deployments[0],
            &executor.bindings[0],
            &plain_404(),
        );
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the control: the plain 404 is the one shape that parks"
    );

    // A billed leg and a leg that spends a shared balance are not free
    // capacity: the same plain 404s park neither.
    for spend_balance in [false, true] {
        let (mut executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
        {
            let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
            cfg.deployments[0].billing = Billing::Billed;
            cfg.deployments[0].balance_consuming = spend_balance;
        }
        for _ in 0..(missing + 2) {
            executor.count_model_missing(
                &executor.cfg.deployments[0],
                &executor.bindings[0],
                &plain_404(),
            );
        }
        assert_eq!(
            executor.leg_state("dep0"),
            Some(LegState::Active),
            "billing={:?} balance_consuming={spend_balance}",
            Billing::Billed
        );
    }

    // A catch-all leg serves many models: one model it cannot serve is not
    // the leg being dead.
    let (mut executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].upstream_model = "*".into();
    }
    for _ in 0..(missing + 2) {
        executor.count_model_missing(
            &executor.cfg.deployments[0],
            &executor.bindings[0],
            &plain_404(),
        );
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a catch-all"
    );
}

/// A reasonless row with no end and no marker is an operator's decision
/// about the leg, not one target's automatic park: a leg reloaded onto
/// another upstream model stays parked, exactly as every build before this
/// one read it. The quarantine marker is what makes the model the scope.
#[tokio::test]
async fn a_reasonless_untimed_row_without_the_marker_still_survives_a_model_change() {
    let (mut executor, _adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    std::fs::write(
        &path,
        llmux_types::LegStateFile {
            leg: vec![llmux_types::LegRow {
                id: "dep0".into(),
                state: LegState::Parked,
                reason: None,
                park_cause: None,
                drift_cause: None,
                parked_until: None,
                free_until: None,
                free_until_source: None,
                upstream_model: Some("retired-model".into()),
                credential: None,
                quarantine: false,
                missing_model_park: false,
                observed_at: SystemTime::now(),
            }],
            ..Default::default()
        }
        .to_toml(),
    )
    .unwrap();
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&file);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "an untimed operator park is not scoped to a model"
    );
}

/// A leg state file that cannot be read or written is no evidence at all.
/// The first park stays the timed park, so it still ends by itself: an
/// unreadable file never turns one park into a quarantine.
#[tokio::test]
async fn an_unreadable_leg_state_file_keeps_the_first_park_timed() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    executor.free_model_missing_park = Duration::from_millis(400);
    let dir = tempfile::tempdir().unwrap();
    // A directory at the file's path: every read and write fails.
    let path = dir.path().join("llmux-leg-state.toml");
    std::fs::create_dir(&path).unwrap();
    executor.set_leg_state_path(path.clone());
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "the timed window ended the park; nothing made it a quarantine"
    );
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// The catalog overlay registers a free leg at runtime from the provider's
/// own list, so there is no config row for an operator to expire. When that
/// leg answers the same plain 404 for a model the aggregator has stopped
/// serving (the kilo nemotron case, whose leg came from the overlay), the
/// park must reach it anyway, and the row it writes must re-park the same
/// catalog id on the rebuild that registers it again.
#[tokio::test]
async fn a_catalog_overlay_free_leg_is_parked_and_the_rebuild_keeps_it_parked() {
    let (mut executor, adapter, _server) = free_leg_model_not_here_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.discovered_legs = Box::new([Arc::from("dep0")]);
    }
    for _ in 0..FREE_MODEL_MISSING_PARK_AFTER {
        one_refusal(&mut executor, &adapter, model_not_here()).await;
    }
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        file.leg("dep0")
            .is_some_and(|row| row.state == LegState::Parked),
        "a discovered leg's park is persisted under its catalog id: {file:?}"
    );
    // The rebuild reads the file the way the server starts: the rediscovered
    // leg comes back parked, so routing and the free-only buyer listing skip
    // it without a per-incident config edit.
    let rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(file));
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));
    assert!(!rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

// --- A free leg whose model is gone upstream is parked -----------------
//
// A provider that retired a model answers HTTP 410 with an RFC 7807 body
// ("has reached its end of life"). The buyer's request is not malformed and
// the credential is fine: the leg is incompatible with the model and the
// request fails over. The leg must also stop being a candidate without an
// operator watching a failing route, so a free or included-capacity
// deployment is recorded `gone` in the runtime leg state file. A catch-all
// leg (`upstream_model = "*"`) is not parked: only the model the adapter
// resolved is gone, and the row is keyed by the leg alone.

/// The answer NVIDIA gave for the retired `mistralai/mistral-large-4-1t-a52b`
/// on 2026-12-16, as the classifier hands it to the router.
fn model_gone() -> UpstreamError {
    UpstreamError::ModelNotFound {
        status: StatusCode::GONE,
        body: Bytes::from_static(
            br#"{"type":"about:blank","title":"Gone","status":410,"detail":"The model has reached its end of life and is no longer available."}"#,
        ),
    }
}

/// `dep0` and `dep1` both serve "model" and are both free: a request the
/// first one cannot serve fails over to the second.
async fn free_leg_gone_fixture() -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    for idx in [0, 1] {
        cfg.deployments[idx].billing = Billing::Free;
        cfg.deployments[idx].quota = llmux_types::QuotaSpec {
            fixed: vec![llmux_types::FixedWindowSpec {
                unit: llmux_types::FixedUnit::Tokens,
                max: 1_000_000,
                span_secs: 86_400,
                anchor: SystemTime::UNIX_EPOCH,
                price: None,
            }],
            ..Default::default()
        };
    }
    (executor, adapter, server)
}

#[tokio::test]
async fn a_free_leg_whose_model_is_gone_fails_over_and_is_parked() {
    let (mut executor, adapter, _server) = free_leg_gone_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.errors.lock().unwrap().push_back(model_gone());
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep1",
        "the request is served, not ended by the dead leg"
    );
    assert!(
        adapter.errors.lock().unwrap().is_empty(),
        "dep0 answered the gone model"
    );
    // The park takes effect in memory at once: no reload or poll is needed
    // before the next request stops considering this leg.
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .leg("dep0")
        .expect("a park row for the leg whose model is gone");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(
        row.reason,
        Some(ParkReason::Gone),
        "the row names the model gone"
    );
    assert_eq!(row.parked_until, None, "only a catalog relist revives it");
    assert_eq!(row.upstream_model.as_deref(), Some("upstream"));
    // The file row is what routing reads: it is applied at startup or by the
    // next poll, and the leg leaves the candidate set from then on.
    executor.sync_leg_state(&file);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    let before = adapter.calls.lock().unwrap().len();
    assert_eq!(
        executor
            .execute(request())
            .await
            .unwrap()
            .deployment
            .as_ref(),
        "dep1"
    );
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        before + 1,
        "the parked leg sent nothing"
    );
}

#[tokio::test]
async fn a_billed_leg_whose_model_is_gone_fails_over_without_a_park() {
    // A billed leg keeps today's behaviour: the 410 fails over and is not
    // a park, because the operator may serve that model elsewhere.
    let (mut executor, adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.errors.lock().unwrap().push_back(model_gone());
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    super::park_writes_idle(&path).await;
    assert!(!path.exists(), "a billed leg writes no park row");
}

#[tokio::test]
async fn a_catch_all_free_leg_whose_one_model_is_gone_is_not_parked() {
    let (mut executor, adapter, _server) = free_leg_gone_fixture().await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[0].upstream_model = Arc::from("*");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.errors.lock().unwrap().push_back(model_gone());
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        file.leg("dep0").is_none(),
        "one model's end does not close a catch-all leg: {file:?}"
    );
}

/// A catalog relist is the gone park's recovery signal: when the provider
/// stops listing the retired model, its row leaves the leg state file and
/// the next poll makes the leg a candidate again, with no restart and no
/// reload. That only works if the runtime park lives in the slot a poll
/// clears, so with every other candidate parked by hand the revived leg is
/// the one that serves.
#[tokio::test]
async fn a_catalog_relist_revives_a_leg_parked_because_its_model_is_gone() {
    let (mut executor, adapter, _server) = free_leg_gone_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.errors.lock().unwrap().push_back(model_gone());
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "the dead leg leaves the candidate set at once"
    );
    super::park_writes_idle(&path).await;
    assert!(
        llmux_types::LegStateFile::load(&path)
            .unwrap()
            .leg("dep0")
            .is_some_and(|row| row.reason == Some(ParkReason::Gone)),
        "the 410 wrote the gone row"
    );
    // The relist no longer lists the retired model, so its row leaves the
    // file; this is the recovery signal the row names.
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let relisted = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&relisted);
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a relist revives a gone park with no restart"
    );
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the revived leg is a candidate again"
    );
    // The other candidate is parked by hand, so the request can only be
    // served by the revived leg: a park no relist clears ends it here.
    assert!(executor.park_deployment("dep1", ParkReason::Manual, None));
    let next = executor.execute(request()).await.unwrap();
    assert_eq!(next.deployment.as_ref(), "dep0");
}

// --- A free leg whose answer names another model is parked ---------------
//
// A free leg is registered against one upstream model id (its alias). When
// a successful answer reports a different model, the alias now serves
// something else: the leg parks fail-closed until an operator reviews it,
// and the buyer still gets that answer. Only a readable report counts:
// an absent, empty, non-string or unparseable model parks nothing, and the
// answer that names the registered model (exactly, vendor-qualified, or
// with the `:free` price suffix) keeps the leg active. Billed legs and
// catch-alls (`upstream_model = "*"`) are not judged. The tests assert the
// behaviour and the file's wire text, never the new reason's Rust name.

/// One complete answer that reports `model`, so each request answers with
/// the same body an upstream would return.
fn answer_reporting_model(model: &str) -> Bytes {
    Bytes::from(format!(
        r#"{{"model":"{model}","choices":[{{"message":{{"content":"hi"}}}}]}}"#
    ))
}

/// A request for one canonical model, the rest as `request()`.
fn request_for(model: &str) -> GatewayRequest {
    GatewayRequest {
        model: model.into(),
        ..request()
    }
}

/// One canonical model served by `dep0` under `upstream`, with a stated
/// allowance so a request routes to that free leg. The upstream answer is
/// the test's.
async fn free_leg_registered_as(
    canonical: &str,
    upstream: &str,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[(canonical, &[0])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.deployments[0].billing = Billing::Free;
    cfg.deployments[0].quota = stated_free_allowance();
    cfg.deployments[0].upstream_model = upstream.into();
    (executor, adapter, server)
}

/// One day of a million free tokens: a stated allowance, so a request
/// routes to the free leg and its quota does not skip it.
fn stated_free_allowance() -> llmux_types::QuotaSpec {
    llmux_types::QuotaSpec {
        fixed: vec![llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Tokens,
            max: 1_000_000,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        }],
        ..Default::default()
    }
}

/// The same free leg, registered the way the free-catalog overlay does: the
/// `upstream` is the catalog's `free_alias`, and the leg is marked discovered
/// so the drift check learns the name its own answers report instead of
/// judging the alias.
async fn free_leg_discovered_as(
    canonical: &str,
    upstream: &str,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, server) = free_leg_registered_as(canonical, upstream).await;
    let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
    cfg.discovered_legs = Box::new([Arc::from("dep0")]);
    (executor, adapter, server)
}

/// The same discovered free leg as `free_leg_discovered_as`, built from a
/// leg state path the way the server starts, and handing back the adapter
/// so an answer can be set: `dep0` alone serves the canonical `model`.
async fn discovered_free_leg_from_state_file(
    path: std::path::PathBuf,
    upstream: &str,
) -> (Executor, Arc<Adapter>, llmux_testkit::TestServer) {
    let (mut executor, adapter, _credential, server) = fixture_with_models(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0])],
        Default::default(),
    )
    .await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.server.leg_state_path = Some(path);
        cfg.deployments[0].billing = Billing::Free;
        cfg.deployments[0].quota = stated_free_allowance();
        cfg.deployments[0].upstream_model = upstream.into();
        cfg.discovered_legs = Box::new([Arc::from("dep0")]);
    }
    let cfg = executor.cfg.clone();
    let mut registry = ProviderRegistry::default();
    let adapter_port: Arc<dyn llmux_types::ProviderAdapter> = adapter.clone();
    registry.register(adapter_port);
    let credentials = test_credentials();
    let executor =
        Executor::with_leg_state(cfg, &registry, &credentials, None, None, None).unwrap();
    (executor, adapter, server)
}

/// One successful answer that reports `reported` for the free leg registered
/// as `upstream` leaves it active and writes no row.
async fn one_free_answer_named(canonical: &str, upstream: &str, reported: &str) {
    let (mut executor, adapter, _server) = free_leg_registered_as(canonical, upstream).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model(reported));
    executor.execute(request_for(canonical)).await.unwrap();
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "{reported} names the registered {upstream}"
    );
    super::park_writes_idle(&path).await;
    assert!(
        !path.exists(),
        "{reported} writes no park row for {upstream}"
    );
}

/// The judgement reuses the config's canonical-model identity rules
/// (`normalized_tokens`, `model_identity_conflict`, `variant_substitution_pair`)
/// instead of a second comparison: another case, a `-fast` serving variant,
/// the vendor-qualified and `:free` forms, and the approved eco pair in either
/// direction all name one model; a different version, family or opaque name
/// is a different one.
#[test]
fn the_canonical_model_identity_rules_judge_a_reported_model() {
    for (registered, reported) in [
        ("deepseek-v4.1-flash", "DeepSeek-V4.1-Flash"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash-fast"),
        ("deepseek-v4.1-flash", "vendor/deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash:free"),
        ("deepseek-v4.1-flash-eco", "deepseek-v4.1-flash"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-flash-eco"),
        ("deepseek-v4.1-flash-eco", "deepseek-v4-flash"),
    ] {
        assert!(
            names_registered_model(registered, reported),
            "{registered} and {reported} are one model"
        );
    }
    for (registered, reported) in [
        ("deepseek-v4.1-flash", "DeepSeek-V4.2-Flash"),
        ("deepseek-v4.1-flash", "deepseek-v4.1-pro"),
        ("deepseek-v4.1-flash", "another-model"),
        ("upstream", "other"),
        ("upstream", "upstream-pro"),
    ] {
        assert!(
            !names_registered_model(registered, reported),
            "{registered} and {reported} differ"
        );
    }
}

/// A successful answer that reports the registered model in another case is
/// the same model: the config's identity normalization lowercases it.
#[tokio::test]
async fn a_reported_canonical_model_in_another_case_keeps_the_free_leg() {
    one_free_answer_named(
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash",
        "DeepSeek-V4.1-Flash",
    )
    .await;
}

/// A successful answer that reports a `-fast` serving variant of the
/// registered model is the same model: the config treats `-fast` as a
/// serving variant of the same name, not another model.
#[tokio::test]
async fn a_reported_serving_variant_of_the_canonical_model_keeps_the_free_leg() {
    one_free_answer_named(
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-fast",
    )
    .await;
}

/// The chain main merges in: a free eco leg (`deepseek-v4.1-flash-eco`)
/// answers with its own id, main's `restore_response_model` rewrites the
/// response `model` to the requested SKU (`deepseek-v4.1-flash`), and the
/// drift hook judges that rewritten value. The approved eco pair is one
/// model, so a success must not park the leg.
#[tokio::test]
async fn an_eco_canonical_answer_restored_to_the_request_sku_keeps_the_free_leg() {
    one_free_answer_named(
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-eco",
        "deepseek-v4.1-flash",
    )
    .await;
}

/// The widened identity rules are not a blanket pass: another version or
/// family still parks the free leg, with the drift cause in the file.
#[tokio::test]
async fn another_canonical_version_still_parks_the_free_leg() {
    let (mut executor, adapter, _server) =
        free_leg_registered_as("deepseek-v4.1-flash", "deepseek-v4.1-flash").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("DeepSeek-V4.2-Flash"));
    executor
        .execute(request_for("deepseek-v4.1-flash"))
        .await
        .unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a park row for the drifted leg");
    assert_eq!(
        row.park_reason(),
        Some(llmux_types::ParkReason::CanonicalDrift)
    );
}

// --- A discovered free leg names itself -----------------------------------
//
// The free-catalog overlay registers a leg under the catalog's `free_alias`
// and cannot know the name the upstream answers under: no catalog publishes
// it. The leg's own first successful answer is that evidence, so it pins the
// name and only a later change is the drift. A written leg is judged by the
// id its config names, exactly as before.

/// The observed-model file beside a leg state path.
fn observed_models_file(leg_state: &std::path::Path) -> std::path::PathBuf {
    llmux_types::observed_models::path_for(leg_state)
}

/// The name the observed-model file beside `leg_state` remembers for `id`.
fn remembered_model(leg_state: &std::path::Path, id: &str) -> Option<String> {
    llmux_types::observed_models::read(&observed_models_file(leg_state))
        .get(id)
        .cloned()
}

/// A leg the overlay discovered answers under the aggregator's own name,
/// not the catalog alias: that first answer pins the name, the leg stays
/// active, and no leg row is written (an `active` row in the leg state file
/// would clear a park a reviewer has not released).
#[tokio::test]
async fn a_discovered_free_leg_pins_the_model_its_first_answer_reports() {
    let (mut executor, adapter, _server) = free_leg_discovered_as(
        "deepseek-v4.1-flash",
        "deepseek/deepseek-v4.1-flash-1214-free",
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() =
        Some(answer_reporting_model("deepseek-v4-1-flash-261214"));
    executor
        .execute(request_for("deepseek-v4.1-flash"))
        .await
        .unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap_or_default();
    assert!(
        file.leg.is_empty(),
        "a pin is not a park: the leg state file gains no row"
    );
    assert_eq!(
        remembered_model(&path, "dep0").as_deref(),
        Some("deepseek-v4-1-flash-261214"),
        "the name the leg answered under is remembered beside the state file"
    );
}

/// The pin is the baseline, not a pass: a later answer that names another
/// model parks the leg until an operator reviews it.
#[tokio::test]
async fn a_discovered_free_leg_parks_when_a_later_answer_names_another_model() {
    let (mut executor, adapter, _server) = free_leg_discovered_as(
        "deepseek-v4.1-flash",
        "deepseek/deepseek-v4.1-flash-1214-free",
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() =
        Some(answer_reporting_model("deepseek-v4-1-flash-261214"));
    executor
        .execute(request_for("deepseek-v4.1-flash"))
        .await
        .unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("glm-4.6"));
    executor
        .execute(request_for("deepseek-v4.1-flash"))
        .await
        .unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a park row for the changed name");
    assert_eq!(
        row.park_reason(),
        Some(llmux_types::ParkReason::CanonicalDrift)
    );
    assert_eq!(
        remembered_model(&path, "dep0").as_deref(),
        Some("deepseek-v4-1-flash-261214"),
        "a changed name is judged, never re-pinned"
    );
}

/// The pin outlives the process: a build that reads the state file also
/// reads the remembered name, so the first answer after a restart is judged
/// against what the last process learned instead of being pinned again.
#[tokio::test]
async fn a_remembered_name_keeps_a_discovered_leg_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    llmux_types::observed_models::remember(
        &observed_models_file(&path),
        "dep0",
        "deepseek-v4-1-flash-261214",
    )
    .unwrap();
    let (executor, adapter, _server) =
        discovered_free_leg_from_state_file(path.clone(), "deepseek/deepseek-v4.1-flash-1214-free")
            .await;
    *adapter.complete_body.lock().unwrap() =
        Some(answer_reporting_model("deepseek-v4-1-flash-261214"));
    executor.execute(request()).await.unwrap();
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "the remembered name is the leg's identity, so the same name keeps it"
    );
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("glm-4.6"));
    executor.execute(request()).await.unwrap();
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "a name that differs from the remembered one is the drift"
    );
}

/// A leg written in the config keeps its judgement: the alias-vs-answer rule
/// does not learn anything on its behalf, so the name a discovered leg would
/// pin still parks a written one.
#[tokio::test]
async fn a_written_free_leg_is_judged_by_the_model_it_is_registered_as() {
    let (mut executor, adapter, _server) = free_leg_registered_as(
        "deepseek-v4.1-flash",
        "deepseek/deepseek-v4.1-flash-1214-free",
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() =
        Some(answer_reporting_model("deepseek-v4-1-flash-261214"));
    executor
        .execute(request_for("deepseek-v4.1-flash"))
        .await
        .unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert_eq!(
        file.leg("dep0").and_then(|row| row.park_reason()),
        Some(llmux_types::ParkReason::CanonicalDrift)
    );
    assert!(
        remembered_model(&path, "dep0").is_none(),
        "a written leg pins nothing"
    );
}

#[tokio::test]
async fn a_free_leg_that_answers_with_another_canonical_model_is_parked_fail_closed() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("another-model"));
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(
        routed.deployment.as_ref(),
        "dep0",
        "the buyer still gets dep0's answer"
    );
    let GatewayResponse::Complete { body, .. } = &routed.response else {
        panic!("expected a complete response")
    };
    assert_eq!(
        body,
        &answer_reporting_model("another-model"),
        "the buyer's answer is passed through unchanged"
    );
    // The park takes effect in memory at once: the next request for the
    // only model this leg serves finds no candidate and sends nothing.
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    let before = adapter.calls.lock().unwrap().len();
    assert!(executor.execute(request()).await.is_err());
    assert_eq!(adapter.calls.lock().unwrap().len(), before);
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a park row for the drifted leg");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.parked_until, None, "only an operator revives it");
    assert_eq!(row.upstream_model.as_deref(), Some("upstream"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("\nreason = \"canonical_drift\""),
        "the reason never rides in `reason`: {text}"
    );
    assert!(
        !text.contains("park_cause = \"canonical_drift\""),
        "the base reads `park_cause` as the same closed enum: {text}"
    );
    assert!(
        text.contains("drift_cause = \"canonical_drift\""),
        "the row names what drifted in the base-ignored key: {text}"
    );
}

#[tokio::test]
async fn a_stream_that_opens_with_another_canonical_model_parks_the_free_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.stream_events.lock().unwrap().push_back(SseEvent {
        event: None,
        data: r#"{"model":"another-model","choices":[{"index":0,"delta":{"content":"hi"}}]}"#
            .into(),
    });
    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected a stream")
    };
    let events: Vec<_> = events.collect().await;
    assert_eq!(
        events.len(),
        1,
        "the buyer's stream still opens with that same first frame"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.leg("dep0").expect("a park row for the drifted leg");
    assert_eq!(row.state, LegState::Parked);
    assert_eq!(row.parked_until, None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("canonical_drift"),
        "the row names what drifted: {text}"
    );
}

#[tokio::test]
async fn a_repeated_canonical_change_parks_the_free_leg_again() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("first-drift"));
    executor.execute(request()).await.unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("canonical_drift"),
        "the first drift parked the leg"
    );
    // The operator's review is the recovery signal: the row leaves the
    // file and the next poll revives the leg.
    assert_eq!(
        llmux_types::LegStateFile::drop_legs(&path, &["dep0".to_owned()]).unwrap(),
        1
    );
    let revived = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&revived);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // A second, different drift parks it again: one change does not
    // license the alias for good.
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("second-drift"));
    executor.execute(request()).await.unwrap();
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("canonical_drift"),
        "the second drift parks the revived leg again"
    );
}

#[tokio::test]
async fn parking_a_drifted_canonical_model_leaves_the_other_free_route_intact() {
    // dep0 and dep1 are both free and serve "model"; dep2 is billed. A
    // free-only request must never reach dep2, and parking the drifted leg
    // must leave the other free leg serving.
    let (mut executor, adapter, _server) = free_leg_gone_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("drifted"));
    let first = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(first.deployment.as_ref(), "dep0");
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    super::park_writes_idle(&path).await;
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("canonical_drift"),
        "the drifted leg is parked"
    );
    // dep1 answers with the registered model and stays a candidate.
    *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model("upstream"));
    let second = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(
        second.deployment.as_ref(),
        "dep1",
        "the other free route still serves"
    );
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    assert_eq!(
        adapter.calls.lock().unwrap().len(),
        2,
        "two requests drew dep0 and dep1, never the billed dep2"
    );
}

#[tokio::test]
async fn an_answer_without_a_readable_canonical_model_never_parks_a_free_leg() {
    // Negative control: absent, empty, non-string, null and malformed
    // reports are no evidence of a different model.
    for body in [
        &br#"{"choices":[{"message":{"content":"hi"}}]}"#[..],
        &br#"{"model":"","choices":[]}"#[..],
        &br#"{"model":7,"choices":[]}"#[..],
        &br#"{"model":null,"choices":[]}"#[..],
        &b"not json"[..],
    ] {
        let (mut executor, adapter, _server) = free_leg_fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        executor.set_leg_state_path(path.clone());
        *adapter.complete_body.lock().unwrap() = Some(Bytes::copy_from_slice(body));
        executor.execute(request()).await.unwrap();
        assert_eq!(
            executor.leg_state("dep0"),
            Some(LegState::Active),
            "no readable model in {:?} is no contradiction",
            body
        );
        super::park_writes_idle(&path).await;
        assert!(!path.exists(), "an unreadable report writes no park row");
    }
    // The same for a stream whose first commit frame names no model.
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    adapter.stream_events.lock().unwrap().push_back(SseEvent {
        event: None,
        data: r#"{"choices":[{"index":0,"delta":{"content":"hi"}}]}"#.into(),
    });
    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected a stream")
    };
    let events: Vec<_> = events.collect().await;
    assert_eq!(events.len(), 1);
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

#[tokio::test]
async fn an_answer_that_names_the_registered_canonical_model_never_parks_a_free_leg() {
    // Exact, provider-qualified, price-suffixed, another case and a
    // `-fast` serving variant all name the registered model: the alias did
    // not change.
    for reported in [
        "upstream",
        "vendor/upstream",
        "upstream:free",
        "UPSTREAM",
        "Vendor/UpStream",
        "upstream-fast",
    ] {
        let (mut executor, adapter, _server) = free_leg_fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llmux-leg-state.toml");
        executor.set_leg_state_path(path.clone());
        *adapter.complete_body.lock().unwrap() = Some(answer_reporting_model(reported));
        executor.execute(request()).await.unwrap();
        assert_eq!(
            executor.leg_state("dep0"),
            Some(LegState::Active),
            "{reported} names the registered model"
        );
        super::park_writes_idle(&path).await;
        assert!(!path.exists(), "{reported} writes no park row");
    }
}

/// A streaming request the upstream answers with HTTP 200 but not as an
/// event stream is the gateway's own refusal (`NonSseStream`), not an
/// upstream 5xx: however many in a row, a free leg is never parked for it,
/// so the plain requests it can still serve keep reaching it.
#[tokio::test]
async fn a_non_sse_stream_answer_never_parks_a_free_leg() {
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    for _ in 0..2 * FREE_5XX_PARK_AFTER {
        adapter
            .errors
            .lock()
            .unwrap()
            .push_back(UpstreamError::NonSseStream);
        let _ = executor.execute(request()).await;
        assert!(
            adapter.errors.lock().unwrap().is_empty(),
            "the queued non-SSE answer was taken by dep0"
        );
    }
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Active),
        "a non-SSE stream answer is not a 5xx"
    );
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // The leg still serves: the next request reaches it.
    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep0");
}

#[tokio::test]
async fn a_503_on_a_free_leg_leaves_a_healthy_legs_billing_and_free_only_unchanged() {
    // dep0 (free) fails its way to a park; dep1 (free) and dep2 (billed)
    // serve "other".
    let (mut executor, adapter, _server) = free_leg_fixture().await;
    executor.free_5xx_park = Duration::from_secs(3600);
    all_503(&mut executor, &adapter).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
    assert_eq!(executor.leg_state("dep2"), Some(LegState::Active));
    let other = GatewayRequest {
        model: "other".into(),
        ..request()
    };
    // A free-only request is served by the healthy free leg.
    let free_only = GatewayRequest {
        free_only: true,
        ..other.clone()
    };
    let routed = executor.execute(free_only.clone()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    // The healthy free leg answers 503 once (below its own threshold).
    // dep1 is the only free candidate, so the free-only request ends with
    // that 503: it is never sent to the billed leg, which stays untouched.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(service_unavailable());
    let sent = adapter.calls.lock().unwrap().len();
    let refused = executor.execute(free_only).await;
    assert!(
        matches!(
            refused,
            Err(GatewayError::Client(UpstreamError::Server { .. }))
        ),
        "a free-only request ends with the free leg's 503 (got {:?})",
        refused.as_ref().err()
    );
    assert_eq!(
        adapter.calls.lock().unwrap()[sent..],
        [("dep1".into(), "0".into())],
        "only the free leg was sent the request"
    );
    assert_eq!(
        executor.leg_state("dep1"),
        Some(LegState::Active),
        "one 503 is below the threshold: the healthy free leg is not parked"
    );
    assert_eq!(
        executor.leg_state("dep2"),
        Some(LegState::Active),
        "the billed leg was not touched"
    );
    // A plain request may still use the billed leg: the paid path is intact.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(service_unavailable());
    let routed = executor.execute(other).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep2");
}

/// An account whose requirement is not confirmed, or that is confirmed not
/// to meet it, has no free offer: its legs are hidden from free-only
/// traffic rather than kept as last-resort unknown-allowance supply. A
/// confirmed account, and a leg with no ledger, are free supply as before.
#[tokio::test]
async fn an_unconfirmed_account_requirement_hides_its_free_legs_from_free_only_traffic() {
    let allowance = llmux_types::QuotaSpec {
        fixed: vec![llmux_types::FixedWindowSpec {
            unit: llmux_types::FixedUnit::Tokens,
            max: 1_000_000,
            span_secs: 86_400,
            anchor: SystemTime::UNIX_EPOCH,
            price: None,
        }],
        ..Default::default()
    };
    for eligible in [None, Some(false)] {
        let mut file = ledger_file(25_000_000, llmux_types::LedgerUnit::Tokens, 0);
        file.ledger[0].ledger.account_requirement = Some("$7 or more in top-ups".into());
        file.ledger[0].ledger.account_eligible = eligible;
        let (executor, adapter, _server) =
            fixture_with_leg_state_billing(file, &[], [Billing::Free; 3], allowance.clone()).await;
        // dep0 and dep1 are on credential "first", metered by the ledger;
        // dep2 is on credential "second", with no ledger.
        let known = |idx: u32| executor.free_allowance_known(DeploymentIdx(idx), SystemTime::now());
        assert!(
            !known(0),
            "an account without a confirmed offer lends no free allowance (eligible = {eligible:?})"
        );
        assert!(
            !known(1),
            "both legs of the credential hide (eligible = {eligible:?})"
        );
        assert!(known(2), "a leg with no ledger is free supply as today");
        let response = executor
            .execute(GatewayRequest {
                free_only: true,
                owned_subscription: false,
                ..request()
            })
            .await
            .unwrap();
        let calls: Vec<String> = adapter
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(dep, _)| dep.to_string())
            .collect();
        assert_eq!(
            response.deployment.as_ref(),
            "dep2",
            "free-only traffic must not reach an unconfirmed account's legs (eligible = {eligible:?}): {calls:?}"
        );
        assert_eq!(
            calls,
            ["dep2"],
            "the hidden legs are not tried (eligible = {eligible:?})"
        );
    }
    // With no confirmed free sibling the unconfirmed legs are still not
    // last-resort supply: free-only traffic gets no upstream call.
    let mut unconfirmed_only = ledger_file(25_000_000, llmux_types::LedgerUnit::Tokens, 0);
    unconfirmed_only.ledger[0].ledger.account_requirement = Some("$7 or more in top-ups".into());
    unconfirmed_only.ledger[0].ledger.account_eligible = None;
    let (executor, adapter, _server) = fixture_with_leg_state_billing(
        unconfirmed_only,
        &[],
        [Billing::Free, Billing::Free, Billing::Billed],
        allowance.clone(),
    )
    .await;
    let err = executor
        .execute(GatewayRequest {
            free_only: true,
            owned_subscription: false,
            ..request()
        })
        .await
        .map(|_response| ())
        .unwrap_err();
    let no_attempt = match &err {
        GatewayError::AllCandidatesExhausted { attempts, .. } => *attempts == 0,
        _ => false,
    };
    assert!(
        no_attempt,
        "the unconfirmed account's legs are refused before any attempt: {err:?}"
    );
    assert!(
        adapter.calls.lock().unwrap().is_empty(),
        "an unconfirmed account is never unknown-allowance last-resort supply"
    );

    // Confirmed eligible: free supply again.
    let mut confirmed = ledger_file(25_000_000, llmux_types::LedgerUnit::Tokens, 0);
    confirmed.ledger[0].ledger.account_requirement = Some("$7 or more in top-ups".into());
    confirmed.ledger[0].ledger.account_eligible = Some(true);
    let (executor, _adapter, _server) =
        fixture_with_leg_state_billing(confirmed, &[], [Billing::Free; 3], allowance).await;
    assert!(executor.free_allowance_known(DeploymentIdx(0), SystemTime::now()));
    assert!(executor.free_allowance_known(DeploymentIdx(1), SystemTime::now()));
}

/// Between midnight and the first ledger tick (up to the tick's interval,
/// 60 s) the check-in park's old end, the midnight that ended the day it
/// was set in, has passed, but the new day's check-in is still owed: the
/// leg stays closed until the check-in, whatever a park's end says. The
/// tick that parked the legs ran two days ago, so that midnight is over,
/// and no tick has run since.
#[tokio::test]
async fn a_request_after_midnight_before_the_first_tick_still_requires_todays_check_in() {
    let now = SystemTime::now();
    let two_days_ago = now - Duration::from_secs(2 * 86_400);
    let two_days_ago_secs = two_days_ago
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let mut file = ledger_file(25_000_000, llmux_types::LedgerUnit::Tokens, 0);
    file.ledger[0].ledger.account_requirement = Some("$7 or more in top-ups".into());
    file.ledger[0].ledger.account_eligible = Some(true);
    file.ledger[0].ledger.daily_checkin_required = true;
    file.ledger[0].window_start = Some(two_days_ago_secs);
    file.ledger[0].checked_in_window = None;
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    // A tick two days ago parks the legs for the check-in.
    executor.ledger_tick(two_days_ago);
    assert!(
        executor.budget_parked_until("dep0", two_days_ago).is_some(),
        "the tick set the check-in park"
    );
    // The midnight after that tick is over now, and no tick has run since:
    // the day's check-in is still owed, so the leg stays closed.
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a request after midnight and before the first tick must still require today's check-in"
    );
    // The check-in opens it, with no tick in between.
    executor.confirm_checkin("first");
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "today's check-in releases the leg"
    );
}

/// A free leg whose offer expires within a day is tried first, with no
/// `priority_boost` configured: the last day drains the allowance before
/// it lapses. The window is 24h.
#[tokio::test]
async fn a_leg_expiring_within_a_day_is_drained_first() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].billing = Billing::Free;
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(23 * 3600));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "the expiring leg is drained before its allowance lapses"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );
}

/// Outside the 24h window the promotion does not apply: the ordinary
/// priority order stands.
#[tokio::test]
async fn a_leg_expiring_in_more_than_a_day_keeps_its_order() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].billing = Billing::Free;
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(25 * 3600));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep0",
        "an expiry more than a day away does not reorder"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into())]
    );
}

/// Two legs both inside the drain window go by nearest effective
/// expiry, not by `priority`: the allowance that lapses soonest is
/// used first, so it is not wasted. Priority only breaks an expiry tie.
#[tokio::test]
async fn legs_inside_the_drain_window_go_by_nearest_expiry() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].billing = Billing::Free;
        cfg.deployments[2].billing = Billing::Free;
        // The nearer leg is the lower-priority one: an order by expiry
        // would send the nearer one first.
        cfg.deployments[1].priority = 5;
        cfg.deployments[2].priority = 0;
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(2 * 3600));
        cfg.deployments[2].expires_at = Some(SystemTime::now() + Duration::from_secs(20 * 3600));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "inside the window the nearest expiry goes first, ahead of priority"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep1".into(), "0".into())]
    );
}

/// A leg that spends money is never drained, however near its expiry: the
/// drain exists to use up an allowance before it lapses.
#[tokio::test]
async fn a_billed_leg_is_never_drained_before_expiry() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(3600));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep0",
        "priority order stands"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into())]
    );
}

/// Item 마: a leg marked `balance_consuming` draws on a prepaid balance:
/// money, not an allowance, so it is never drained before its expiry
/// whatever its `priority`.
#[tokio::test]
async fn a_balance_consuming_leg_is_never_drained_before_expiry() {
    let (mut executor, adapter, _credential, _server) = fixture(vec![], false).await;
    {
        let cfg = Arc::get_mut(&mut executor.cfg).expect("fixture owns its config");
        cfg.deployments[1].billing = Billing::Free;
        cfg.deployments[1].balance_consuming = true;
        cfg.deployments[1].priority = 0;
        cfg.deployments[0].priority = 5;
        cfg.deployments[1].expires_at = Some(SystemTime::now() + Duration::from_secs(3600));
    }
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep0",
        "a balance-consuming leg is not drained: priority order stands"
    );
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into())]
    );
}

/// Item 다: a state file this build wrote is read by an older build whose
/// `ParkReason` has `server_5xx` (main, #336) but none of `hourly_cap`,
/// `auth` or `checkin_required`. Main's reader refuses the whole file for
/// a reason value it cannot parse, so an auth park reaches the file as
/// its own `[[auth]]` row and this build must still read it back.
#[tokio::test]
async fn park_rows_load_in_a_build_without_the_new_reasons() {
    let (mut executor, _adapter, _credential, _server) = fixture(vec![], false).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("llmux-leg-state.toml");
    executor.set_leg_state_path(path.clone());
    // dep0 and dep1 share credential "first": its auth park writes a row
    // for each of its legs.
    assert_eq!(executor.park_credential_auth("first"), 2);
    super::park_writes_idle(&path).await;
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text.matches("[[auth]]").count(),
        2,
        "both legs of the credential carry an auth row: {text}"
    );
    assert_eq!(
        text.matches("[[leg]]").count(),
        0,
        "no leg row is written for an auth park: {text}"
    );
    // No row names a reason an older build cannot parse.
    assert!(
        !text.contains("\nreason = "),
        "no row names a reason: {text}"
    );
    for absent in ["hourly_cap", "checkin_required"] {
        assert!(!text.contains(absent), "{absent} is not written: {text}");
    }
    // This build reads the auth park back on both legs.
    let file = LegStateFile::load(&path).unwrap();
    for id in ["dep0", "dep1"] {
        let row = file.auth(id).unwrap();
        assert_eq!(row.credential.as_deref(), Some("first"), "{row:?}");
        assert!(row.parked_until.is_some(), "{row:?}");
    }
}

/// A leg with no credential (`auth = "none"`, a static header) is parked by
/// its own fatal auth answer, and only that leg: every nameless leg shares
/// the empty credential id, so a park by credential would close them all.
#[tokio::test]
async fn a_credentialless_legs_auth_failure_parks_only_that_leg() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full_billing(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        true,
        None,
        [None; 3],
        [None; 3],
        [Billing::Billed; 3],
        [Some("Bearer k-one"), Some("Bearer k-two"), None],
    )
    .await;
    executor.set_leg_state_path(state_file(&dir));
    // dep0 answers with the fatal auth error; the request moves on to the
    // next nameless leg, which is another upstream and answers.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep1",
        "the peer nameless leg is not parked with it"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
    // dep1 is a nameless leg too, on another static key: untouched.
    assert_eq!(
        executor.leg_state("dep1"),
        Some(LegState::Active),
        "a nameless peer is not parked with it"
    );
    wait_for_park_row(&state_file(&dir), "dep0").await;
    let file = llmux_types::LegStateFile::load(&state_file(&dir)).unwrap();
    let mut ids: Vec<_> = file.auth.iter().map(|row| row.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["dep0"], "{file:?}");
}

/// An admin re-enable is a person's decision about the credential: it
/// clears an auth park on its legs, as it opened a credential the runtime
/// closed. Only the auth park goes: a check-in park on the same leg stays.
#[tokio::test]
async fn an_admin_re_enable_clears_an_auth_park() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(state_file(&dir));
    // dep0's fatal auth answer parks the credential `first`: dep0 and dep1.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    wait_for_park_row(&state_file(&dir), "dep0").await;
    wait_for_park_row(&state_file(&dir), "dep1").await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert!(!executor.deployment_available(DeploymentIdx(1), InboundFormat::OpenAiChat, 0));
    // The admin re-enables the credential.
    assert!(executor.set_credential_disabled("first", false));
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the admin re-enable ends the auth park"
    );
    assert!(executor.deployment_available(DeploymentIdx(1), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // The credential's auth rows left the file: a redeploy does not park it
    // again. The clear is queued behind the rows it clears, so wait for the
    // writer to commit it.
    wait_for_auth_rows_gone(&state_file(&dir)).await;
    let file = llmux_types::LegStateFile::load(&state_file(&dir)).unwrap();
    assert_eq!(file.auth.len(), 0, "{file:?}");
    // A park of another cause on the same leg is not the admin's to clear.
    let until = SystemTime::now() + Duration::from_secs(6 * 3_600);
    assert!(executor.park_deployment("dep0", ParkReason::Manual, Some(until)));
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert!(executor.set_credential_disabled("first", false));
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a park of another cause stays"
    );
}

/// A state-file poll can read an auth row while the asynchronous clear for
/// that row is still queued. The admin re-enable must stay in force: the
/// stale row must not reinstall the park while its clear is pending.
#[tokio::test]
async fn a_state_file_poll_does_not_reinstall_an_auth_clear_that_is_still_queued() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    let stale = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&stale);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    let lock = hold_state_lock(&path);
    assert!(executor.set_credential_disabled("first", false));
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the admin re-enable ends the in-memory park"
    );
    executor.sync_leg_state(&stale);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a stale row whose clear is still queued must not reinstall the park"
    );
    drop(lock);
    super::park_writes_idle(&path).await;
    let cleared = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(cleared.auth.is_empty(), "{cleared:?}");
    executor.sync_leg_state(&cleared);
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// The same boundary after the clear has committed. The input was read
/// before the person's re-enable, and it is applied only after the writer
/// finished, with no clear pending any more. The snapshot is known to be
/// older than the file, so it must not reinstall the cleared park.
#[tokio::test]
async fn a_post_commit_stale_snapshot_does_not_reinstall_an_auth_clear() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    let stale = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&stale);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    let lock = hold_state_lock(&path);
    assert!(executor.set_credential_disabled("first", false));
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the admin re-enable ends the in-memory park before the file write"
    );
    drop(lock);
    super::park_writes_idle(&path).await;
    let cleared = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(cleared.auth.is_empty(), "{cleared:?}");

    executor.sync_leg_state(&stale);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a pre-clear snapshot applied after the clear commit must not reinstall the park"
    );
    executor.sync_leg_state(&cleared);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the committed empty file keeps the re-enabled leg open"
    );
}

/// The reverse post-commit boundary: the poll read the empty file before a
/// fatal auth answer, and applies that snapshot only after the answer's rows
/// have committed. The committed park is the newer decision and must not be
/// reopened, or a refused credential would route again until the next poll.
#[tokio::test]
async fn a_post_commit_stale_snapshot_does_not_reopen_an_auth_park() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());
    let stale = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(stale.auth.is_empty(), "{stale:?}");

    let lock = hold_state_lock(&path);
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the fatal auth answer closes the credential's first leg in memory"
    );
    drop(lock);
    super::park_writes_idle(&path).await;
    let committed = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        committed.auth.iter().any(|row| row.id.as_str() == "dep0"),
        "the auth row committed before the stale snapshot is applied: {committed:?}"
    );

    executor.sync_leg_state(&stale);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a pre-park snapshot applied after the park commit must not reopen the leg"
    );
    executor.sync_leg_state(&committed);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the committed auth rows keep the credential closed"
    );
}

/// An outside writer can hold the state-file lock without this process's
/// lane knowing about it. When the apply step cannot confirm what the file
/// contains now, an older pre-clear read is not routing input.
#[tokio::test]
async fn an_unconfirmed_post_clear_snapshot_never_reinstalls_an_auth_park() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    let pre_clear = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&pre_clear);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    assert!(executor.set_credential_disabled("first", false));
    super::park_writes_idle(&path).await;
    let cleared = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(cleared.auth.is_empty(), "{cleared:?}");
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    let _outside_writer = hold_state_lock(&path);
    executor.sync_leg_state(&pre_clear);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "an apply that cannot confirm the current file must leave the recovered leg open"
    );
}

/// The same contract in the fail-closed direction: a refusal already
/// committed to the file must survive a poll whose older pre-park read
/// cannot be checked against the current file.
#[tokio::test]
async fn an_unconfirmed_post_park_snapshot_never_reopens_a_refused_credential() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());
    let pre_park = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(pre_park.auth.is_empty(), "{pre_park:?}");

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    super::park_writes_idle(&path).await;
    let committed = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        committed.auth.iter().any(|row| row.id.as_str() == "dep0"),
        "the refusal must be committed before the unconfirmed apply: {committed:?}"
    );

    let _outside_writer = hold_state_lock(&path);
    executor.sync_leg_state(&pre_park);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "an apply that cannot confirm the current file must keep the refused credential closed"
    );
}

/// A parse failure under the confirmation lock is not another kind of
/// lock contention: it is a broken file, and no routing state may move.
#[tokio::test]
async fn a_malformed_locked_reread_leaves_auth_routing_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let empty = llmux_types::LegStateFile::load(&path).unwrap();
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    let committed = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&committed);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    std::fs::write(&path, "[[auth]\nthis is not valid TOML").unwrap();
    executor.sync_leg_state(&empty);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a malformed confirmation read must leave the refused credential closed"
    );
}

/// An unreadable confirmation read is the same broken-file boundary as a
/// parse failure: the older input is not a fallback.
#[tokio::test]
async fn an_unreadable_locked_reread_leaves_auth_routing_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let empty = llmux_types::LegStateFile::load(&path).unwrap();
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    let committed = llmux_types::LegStateFile::load(&path).unwrap();
    executor.sync_leg_state(&committed);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    executor.sync_leg_state(&empty);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "an unreadable confirmation read must leave the refused credential closed"
    );
}

/// A short writer commit must not turn into a skipped poll. The apply
/// waits only within its bound, then confirms the file again; once the
/// writer unlocks, the state now in the file is what routing uses.
#[tokio::test]
async fn a_brief_writer_lock_still_applies_the_confirmed_current_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let path = state_file(&dir);
    executor.set_leg_state_path(path.clone());
    let empty = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(empty.auth.is_empty(), "{empty:?}");
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(until), SystemTime::now());
    row.credential = Some("first".into());
    llmux_types::LegStateFile::extend_auth_park_all(&path, vec![row]).unwrap();
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    let outside_writer = hold_state_lock(&path);
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(outside_writer);
    });
    executor.sync_leg_state(&empty);
    release.join().unwrap();
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "once a brief writer lock releases, the confirmed auth row must close the leg"
    );
}

#[tokio::test]
async fn a_legacy_park_cause_auth_row_does_not_follow_a_replaced_credential() {
    let text = "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\npark_cause = \"auth\"\nparked_until = 2099-01-01T00:00:00Z\nobserved_at = 2026-12-01T00:00:00Z\ncredential = \"old-key\"\n";
    let (file, warnings) = llmux_types::LegStateFile::parse(text).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(file.leg[0].reason, None);
    assert_eq!(file.leg[0].park_reason(), Some(ParkReason::Auth));

    let (executor, _adapter, _server) = fixture_with_leg_state(file.clone(), &[]).await;
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "startup must ignore the old credential's auth row"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));

    executor.sync_leg_state(&file);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a state poll must not reapply the old credential's auth row"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

#[tokio::test]
async fn a_legacy_park_cause_auth_row_still_parks_the_same_credential() {
    let text = "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\npark_cause = \"auth\"\nparked_until = 2099-01-01T00:00:00Z\nobserved_at = 2026-12-01T00:00:00Z\ncredential = \"first\"\n";
    let (file, warnings) = llmux_types::LegStateFile::parse(text).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");

    let (executor, _adapter, _server) = fixture_with_leg_state(file.clone(), &[]).await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));

    executor.sync_leg_state(&file);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_non_auth_park_cause_row_keeps_its_park_and_round_trips() {
    let text = "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\npark_cause = \"free_tier_refused\"\nparked_until = 2099-01-01T00:00:00Z\nobserved_at = 2026-12-01T00:00:00Z\n";
    let (written, warnings) = llmux_types::LegStateFile::parse(text).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(written.leg[0].reason, None);
    assert_eq!(
        written.leg[0].park_reason(),
        Some(ParkReason::FreeTierRefused)
    );

    let round_trip = written.to_toml();
    assert!(
        round_trip.contains("park_cause = \"free_tier_refused\""),
        "{round_trip}"
    );
    assert!(
        !round_trip.contains("\nreason = \"free_tier_refused\""),
        "{round_trip}"
    );
    let (file, warnings) = llmux_types::LegStateFile::parse(&round_trip).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");

    let (executor, _adapter, _server) = fixture_with_leg_state(file.clone(), &[]).await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    executor.sync_leg_state(&file);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

#[tokio::test]
async fn a_credentialless_legacy_park_cause_auth_row_still_parks_the_leg() {
    let text = "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\npark_cause = \"auth\"\nparked_until = 2099-01-01T00:00:00Z\nobserved_at = 2026-12-01T00:00:00Z\n";
    let (file, warnings) = llmux_types::LegStateFile::parse(text).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(file.leg[0].credential, None);

    let (executor, _adapter, _server) = fixture_with_leg_state(file.clone(), &[]).await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));

    executor.sync_leg_state(&file);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

/// An auth park row names the credential whose key was refused. A
/// redeploy that puts a different credential on the same leg id must not
/// inherit the park: the new credential never failed. A row without the
/// field (an older file) parks as before.
#[tokio::test]
async fn an_auth_park_does_not_follow_a_deployment_whose_credential_was_replaced() {
    // A row that names a credential, as the fixed writer writes it.
    let with_credential = |credential: &str| {
        llmux_types::LegStateFile::parse(&format!(
            "[[leg]]\nid = \"dep0\"\nstate = \"parked\"\nreason = \"auth\"\nparked_until = 2099-01-01T00:00:00Z\nobserved_at = 2026-12-01T00:00:00Z\ncredential = \"{credential}\"\n"
        ))
        .unwrap()
        .0
    };
    // dep0 runs on `first`, not on `old-key`: the park is not its own.
    let file = with_credential("old-key");
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a park that names another credential does not close this leg"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    // A row that names this deployment's credential parks it.
    let file = with_credential("first");
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // A row with no credential (an older file) parks it as before.
    let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let until = SystemTime::now() + Duration::from_secs(6 * 3_600);
    let mut file = llmux_types::LegStateFile::default();
    file.leg.push(llmux_types::LegRow::parked(
        "dep0",
        ParkReason::Auth,
        Some(until),
        seen,
    ));
    let (executor, _adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
}

/// Removing an auth park row from the leg state file releases the leg: a
/// poll that no longer sees the row clears the auth park it installed,
/// the one the runtime wrote to memory as well. A budget park on the same
/// leg is not the row's and stays.
#[tokio::test]
async fn removing_an_auth_row_releases_the_leg() {
    let dir = tempfile::tempdir().unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        vec![UpstreamError::Auth { refreshable: false }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(state_file(&dir));
    // dep0's fatal auth answer parks the credential `first`: dep0 and dep1.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    let first = wait_for_park_row(&state_file(&dir), "dep0").await;
    assert_eq!(first.park_reason(), Some(ParkReason::Auth));
    let text = std::fs::read_to_string(state_file(&dir)).unwrap();
    assert!(
        text.contains("credential = \"first\""),
        "the row names the credential the park is about: {text}"
    );
    wait_for_park_row(&state_file(&dir), "dep1").await;
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Parked));
    // The operator removes both rows. A poll applies the file it read, so
    // the removal is on disk before the next read: an input that disagrees
    // with the file would describe a state no reader produced.
    let emptied = llmux_types::LegStateFile::default();
    std::fs::write(state_file(&dir), emptied.to_toml()).unwrap();
    executor.sync_leg_state(&emptied);
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "removing the auth row releases the leg"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
    assert_eq!(executor.leg_state("dep1"), Some(LegState::Active));
}

/// A file auth row added while the process is running closes the leg on
/// the next poll even when the runtime auth slot was zero until then.
/// This fixture uses the older `[[leg]]` spelling so the same behavior is
/// covered for files written before the separate `[[auth]]` table.
#[tokio::test]
async fn a_new_auth_row_added_during_polling_closes_the_leg() {
    let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let until = SystemTime::now() + Duration::from_secs(6 * 3_600);
    let file = llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow::parked(
            "dep0",
            ParkReason::Auth,
            Some(until),
            seen,
        )],
        auth: Vec::new(),
        ledger: Vec::new(),
    };
    let (executor, _adapter, _server) =
        fixture_with_leg_state(llmux_types::LegStateFile::default(), &[]).await;
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    executor.sync_leg_state(&file);
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "a new file auth row applies even when the runtime slot was empty"
    );
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));
}

/// Three parks of one credential whose windows each ended and were
/// refused again stop parking by time: the row waits for its removal, and
/// a poll and a rebuild keep the leg closed.
#[tokio::test]
async fn a_credential_refused_in_three_lapsed_windows_parks_until_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let mut file = llmux_types::LegStateFile::default();
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.set_leg_state_path(path.clone());
    for attempt in 1..=3 {
        assert_eq!(executor.park_credential_auth("first"), 2);
        super::park_writes_idle(&path).await;
        file = llmux_types::LegStateFile::load(&path).unwrap();
        let row = file.auth("dep0").unwrap().clone();
        if attempt < 3 {
            assert!(
                row.parked_until.is_some(),
                "attempt {attempt} parks for its re-check window: {row:?}"
            );
            // The window lapses, the leg takes an attempt again, and the
            // credential is refused again.
            let mut lapsed = row;
            lapsed.parked_until = Some(SystemTime::now() - Duration::from_secs(1));
            file.upsert_auth(lapsed);
            std::fs::write(&path, file.to_toml()).unwrap();
            executor.sync_leg_state(&file);
        }
    }
    let row = file.auth("dep0").unwrap();
    assert_eq!(
        row.rechecks,
        llmux_types::leg_state::AUTH_PARK_RECHECK_LIMIT,
        "three refused windows reach the limit: {row:?}"
    );
    assert_eq!(
        row.parked_until, None,
        "three refused windows wait for the row's removal: {row:?}"
    );
    assert!(
        file.auth("dep1").unwrap().parked_until.is_some(),
        "a leg whose window never lapsed keeps its timed park"
    );
    executor.sync_leg_state(&file);
    assert!(!executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    let rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, Some(file.clone()));
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));
    // The recovery signal: an admin re-enable clears the credential and
    // its rows leave the file.
    assert!(executor.set_credential_disabled("first", false));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while llmux_types::LegStateFile::load(&path)
        .unwrap()
        .auth("dep0")
        .is_some()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the credential's auth row remained after 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

/// With the poll turned off (`leg_state_poll_interval: None`) nothing re-reads
/// the file after a start, so the only handoff from the written park to the
/// running routes is the writer's own merge. A key refused in three windows
/// is parked until its row's removal there too: not for one more re-check
/// window, which would put the dead leg back in the buyer's list every six
/// hours.
#[tokio::test]
async fn an_untimed_park_reaches_the_running_slot_with_polling_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    let mut file = llmux_types::LegStateFile::default();
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.set_leg_state_path(path.clone());
    // The horizon the writer's merge will stamp for a row with no end. It is
    // taken before the write, so the written instant is later than this one.
    let horizon = epoch_nanos(llmux_types::leg_state::until_recovery_signal());
    for attempt in 1..=3 {
        assert_eq!(executor.park_credential_auth("first"), 2);
        super::park_writes_idle(&path).await;
        file = llmux_types::LegStateFile::load(&path).unwrap();
        let row = file.auth("dep0").unwrap().clone();
        if attempt < 3 {
            assert!(
                row.parked_until.is_some(),
                "attempt {attempt} parks for its re-check window: {row:?}"
            );
            // The window lapses, the leg takes an attempt again, and the
            // credential is refused again. No poll re-reads the file: the
            // writer's merge on the next refusal is the whole handoff.
            let mut lapsed = row;
            lapsed.parked_until = Some(SystemTime::now() - Duration::from_secs(1));
            file.upsert_auth(lapsed);
            std::fs::write(&path, file.to_toml()).unwrap();
        }
    }
    assert_eq!(
        file.auth("dep0").unwrap().parked_until,
        None,
        "three refused windows wait for the row's removal: {:?}",
        file.auth("dep0")
    );
    let slot = executor.bindings[0].auth_parked_until();
    assert!(
        slot >= horizon,
        "the merged park reaches the running slot with polling off: \
         slot {slot} is before the recovery horizon {horizon}"
    );
    assert!(
        !executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the leg is closed without a poll"
    );
    // The recovery signal is still the row's removal, and a late write must
    // not park the leg again after the admin re-enable.
    assert!(executor.set_credential_disabled("first", false));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while llmux_types::LegStateFile::load(&path)
        .unwrap()
        .auth("dep0")
        .is_some()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the credential's auth row remained after 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        executor.bindings[0].auth_parked_until(),
        0,
        "the admin re-enable stays in force"
    );
    assert!(executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

/// A refusal's window is decided by when the refusal was observed, not by
/// when its queued row reached the file. A write the queue delayed past the
/// window's end is still the same refusal inside the window: counting it a
/// renewal would let queue load alone push the row to the limit, where it
/// waits for a human although the credential was only ever tried once.
#[tokio::test]
async fn a_refusal_observed_inside_the_window_repeats_it_even_written_late() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());
    // A window short enough that the held write lands after its end.
    executor.ledger_recheck = Duration::from_secs(1);
    let end = SystemTime::now() + executor.ledger_recheck;
    let seen = SystemTime::now();
    let mut file = llmux_types::LegStateFile::default();
    let mut row = llmux_types::leg_state::AuthRow::parked("dep0", Some(end), seen);
    row.credential = Some("first".into());
    row.upstream_model = Some("model".into());
    row.rechecks = 1;
    file.auth.push(row);
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.sync_leg_state(&file);
    // Hold the refusal's rows out of the writer: the queue is slow, the
    // refusal was not. This is the instant the defect needs, without a
    // timing race.
    let lane = super::park_lanes().lane(&path);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = true;
    let mut receiver = lane
        .receiver
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
        .unwrap();
    assert_eq!(executor.park_credential_auth("first"), 2);
    let mut rows = Vec::new();
    while let Ok(queued) = receiver.try_recv() {
        rows.push(queued);
    }
    assert_eq!(
        rows.len(),
        2,
        "one auth row per leg of the refused credential"
    );
    // The refusal was observed now, inside the window; only its write is
    // late, because the queue held it past the window's end.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let writer = executor.balance_spent_writer().expect("a state writer");
    writer.write_batch(&rows).unwrap();
    // The held rows are now committed by the batch above. Put the lane back
    // the way it was taken, so the test leaves no half-drained task behind:
    // `drain` waits on the queue, and must not run on the test's runtime
    // thread.
    *lane.receiver.lock().unwrap_or_else(|err| err.into_inner()) = Some(receiver);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = false;
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .auth("dep0")
        .expect("the refusal's row reached the file");
    assert!(
        row.observed_at <= end,
        "the row records when the refusal was observed, not when the write ran: {row:?}"
    );
    assert_eq!(
        row.rechecks, 1,
        "a refusal observed inside the window repeats it, however late its write ran: {row:?}"
    );
    assert!(
        row.parked_until.is_some(),
        "the repeated window keeps an end instead of waiting for a human: {row:?}"
    );
}

/// A reload is not an upstream outcome, and a request that was already in
/// flight through it keeps the routing generation it started on. A refusal
/// that request observes after the reload's read is written by the retired
/// generation; with polling off nothing later reads the file, so the
/// serving generation must see the same park or it keeps routing to a
/// credential that was refused.
#[tokio::test]
async fn a_late_auth_park_closes_the_generation_a_reload_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    // One renewal behind each leg of "first" and a window that has lapsed:
    // the next refusal is the one whose row waits for a person instead of
    // ending by time.
    let seen = SystemTime::now() - Duration::from_secs(2 * 3_600);
    let end = SystemTime::now() - Duration::from_secs(3_600);
    let mut file = llmux_types::LegStateFile::default();
    for id in ["dep0", "dep1"] {
        let mut row = llmux_types::leg_state::AuthRow::parked(id, Some(end), seen);
        row.credential = Some("first".into());
        row.upstream_model = Some("model".into());
        row.rechecks = llmux_types::leg_state::AUTH_PARK_RECHECK_LIMIT - 1;
        file.auth.push(row);
    }
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.set_leg_state_path(path.clone());
    executor.sync_leg_state(&file);
    // The window the refusal will be observed inside ends at once, so only
    // the row it commits, with no end, can keep the leg closed.
    executor.ledger_recheck = Duration::ZERO;
    // An unchanged reload reads this same file and publishes a new
    // generation over the same state domain.
    let mut rebuilt = rebuild_executor_with_leg_state(&executor, &adapter, None);
    rebuilt.set_leg_state_path(path.clone());
    rebuilt.adopt_runtime_usage(&executor);
    // The reload's wake-up poll applies the file it read: the row has
    // lapsed, so the new generation still routes to the credential.
    rebuilt.sync_leg_state(&file);
    assert!(rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0));
    // The request that started the retry before the reload returns its
    // fatal refusal after it. The retired generation holds the observation;
    // the writer commits the untimed row and must close the serving one.
    executor.park_credential_auth("first");
    super::park_writes_idle(&path).await;
    assert!(
        !rebuilt.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the refusal the retired generation observed closes the serving generation"
    );
    assert_eq!(rebuilt.leg_state("dep0"), Some(LegState::Parked));
}

/// An admin re-enable is a person's decision made when it is made, not
/// when its file deletion commits. A refusal already waiting in the writer
/// when the admin clears the live slot must not put its untimed park back
/// after the clear: the row it would write is deleted by that clear anyway,
/// and with polling off nothing later re-reads the file, so the leg the
/// admin opened would stay closed until the next restart.
#[tokio::test]
async fn a_queued_refusal_cannot_restore_a_park_an_admin_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    // One renewal behind each leg of "first" and a window that has lapsed:
    // the next refusal is the one whose row waits for a person instead of
    // ending by time.
    let seen = SystemTime::now() - Duration::from_secs(2 * 3_600);
    let end = SystemTime::now() - Duration::from_secs(3_600);
    let mut file = llmux_types::LegStateFile::default();
    for id in ["dep0", "dep1"] {
        let mut row = llmux_types::leg_state::AuthRow::parked(id, Some(end), seen);
        row.credential = Some("first".into());
        row.upstream_model = Some("model".into());
        row.rechecks = llmux_types::leg_state::AUTH_PARK_RECHECK_LIMIT - 1;
        file.auth.push(row);
    }
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.set_leg_state_path(path.clone());
    executor.sync_leg_state(&file);
    // Hold the writer so the refusal and the clear wait as their own
    // batches, in the order they were decided.
    let lane = super::park_lanes().lane(&path);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = true;
    let mut receiver = lane
        .receiver
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
        .unwrap();
    assert_eq!(executor.park_credential_auth("first"), 2);
    let mut refusal = Vec::new();
    while let Ok(queued) = receiver.try_recv() {
        refusal.push(queued);
    }
    assert_eq!(
        refusal.len(),
        2,
        "one auth row per leg of the refused credential"
    );
    // A person re-enables the credential while that batch waits: the live
    // slot is cleared now, the file deletion is queued behind the refusal.
    assert!(executor.set_credential_disabled("first", false));
    let mut clear = Vec::new();
    while let Ok(queued) = receiver.try_recv() {
        clear.push(queued);
    }
    assert_eq!(clear.len(), 1, "the re-enable queues its file removal");
    let writer = executor.balance_spent_writer().expect("a state writer");
    writer
        .write_batch(&refusal)
        .expect("the refusal batch commits");
    writer.write_batch(&clear).expect("the clear batch commits");
    // Put the lane back the way it was taken, so the test leaves no
    // half-drained task behind.
    *lane.receiver.lock().unwrap_or_else(|err| err.into_inner()) = Some(receiver);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = false;
    // No poll runs: the file deletion by itself cannot reopen the leg.
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the admin re-enable outranks the refusal that was waiting before it"
    );
    assert!(executor.deployment_available(DeploymentIdx(1), InboundFormat::OpenAiChat, 0));
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Active));
}

/// A request that succeeds after the credential's park lapsed proves the
/// key works again: the next refusal starts a new streak instead of
/// renewing the window that already ended. The file keeps the lapsed row
/// across the recovery, so without a reset on the success three refusals
/// spread over successes park the credential until a person acts.
#[tokio::test]
async fn a_successful_recheck_starts_a_fresh_refusal_streak() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    // dep0 and dep1 share "first". Each has one renewal behind it and a
    // window that has lapsed, so one more renewal would wait for a person.
    let seen = SystemTime::now() - Duration::from_secs(2 * 3_600);
    let end = SystemTime::now() - Duration::from_secs(3_600);
    let mut file = llmux_types::LegStateFile::default();
    for id in ["dep0", "dep1"] {
        let mut row = llmux_types::leg_state::AuthRow::parked(id, Some(end), seen);
        row.credential = Some("first".into());
        row.upstream_model = Some("model".into());
        row.rechecks = llmux_types::leg_state::AUTH_PARK_RECHECK_LIMIT - 1;
        file.auth.push(row);
    }
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.set_leg_state_path(path.clone());
    executor.sync_leg_state(&file);

    // The re-check succeeds: dep0 serves the request.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    super::park_writes_idle(&path).await;

    // A later re-check is refused again.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::Auth { refreshable: false });
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep2",
        "the refused credential falls back to another one"
    );
    super::park_writes_idle(&path).await;

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.auth("dep0").expect("the later refusal is recorded");
    assert_eq!(
        row.rechecks, 0,
        "a success between refusals starts a new streak: {row:?}"
    );
    assert!(
        row.parked_until.is_some(),
        "the new streak ends at its own re-check instead of waiting for a person: {row:?}"
    );
}

/// The lane's auth history marker and every live auth slot must match the
/// rows the file holds after a transition: a row that still ends by time
/// is history a later success resets, and the slot is the later end of the
/// rows that remain. Call it after `park_writes_idle`, so no write is
/// still queued.
fn assert_auth_state_matches_file(executor: &Executor, path: &std::path::Path) {
    let file = llmux_types::LegStateFile::load(path).unwrap();
    let lane = super::park_lanes().lane(path);
    for row in &file.auth {
        if row.parked_until.is_some() {
            let key = super::auth_pending_key(&row.id, row.credential.as_deref());
            assert!(
                lane.auth_history(&key),
                "a timed row lost its history marker: {row:?}"
            );
        }
    }
    for row in &file.leg {
        if row.park_reason() == Some(ParkReason::Auth) && row.parked_until.is_some() {
            let key = super::auth_pending_key(&row.id, row.credential.as_deref());
            assert!(
                lane.auth_history(&key),
                "a timed row lost its history marker: {row:?}"
            );
        }
    }
    for (idx, dep) in executor.cfg.deployments.iter().enumerate() {
        // A leg states its credential as a string, with the empty one for
        // no credential, so such a leg has no auth rows of its own.
        let credential = dep.credential.as_ref();
        if credential.is_empty() {
            continue;
        }
        // A row belongs to its leg and to a credential it names: a row that
        // names another credential parks nothing here, and a row with none
        // (an older file) parks the leg as before.
        let owned = |row_credential: Option<&str>| row_credential.is_none_or(|id| id == credential);
        let mut target = 0;
        for row in file
            .auth
            .iter()
            .filter(|row| row.id.as_str() == dep.id.as_ref() && owned(row.credential.as_deref()))
        {
            target = target.max(super::epoch_nanos(super::park_until(row.parked_until)));
        }
        for row in file.leg.iter().filter(|row| {
            row.id.as_str() == dep.id.as_ref()
                && row.park_reason() == Some(ParkReason::Auth)
                && owned(row.credential.as_deref())
        }) {
            target = target.max(super::epoch_nanos(super::park_until(row.parked_until)));
        }
        let live = executor.bindings[idx]
            .auth_parked_until
            .load(Ordering::Relaxed);
        assert_eq!(
            live,
            target,
            "the slot of {} disagrees with the rows the file holds: {file:?}",
            dep.id.as_ref()
        );
    }
}

/// A restart on the default state path must not renew a lapsed row. The
/// server reads the file and builds its executor before it names the path
/// it writes to, so the build's own seed has no path: a success before the
/// first poll still has the key's timed rows as history to reset.
#[tokio::test]
async fn a_restart_on_the_default_state_path_never_renews_a_lapsed_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    // One renewal behind each leg of "first" and a window that has lapsed,
    // so one more refusal would wait for a person instead of ending by time.
    let seen = SystemTime::now() - Duration::from_secs(2 * 3_600);
    let end = SystemTime::now() - Duration::from_secs(3_600);
    let mut file = llmux_types::LegStateFile::default();
    for id in ["dep0", "dep1"] {
        let mut row = llmux_types::leg_state::AuthRow::parked(id, Some(end), seen);
        row.credential = Some("first".into());
        row.upstream_model = Some("model".into());
        row.rechecks = llmux_types::leg_state::AUTH_PARK_RECHECK_LIMIT - 1;
        file.auth.push(row);
    }
    std::fs::write(&path, file.to_toml()).unwrap();
    // The server's shape on its default path: the rows were read before
    // the build, the config names no path, and the path is set after it.
    let (mut executor, adapter, _server) = fixture_with_leg_state(file, &[]).await;
    assert!(
        executor.cfg.server.leg_state_path.is_none(),
        "the fixture must build the way the server does on its default path"
    );
    executor.set_leg_state_path(path.clone());
    // No poll has run: `sync_leg_state` is the poll, and it is not called.

    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    super::park_writes_idle(&path).await;

    // A later re-check is refused again.
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::Auth { refreshable: false });
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(
        response.deployment.as_ref(),
        "dep2",
        "the refused credential falls back to another one"
    );
    super::park_writes_idle(&path).await;

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.auth("dep0").expect("the later refusal is recorded");
    assert_eq!(
        row.rechecks, 0,
        "a success before the first poll starts a fresh streak: {row:?}"
    );
    assert!(
        row.parked_until.is_some(),
        "the new streak ends at its own re-check: {row:?}"
    );
    assert_auth_state_matches_file(&executor, &path);
}

/// A success and a refusal that commit in one batch: the recovery must
/// keep the history of the refusal the routing observed after it. The row
/// the refusal writes is still in the file, so a later success has a
/// streak to reset instead of renewing the window it already closed.
#[tokio::test]
async fn a_success_and_a_newer_refusal_in_one_batch_keep_the_refusal_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    // A re-check window short enough to wait out inside the test.
    let (mut executor, adapter, _server) =
        fixture_with_leg_state_recheck(Default::default(), &[], Duration::from_millis(500)).await;
    executor.set_leg_state_path(path.clone());
    // One lapsed timed row per leg of "first": the lane knows the key has
    // history, so the success below submits a recovery.
    let seen = SystemTime::now() - Duration::from_secs(2 * 3_600);
    let end = SystemTime::now() - Duration::from_secs(3_600);
    let mut file = llmux_types::LegStateFile::default();
    for id in ["dep0", "dep1"] {
        let mut row = llmux_types::leg_state::AuthRow::parked(id, Some(end), seen);
        row.credential = Some("first".into());
        row.upstream_model = Some("model".into());
        file.auth.push(row);
    }
    std::fs::write(&path, file.to_toml()).unwrap();
    executor.sync_leg_state(&file);
    // Hold the lane so the success's recovery and the refusal it is
    // followed by land in one batch.
    let lane = super::park_lanes().lane(&path);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = true;
    let mut receiver = lane
        .receiver
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
        .unwrap();
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    assert_eq!(executor.park_credential_auth("first"), 2);
    let mut batch = Vec::new();
    while let Ok(queued) = receiver.try_recv() {
        batch.push(queued);
    }
    assert!(
        matches!(&batch[0].operation, ParkOperation::AuthRecovered { .. }),
        "the success is submitted before the refusal"
    );
    let refusal_rows = batch
        .iter()
        .filter(|queued| {
            matches!(&queued.operation, ParkOperation::Row(row) if row.reason == ParkReason::Auth)
        })
        .count();
    assert_eq!(
        refusal_rows, 2,
        "one refusal row per leg of the refused credential"
    );
    let writer = executor.balance_spent_writer().expect("a state writer");
    writer.write_batch(&batch).expect("the batch commits");
    // The drain task's own bookkeeping after a batch commits.
    for queued in &batch {
        lane.untrack_operation(&queued.operation);
    }
    *lane.receiver.lock().unwrap_or_else(|err| err.into_inner()) = Some(receiver);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = false;

    // The refusal's window lapses; no poll runs.
    tokio::time::sleep(Duration::from_millis(900)).await;

    // A re-check succeeds, then a later one is refused.
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep0");
    super::park_writes_idle(&path).await;
    adapter
        .errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::Auth { refreshable: false });
    let response = executor.execute(request()).await.unwrap();
    assert_eq!(response.deployment.as_ref(), "dep2");
    super::park_writes_idle(&path).await;

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file.auth("dep0").expect("the later refusal is recorded");
    assert_eq!(
        row.rechecks, 0,
        "a success after the batched refusal starts a fresh streak: {row:?}"
    );
    assert_auth_state_matches_file(&executor, &path);
}

/// A recovered credential routes again without a poll: the row left the
/// file, so the live auth slot it parked must leave with it instead of
/// holding the leg until a re-read that may be turned off.
#[tokio::test]
async fn a_recovered_credential_routes_again_without_a_poll() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _server) = fixture_with_leg_state(Default::default(), &[]).await;
    executor.set_leg_state_path(path.clone());
    assert_eq!(executor.park_credential_auth("first"), 2);
    super::park_writes_idle(&path).await;
    assert_eq!(executor.leg_state("dep0"), Some(LegState::Parked));

    assert!(
        executor.record_auth_recovery_if_historic("dep0", "first"),
        "the park row the writer just wrote is history"
    );
    super::park_writes_idle(&path).await;

    // No poll runs: the file and the slot alone decide the routing.
    assert!(
        executor.deployment_available(DeploymentIdx(0), InboundFormat::OpenAiChat, 0),
        "the recovered credential is in the buyer's list again"
    );
    assert!(
        !super::park_lanes()
            .lane(&path)
            .auth_history("credential:first"),
        "a key with no row left is no longer history"
    );
    assert_auth_state_matches_file(&executor, &path);
}

/// Auth and cooldown parks of one leg are independent rows. Recovering
/// the credential must not erase the leg's own unexpired cooldown.
#[tokio::test]
async fn auth_recovery_preserves_an_unexpired_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let seen = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000);
    let cooldown_until = SystemTime::now() + Duration::from_secs(3_600);
    let mut seed = llmux_types::LegStateFile::default();
    seed.leg.push(llmux_types::LegRow::parked(
        "dep0",
        ParkReason::Manual,
        Some(cooldown_until),
        seen,
    ));
    std::fs::write(&path, seed.to_toml()).unwrap();
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());

    assert_eq!(executor.park_credential_auth("first"), 2);
    wait_for_park_row(&path, "dep0").await;
    assert!(executor.set_credential_disabled("first", false));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while path.exists()
        && std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains("credential = \"first\"")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the credential's auth rows remained after 5s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let row = file
        .leg("dep0")
        .expect("the leg's own cooldown row survives auth recovery");
    assert_eq!(row.reason, Some(ParkReason::Manual), "{row:?}");
    assert_eq!(row.parked_until, Some(cooldown_until), "{row:?}");
}

/// A state-file poll that runs before this process's auth writer commits
/// must not mistake "not written yet" for "written, then removed".
#[tokio::test]
async fn a_poll_before_the_auth_write_commits_does_not_clear_the_park() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());
    // Queue the credential's auth rows while the writer cannot commit them.
    // This is the one instant the poll and the writer race in production.
    let lock = hold_state_lock(&path);
    assert_eq!(executor.park_credential_auth("first"), 2);
    executor.sync_leg_state(&llmux_types::LegStateFile::default());
    assert_eq!(
        executor.leg_state("dep0"),
        Some(LegState::Parked),
        "a queued auth write is not evidence that the park was removed"
    );
    drop(lock);
}

/// A send that cannot publish the auth row must not leave the row counted
/// as pending. The old order counted after `try_send`; a closed lane made
/// the increment run anyway, leaking a pending key forever, so a poll could
/// never again treat the file's cleared park as the recovery.
#[tokio::test]
async fn an_auth_row_that_cannot_be_queued_leaves_no_pending_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let lane = park_lanes().lane(&path);
    // Close the lane: no drain task can receive the row.
    drop(
        lane.receiver
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take(),
    );
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let key = auth_pending_key("dep0", Some("first"));
    let queued = lane.submit(
        &path,
        ParkOperation::Row(ParkRow::new(
            "dep0",
            "model",
            ParkReason::Auth,
            Some(until),
            Some("first".into()),
            SystemTime::now(),
        )),
        None,
    );
    assert!(
        !queued,
        "a row that cannot reach the queue must be reported as not queued"
    );
    assert!(
        !lane.auth_write_pending(&key),
        "a row that never reached the queue must not stay pending"
    );
}

/// The count is taken before the row is published, so the row is counted
/// from the moment it is queued, not only after the send returns. A poll
/// during that window sees a pending write, and a poll after the writer
/// commits the row reads the park from the file instead of a stale count.
#[tokio::test]
async fn an_auth_row_is_counted_until_the_writer_commits_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let lane = park_lanes().lane(&path);
    let until = SystemTime::now() + Duration::from_secs(3_600);
    let key = auth_pending_key("dep0", Some("first"));
    // Hold the writer's file lock so the queued row cannot commit yet:
    // this pins the window the count must cover.
    let lock = hold_state_lock(&path);
    assert!(
        lane.submit(
            &path,
            ParkOperation::Row(ParkRow::new(
                "dep0",
                "model",
                ParkReason::Auth,
                Some(until),
                Some("first".into()),
                SystemTime::now(),
            )),
            None,
        ),
        "the row is queued"
    );
    assert!(
        lane.auth_write_pending(&key),
        "the row is counted while the writer cannot commit it"
    );
    drop(lock);
    park_writes_idle(&path).await;
    assert!(
        !lane.auth_write_pending(&key),
        "a committed auth row is no longer pending"
    );
    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        file.auth
            .iter()
            .any(|row| row.credential.as_deref() == Some("first")),
        "the queued auth row reached the file: {file:?}"
    );
}

/// The writer applies rows and credential-auth clears in queue order: an
/// auth row queued before the clear cannot commit after it and recreate
/// the park, while a row queued after the clear is a new failure and stays.
#[tokio::test]
async fn a_queued_auth_write_does_not_recreate_a_cleared_park() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let (mut executor, _adapter, _credential, _server) = fixture_full(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
    )
    .await;
    executor.set_leg_state_path(path.clone());
    let writer = executor.balance_spent_writer().expect("a state writer");

    // Hold the writer lock until all three operations are queued. The writer
    // is then forced to prove their order when the lock is released.
    let lock = hold_state_lock(&path);

    let until = SystemTime::now() + Duration::from_secs(3_600);
    writer.record_credential(
        "dep0",
        "model",
        ParkReason::Auth,
        Some(until),
        Some("first".into()),
        None,
    );
    writer.clear_auth("first");
    writer.record_credential(
        "dep1",
        "model",
        ParkReason::Auth,
        Some(until),
        Some("first".into()),
        None,
    );
    drop(lock);
    super::park_writes_idle(&path).await;

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    let ids: Vec<_> = file.auth.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        ["dep1"],
        "the row before the clear must not reappear; the row after it is new: {file:?}"
    );
}

/// A failed write is retried behind the rows queued after the failed
/// batch, so the retried clear is written after a newer auth row. That
/// newer row is a fresh refusal, not one the clear was submitted to end.
/// The retried clear must keep it: erasing it would lose the file's record
/// of a refused credential, and a restart would route it again.
#[test]
fn a_retried_auth_clear_does_not_erase_a_newer_auth_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file(&dir);
    let lane = park_lanes().lane(&path);
    *lane.draining.lock().unwrap_or_else(|err| err.into_inner()) = true;
    let mut receiver = lane
        .receiver
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
        .unwrap();
    let writer = BalanceSpentWriter {
        path: path.clone(),
        lanes: park_lanes(),
    };

    assert!(lane.submit(&path, ParkOperation::ClearAuth("first".into()), None));
    let clear = receiver.try_recv().unwrap();

    // The newer row is queued while the clear is out of the queue and its
    // write fails: the drain reads it before the retried clear.
    let lock = hold_state_lock(&path);
    let until = SystemTime::now() + Duration::from_secs(3_600);
    assert!(lane.submit(
        &path,
        ParkOperation::Row(ParkRow::new(
            "dep0",
            "model",
            ParkReason::Auth,
            Some(until),
            Some("first".into()),
            SystemTime::now(),
        )),
        None,
    ));
    let err = writer
        .write_batch(std::slice::from_ref(&clear))
        .unwrap_err();
    drop(lock);
    lane.requeue_or_report(&path, vec![clear], &err);
    assert!(
        auth_clear_pending(&path, "first"),
        "the failed clear is still pending before its retry"
    );

    lane.drain(path.clone(), receiver);

    let file = llmux_types::LegStateFile::load(&path).unwrap();
    assert!(
        file.auth
            .iter()
            .any(|row| row.id.as_str() == "dep0" && row.credential.as_deref() == Some("first")),
        "a newer auth row must survive the retried clear: {file:?}"
    );
    assert!(
        !auth_clear_pending(&path, "first"),
        "the committed clear must not stay pending"
    );
    assert!(
        !auth_write_pending(&path, &auth_pending_key("dep0", Some("first"))),
        "the committed row must not stay pending"
    );
}

/// The leg-state expiry row the auth-retry tests sync into the executor.
fn expired_free_state_row(id: &str) -> llmux_types::LegStateFile {
    let now = SystemTime::now();
    llmux_types::LegStateFile {
        leg: vec![llmux_types::LegRow {
            id: id.into(),
            state: LegState::Active,
            reason: None,
            park_cause: None,
            drift_cause: None,
            parked_until: None,
            free_until: Some(now - Duration::from_secs(1)),
            free_until_source: Some("expiration_date".into()),
            upstream_model: None,
            credential: None,
            quarantine: false,
            missing_model_park: false,
            observed_at: now,
        }],
        auth: Vec::new(),
        ledger: Vec::new(),
    }
}

/// A refresh decision is made after the upstream answer arrives, not with
/// the expiry snapshot the attempt had when it was selected. If the state
/// file expires the free leg between those two instants, the expired leg is
/// not retried; the next candidate serves instead.
#[tokio::test]
async fn auth_retry_rereads_expiry_changed_after_the_upstream_answer() {
    let (executor, adapter, credential, _server) = fixture_full_billing(
        vec![UpstreamError::Auth { refreshable: true }],
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    let executor = Arc::new(executor);
    let hook_executor = Arc::clone(&executor);
    *adapter.on_parse.lock().unwrap() = Some(Box::new(move || {
        hook_executor.sync_leg_state(&expired_free_state_row("dep0"));
    }));

    let routed = executor.execute(request()).await.unwrap();
    assert_eq!(routed.deployment.as_ref(), "dep1");
    assert_eq!(credential.refreshes.load(Ordering::Relaxed), 0);
    assert_eq!(
        *adapter.calls.lock().unwrap(),
        vec![("dep0".into(), "0".into()), ("dep1".into(), "0".into())],
        "the expired free leg is not retried"
    );
}

/// A committed stream can outlive a leg-state reload. Its fatal auth error
/// must be judged with the expiry visible when the error is observed, not
/// with the snapshot captured when the stream started.
#[tokio::test]
async fn a_committed_stream_auth_error_uses_the_live_leg_expiry() {
    let (mut executor, adapter, _, _server) = fixture_full_billing(
        Vec::new(),
        false,
        [None; 3],
        &[("model", &[0, 1, 2])],
        Default::default(),
        Default::default(),
        false,
        None,
        [None; 3],
        [None; 3],
        [Billing::Free, Billing::Billed, Billing::Billed],
        [None; 3],
    )
    .await;
    let guard = llmux_types::SubscriptionGuard {
        concurrent: 2,
        rpm: 1_000,
        rph: 1_000,
        rpd: 1_000,
        trip_429s: 3,
        trip_file: None,
    };
    let trip = Arc::new(super::trip::AccountTrip::new("first".into(), &guard));
    executor.trips.insert("first".into(), Arc::clone(&trip));
    executor.bindings[0].trip = Some(Arc::clone(&trip));
    executor.bindings[1].trip = Some(Arc::clone(&trip));
    adapter
        .stream_errors
        .lock()
        .unwrap()
        .push_back(UpstreamError::Auth { refreshable: false });

    let routed = executor
        .execute(GatewayRequest {
            stream: true,
            ..request()
        })
        .await
        .unwrap();
    let GatewayResponse::Stream(events) = routed.response else {
        panic!("expected stream")
    };
    tokio::pin!(events);
    assert!(matches!(events.next().await, Some(Ok(_))));

    executor.sync_leg_state(&expired_free_state_row("dep0"));
    assert!(matches!(
        events.next().await,
        Some(Err(UpstreamError::Auth { refreshable: false }))
    ));
    assert!(
        !trip.is_tripped(),
        "an auth error after the free leg expired is not account evidence"
    );
    assert!(
        !executor.bindings[0].disabled.load(Ordering::Relaxed),
        "the shared credential stays enabled"
    );
}

/// A test source that sends a new bearer on every call while naming one
/// account, as an OAuth source does across a reload. Two builds of one
/// account share the counter, so the second build sends its own bearer.
struct RotatingAccount {
    identity: AccountIdentity,
    issued: Arc<AtomicUsize>,
}

#[async_trait]
impl CredentialSource for RotatingAccount {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        Ok(AuthMaterial::Bearer(
            format!("access-{}", self.issued.fetch_add(1, Ordering::Relaxed)).into(),
        ))
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        Ok(())
    }

    fn account_identity(&self) -> Option<AccountIdentity> {
        Some(self.identity.clone())
    }
}

/// A test source that names no account of its own: the trait default compares
/// the material it sends.
struct SentBearer(AuthMaterial);

#[async_trait]
impl CredentialSource for SentBearer {
    fn current(&self) -> Result<AuthMaterial, AuthError> {
        Ok(self.0.clone())
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        Ok(())
    }
}

#[test]
fn an_account_identity_decides_whether_a_rebuilt_leg_carries() {
    let provider = ProviderKind("openai_compat".into());
    let plain: http::Uri = "http://127.0.0.1:9/v1".parse().unwrap();
    let slashed: http::Uri = "http://127.0.0.1:9/v1/".parse().unwrap();
    let other_endpoint: http::Uri = "http://127.0.0.1:9/v2".parse().unwrap();
    let account = |label: &str, issued: &Arc<AtomicUsize>| RotatingAccount {
        identity: AccountIdentity::from_coordinates([label.to_owned()]),
        issued: Arc::clone(issued),
    };
    let headers = http::HeaderMap::new();
    let counter = Arc::new(AtomicUsize::new(0));
    let first = account("account-a", &counter);
    let second = account("account-a", &counter);
    let other = account("account-b", &counter);
    let subject = UpstreamAccount {
        credential: "orca-key",
        provider: &provider,
        base_url: &plain,
        headers: &headers,
        identity: first.account_identity(),
    };

    // Two builds of one account: a new bearer and the endpoint respelled with
    // the trailing slash the adapters trim, so the spend carries.
    assert!(
        first.current().unwrap() != second.current().unwrap(),
        "each build sends its own bearer"
    );
    let rebuilt = UpstreamAccount {
        credential: "orca-key",
        provider: &provider,
        base_url: &slashed,
        headers: &headers,
        identity: second.account_identity(),
    };
    assert!(subject.same_as(&rebuilt));

    // Any other fact about the account starts fresh.
    let replaced = UpstreamAccount {
        credential: "orca-key",
        provider: &provider,
        base_url: &plain,
        headers: &headers,
        identity: other.account_identity(),
    };
    assert!(
        !subject.same_as(&replaced),
        "a different account behind the same credential name starts fresh"
    );
    let renamed = UpstreamAccount {
        credential: "orca-key-b",
        provider: &provider,
        base_url: &plain,
        headers: &headers,
        identity: second.account_identity(),
    };
    assert!(
        !subject.same_as(&renamed),
        "a different credential name starts fresh"
    );
    let moved = UpstreamAccount {
        credential: "orca-key",
        provider: &provider,
        base_url: &other_endpoint,
        headers: &headers,
        identity: second.account_identity(),
    };
    assert!(
        !subject.same_as(&moved),
        "a different endpoint starts fresh"
    );
}

#[test]
fn a_source_without_an_account_identity_is_compared_by_the_material_it_sends() {
    let key = |token: &str| SentBearer(AuthMaterial::Bearer(token.into())).account_identity();
    assert!(key("key-a").is_some());
    assert!(key("key-a") == key("key-a"));
    assert!(key("key-a") != key("key-b"));
}
