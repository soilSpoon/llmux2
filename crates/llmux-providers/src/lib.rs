//! Upstream adapters and static-key / OAuth credential sources.

mod acp;
mod acp_agent;
mod anthropic;
mod antigravity;
pub mod autoclaw_portal;
pub mod aws_quick;
mod dahl;
mod deepai;
mod devin_acp;
mod freebuff;
mod freecode;
mod messages;
pub mod nous_portal;
pub mod oauth;
mod openai_compat;
#[cfg(test)]
mod openai_compat_fixture;
mod openai_responses;
pub mod opencode;
pub mod release_bundle;
mod responses;
pub mod retry;
mod sse;
mod truncate;
pub mod version_lane;
pub mod version_tracker;
mod xai;

pub use acp_agent::{AcpAgent, NoAuthSource};
pub use anthropic::Anthropic;
pub use antigravity::{Antigravity, GeminiCli};
pub use autoclaw_portal::{AutoClawPortalConfig, AutoClawPortalSource};
pub use aws_quick::{model_for as aws_quick_model_for, AwsQuick};
pub use dahl::{DahlConfig, DahlCredentialSource};
pub use deepai::DeepAi;
pub use devin_acp::{list_models as list_devin_models, DevinAcp, DevinAcpConfig};
pub use freebuff::Freebuff;
pub use freecode::Freecode;
pub use llmux_types::{parse_devin_models, DevinModel};
pub use openai_compat::{OpenAiCompat, RequestMetadata, StaticKey};
pub use openai_responses::OpenAiResponses;
pub use opencode::OpenCode;
pub use retry::{Retrying, Starter, FIRST_RETRY, MAX_RETRY};
pub use truncate::{truncate_middle, truncate_middle_for_format, Truncated};
pub use xai::Xai;

use llmux_types::{provider, ProviderRegistry};
use std::sync::Arc;

/// Register the adapters whose construction has no process-local or operator
/// configuration. `llmux-server` adds the Devin and agent-CLI bridges and
/// replaces DeepAI Code with its version-tracked form after calling this.
pub fn register_static_adapters(registry: &mut ProviderRegistry) {
    for kind in [
        provider::OPENAI,
        provider::OPENAI_COMPAT,
        provider::DEEPAI_CODE,
        provider::AUTOCLAW,
    ] {
        registry.register(Arc::new(OpenAiCompat::new(kind)));
    }
    registry.register(Arc::new(Anthropic::new(provider::ANTHROPIC)));
    registry.register(Arc::new(OpenAiResponses::new()));
    registry.register(Arc::new(OpenCode::new()));
    registry.register(Arc::new(DeepAi::new()));
    registry.register(Arc::new(Freebuff::new()));
    registry.register(Arc::new(Freecode::new()));
    registry.register(Arc::new(Xai::new()));
    registry.register(Arc::new(Antigravity::new()));
    registry.register(Arc::new(GeminiCli::new()));
    registry.register(Arc::new(AwsQuick::new()));
}

fn upstream_model<'a>(
    req: &'a llmux_types::GatewayRequest,
    dep: &'a llmux_types::Deployment,
) -> &'a str {
    if dep.upstream_model.as_ref() == "*" {
        &req.model
    } else {
        &dep.upstream_model
    }
}
