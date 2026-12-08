use bytes::Bytes;
use http::StatusCode;
use serde::Deserialize;
use std::time::{Duration, SystemTime};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum UpstreamError {
    #[error("rate limited")]
    RateLimited { retry_after: Option<Duration> },
    #[error("quota exhausted")]
    QuotaExhausted { reset_at: Option<SystemTime> },
    /// The credential still has capacity, but this deployment cannot serve
    /// until its own provider window resets.
    #[error("deployment quota exhausted")]
    DeploymentQuotaExhausted { reset_at: Option<SystemTime> },
    /// A 402 from the provider: the credential cannot pay for this request.
    /// `subscription_only` is true when the body says the model needs a
    /// subscription; such a leg is never revived by a periodic re-check.
    /// Without it the balance ran out and the free-limit ledger (G6)
    /// re-checks the credential on a timer. Counts as `QuotaExhausted`.
    #[error("balance spent")]
    BalanceSpent { subscription_only: bool },
    /// The credential is valid but the provider does not provision API
    /// access for this deployment (for example a plan without an API
    /// allowance). Retrying can never succeed until the config or the
    /// plan changes, so the deployment is parked until a reload.
    #[error("deployment not provisioned")]
    NotProvisioned,
    #[error("auth failed")]
    Auth { refreshable: bool },
    #[error("bad request")]
    BadRequest { status: StatusCode, body: Bytes },
    #[error("model not found at deployment")]
    ModelNotFound { status: StatusCode, body: Bytes },
    #[error("context too long")]
    ContextLength,
    #[error("server error ({status})")]
    Server { status: StatusCode, body: Bytes },
    #[error("timeout")]
    Timeout,
    #[error("connect error")]
    Connect,
    #[error("stream broken after {bytes_sent} bytes")]
    StreamBroken { bytes_sent: u64 },
    /// The upstream answered a streaming request with HTTP 200 but not as
    /// an event stream. The gateway refuses that body itself; the upstream
    /// sent no 5xx, so this never counts as one (the automatic 5xx park
    /// of a free leg reads only `Server`). Classified like a broken stream.
    #[error("upstream answered a stream request without an event stream")]
    NonSseStream,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    RateLimited,
    QuotaExhausted,
    NotProvisioned,
    Auth,
    BadRequest,
    ContextLength,
    ServerError,
    Timeout,
    ConnectError,
    StreamBroken,
}

impl UpstreamError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::RateLimited { .. } => ErrorKind::RateLimited,
            Self::QuotaExhausted { .. }
            | Self::DeploymentQuotaExhausted { .. }
            | Self::BalanceSpent { .. } => ErrorKind::QuotaExhausted,
            Self::NotProvisioned => ErrorKind::NotProvisioned,
            Self::Auth { .. } => ErrorKind::Auth,
            Self::BadRequest { .. } | Self::ModelNotFound { .. } => ErrorKind::BadRequest,
            Self::ContextLength => ErrorKind::ContextLength,
            Self::Server { .. } => ErrorKind::ServerError,
            Self::Timeout => ErrorKind::Timeout,
            Self::Connect => ErrorKind::ConnectError,
            Self::StreamBroken { .. } | Self::NonSseStream => ErrorKind::StreamBroken,
        }
    }
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("unsupported inbound format")]
    UnsupportedFormat,
    /// A converting adapter cannot represent this request upstream.
    #[error("request cannot be converted for this deployment")]
    UnsupportedConversion,
    /// The request violates a provider contract that forbids substitution.
    #[error("request violates provider contract")]
    ProviderContractViolation,
    #[error("invalid request body")]
    InvalidBody,
    #[error("invalid upstream URI or request headers")]
    InvalidRequest(#[from] http::Error),
    #[error("invalid upstream URI")]
    InvalidUri(#[from] http::uri::InvalidUri),
    #[error("invalid upstream credential")]
    InvalidAuth,
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("credential is unavailable")]
    Unavailable,
    #[error("credential refresh failed")]
    RefreshFailed,
}
