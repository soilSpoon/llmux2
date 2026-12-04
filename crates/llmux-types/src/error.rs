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
    /// A 402 whose answer does not mention a subscription: the account's
    /// balance ran out. The gateway treats it exactly like
    /// [`Self::QuotaExhausted`] and additionally records the leg as parked
    /// `balance_402` in the runtime leg state file, so a reader can tell a
    /// spent balance from a quota window that refills on its own.
    #[error("balance spent")]
    BalanceSpent { reset_at: Option<SystemTime> },
    /// The credential still has capacity, but this deployment cannot serve
    /// until its own provider window resets.
    #[error("deployment quota exhausted")]
    DeploymentQuotaExhausted { reset_at: Option<SystemTime> },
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
            | Self::BalanceSpent { .. }
            | Self::DeploymentQuotaExhausted { .. } => ErrorKind::QuotaExhausted,
            Self::NotProvisioned => ErrorKind::NotProvisioned,
            Self::Auth { .. } => ErrorKind::Auth,
            Self::BadRequest { .. } | Self::ModelNotFound { .. } => ErrorKind::BadRequest,
            Self::ContextLength => ErrorKind::ContextLength,
            Self::Server { .. } => ErrorKind::ServerError,
            Self::Timeout => ErrorKind::Timeout,
            Self::Connect => ErrorKind::ConnectError,
            Self::StreamBroken { .. } => ErrorKind::StreamBroken,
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
