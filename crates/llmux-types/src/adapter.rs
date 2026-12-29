use crate::{
    AuthError, BuildError, Deployment, GatewayRequest, GatewayResponse, InboundFormat,
    ProviderKind, UpstreamError,
};
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response};
use hyper::body::Incoming;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Passthrough,
    Convert,
    No,
}

#[derive(Clone, PartialEq)]
pub enum AuthMaterial {
    Bearer(Arc<str>),
    Header {
        name: HeaderName,
        value: HeaderValue,
    },
    /// Several headers one credential needs together, e.g. a token plus the
    /// per-request signature computed over it. Applied in order; later
    /// entries win on the same name.
    Headers(Vec<(HeaderName, HeaderValue)>),
    None,
}

/// What a rebuild compares to decide whether two credential sources stand for
/// the same upstream account. A source that rotates its bearer names the
/// account by coordinates that do not rotate with it, plus the fingerprints of
/// the rotating tokens it has owned; every other source falls back to the
/// material it sends. `same_account` answers the runtime question, while
/// equality compares the two snapshots exactly.
///
/// Deliberately not `Debug` or `Display`: an identity may hold a secret, so it
/// may only ever be compared.
#[derive(Clone, PartialEq)]
pub struct AccountIdentity {
    parts: Vec<IdentityPart>,
    /// Fingerprints of the rotating credential tokens a source has owned,
    /// newest last: the token it read when it started and every rotation it
    /// received afterwards. A source whose token lives in a file the operator
    /// can replace declares one so a rebuild can tell its own rotation from
    /// another login dropped into the same file. Only fingerprints are kept:
    /// the lineage is compared, never shown. `None` means the source names no
    /// lineage and is compared by its coordinates alone; `Some` empty means it
    /// has read no token it can prove, which never stands in for another login.
    lineage: Option<Vec<Arc<str>>>,
}

#[derive(Clone, PartialEq)]
enum IdentityPart {
    Material(AuthMaterial),
    Coordinate(Arc<str>),
}

impl AccountIdentity {
    /// The material a source sends now: how a rebuild compared a credential
    /// before a source could name its account.
    pub fn from_material(material: AuthMaterial) -> Self {
        Self {
            parts: vec![IdentityPart::Material(material)],
            lineage: None,
        }
    }

    /// An account named by coordinates that survive a token rotation, such as
    /// the token endpoint, the client and the refresh token's home.
    pub fn from_coordinates(parts: impl IntoIterator<Item = String>) -> Self {
        Self {
            parts: parts
                .into_iter()
                .map(|part| IdentityPart::Coordinate(part.into()))
                .collect(),
            lineage: None,
        }
    }

    /// Declare the fingerprints of the credential tokens the source has owned,
    /// which also says the source names accounts by its token lineage, not by
    /// its coordinates alone.
    pub fn with_lineage(mut self, tokens: impl IntoIterator<Item = String>) -> Self {
        self.lineage = Some(tokens.into_iter().map(Arc::from).collect());
        self
    }

    /// Whether two identities name the same upstream account. The coordinates
    /// must match. A source that declares a lineage must also share a token
    /// with the other one, so the login that replaced a spent one never stands
    /// in for it, and a source that can prove no token it read never carries
    /// another login's spend. Two identities that declare none compare by
    /// their coordinates alone, as before.
    pub fn same_account(&self, other: &Self) -> bool {
        if self.parts != other.parts {
            return false;
        }
        match (&self.lineage, &other.lineage) {
            (Some(owned), Some(theirs)) => {
                owned.iter().any(|fingerprint| theirs.contains(fingerprint))
            }
            (None, None) => true,
            // One side names a lineage and the other does not: neither is
            // provably the same account, so the allowance starts fresh.
            _ => false,
        }
    }
}

#[async_trait]
pub trait CredentialSource: Send + Sync {
    fn current(&self) -> Result<AuthMaterial, AuthError>;

    async fn refresh(&self) -> Result<(), AuthError>;

    /// The upstream account this source speaks for, when it can name one now.
    /// A rebuild carries a leg's spent allowance only across the same account.
    /// The default is the material the source sends, so a source that cannot
    /// tell its token apart from a rotation keeps the behaviour it had; a
    /// source whose token rotates names its account with `from_coordinates`.
    fn account_identity(&self) -> Option<AccountIdentity> {
        self.current().ok().map(AccountIdentity::from_material)
    }

    /// Whether this source holds no material because its sign-in has not
    /// landed yet. A refused attempt on such a source is not an upstream
    /// refusal, so routing must not park the credential: the next request's
    /// refresh may still sign it in.
    fn awaiting_login(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync + 'static {
    fn kind(&self) -> &ProviderKind;

    fn supports(&self, inbound: InboundFormat) -> Support;

    /// Whether routing may continue to another deployment after this adapter
    /// reports exhausted quota. When this is `false`, the active request stops
    /// after that error and later billed candidates stay blocked while the
    /// quota cooldown is active.
    fn fallback_on_quota_exhausted(&self) -> bool {
        true
    }

    /// Whether a deployment-scoped quota refusal from this deployment belongs
    /// to the exact upstream supply unit (provider, credential, static
    /// headers, base URL, upstream model) rather than only to this configured
    /// row. The default preserves the route-local cooldown contract; an
    /// adapter opts in only when its own provider signal is scoped that way,
    /// and reads the scope from the route identity, never from a provider or
    /// endpoint list.
    fn deployment_quota_parks_supply_unit(&self, _dep: &Deployment) -> bool {
        false
    }

    async fn build_request(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        auth: &AuthMaterial,
    ) -> Result<Request<Bytes>, BuildError>;

    async fn parse_response(
        &self,
        req: &GatewayRequest,
        dep: &Deployment,
        resp: Response<Incoming>,
    ) -> Result<GatewayResponse, UpstreamError>;

    /// Serves the request without an HTTP round trip (for example a local
    /// subprocess). `None`, the default, means the executor sends the request
    /// from `build_request` upstream and calls `parse_response`.
    async fn invoke(
        &self,
        _req: &GatewayRequest,
        _dep: &Deployment,
    ) -> Option<Result<GatewayResponse, UpstreamError>> {
        None
    }

    /// Called when the upstream rejected a request body with `error`.
    /// Returning a corrected body makes the executor resend it to the same
    /// deployment, never to another one; `None`, the default, surfaces the
    /// error. Each call must remove something from the body so retries end.
    fn repair_rejected(&self, _body: &Bytes, _error: &UpstreamError) -> Option<Bytes> {
        None
    }

    fn observe_limits(&self, _headers: &HeaderMap) -> Option<LimitObservation> {
        None
    }

    /// The client-identity tracker this adapter stamps on every request, when
    /// the provider insists on a current app marker. The executor re-reads it
    /// once when the upstream refuses the client version (HTTP 426).
    fn version_tracker(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::client_version::ClientVersionTracker>> {
        None
    }

    /// The same adapter with a client-identity tracker. The default ignores
    /// the tracker: only an adapter whose provider insists on a current app
    /// marker takes one.
    fn with_version_tracker(
        self: std::sync::Arc<Self>,
        _tracker: std::sync::Arc<dyn crate::client_version::ClientVersionTracker>,
    ) -> std::sync::Arc<dyn ProviderAdapter>
    where
        Self: Sized + Send + Sync + 'static,
    {
        self
    }

    /// Provider-side request id found in response `headers`, then in the
    /// response body's `id`/`request_id` when the body is the provider's
    /// own payload. Adapters that synthesize the body must override this
    /// to look at headers only.
    fn upstream_request_id(&self, headers: &HeaderMap, body: Option<&Bytes>) -> Option<Arc<str>> {
        header_request_id(headers).or_else(|| body.and_then(body_request_id))
    }

    /// Bounded provider-native error evidence safe to attach to one attempt's
    /// request log. Implementations must return fixed allowlisted values or a
    /// bounded unknown marker, never arbitrary upstream text.
    fn provider_error_code(
        &self,
        _dep: &Deployment,
        _error: &UpstreamError,
    ) -> Option<&'static str> {
        None
    }

    /// Provider-native model id this adapter puts on one upstream attempt.
    /// Adapters that transform the configured id override this; the default is
    /// the deployment id, resolving the catch-all wildcard to the request model.
    fn upstream_model_for_attempt(&self, req: &GatewayRequest, dep: &Deployment) -> Arc<str> {
        if dep.upstream_model.as_ref() == "*" {
            req.model.clone()
        } else {
            dep.upstream_model.clone()
        }
    }
}

/// Whether this leg pins one upstream model. A `*` row forwards the request's
/// own model (`upstream_model_for_attempt`) and so names no supply unit of its
/// own: a refusal it reports keeps the route-local cooldown.
pub fn pins_upstream_model(dep: &Deployment) -> bool {
    dep.upstream_model.as_ref() != "*"
}

/// Request id carried in upstream response headers.
pub fn header_request_id(headers: &HeaderMap) -> Option<Arc<str>> {
    ["anthropic-request-id", "x-request-id", "request-id"]
        .iter()
        .filter_map(|name| headers.get(*name))
        .filter_map(|value| value.to_str().ok())
        .find(|value| !value.is_empty())
        .map(Arc::from)
}

/// Request id carried in a provider-owned JSON body: `request_id`, `id`,
/// or `error.request_id`.
pub fn body_request_id(body: &Bytes) -> Option<Arc<str>> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    for key in ["request_id", "id"] {
        if let Some(id) = value.get(key).and_then(|v| v.as_str()) {
            if !id.is_empty() {
                return Some(Arc::from(id));
            }
        }
    }
    value
        .get("error")
        .and_then(|error| error.get("request_id"))
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(Arc::from)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitObservation {
    pub remaining_requests: Option<u32>,
    pub remaining_tokens: Option<u32>,
    pub reset_requests: Option<Duration>,
    pub reset_tokens: Option<Duration>,
}

#[derive(Default)]
pub struct ProviderRegistry {
    adapters: HashMap<ProviderKind, Arc<dyn ProviderAdapter>>,
}

impl ProviderRegistry {
    pub fn register(
        &mut self,
        adapter: Arc<dyn ProviderAdapter>,
    ) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.insert(adapter.kind().clone(), adapter)
    }

    pub fn get(&self, kind: &ProviderKind) -> Option<&Arc<dyn ProviderAdapter>> {
        self.adapters.get(kind)
    }
}
