//! On-disk login state for the AutoClaw credential source.
//!
//! The AutoClaw desktop app keeps one signed-in account; this file holds the
//! three values that sign-in produces plus the gateway base URL. The access
//! token is a JWT, so its lifetime comes from the `exp` claim and the state
//! carries no separate expiry. Secrets intentionally do not implement Debug.

use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

pub const AUTOCLAW_API_URL: &str = "https://autoglm-api.autoglm.ai";
/// Refresh endpoint; `agent-refresh` is the fallback the desktop app tries
/// when this one answers `400002`.
pub const AUTOCLAW_REFRESH_PATH: &str = "/userapi/v1/refresh";
pub const AUTOCLAW_AGENT_REFRESH_PATH: &str = "/userapi/v1/agent-refresh";

#[derive(Clone, Serialize, Deserialize)]
pub struct AutoClawState {
    /// Scheme, host and port of the API, e.g. `https://autoglm-api.autoglm.ai`.
    pub api_base_url: String,
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
}

impl AutoClawState {
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        let state: Self = serde_json::from_slice(&bytes).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid AutoClaw state file")
        })?;
        if state.refresh_token.is_empty() || state.device_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AutoClaw state file has no refresh token or device id",
            ));
        }
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "could not encode state"))?;
        crate::atomic_write(path, &bytes)
    }

    /// Unix seconds at which `access_token` stops working, read from its JWT
    /// `exp` claim. `None` when the token is not a JWT or carries no `exp`.
    pub fn access_expires_at(&self) -> Option<u64> {
        jwt_exp(&self.access_token)
    }
}

/// The `exp` claim of an unverified JWT. The signature is not checked: the
/// upstream verifies it, and this only decides when to refresh.
pub fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims
        .get("exp")
        .and_then(serde_json::Value::as_u64)
        .filter(|exp| *exp > 0)
}

fn base64url(input: &str) -> Option<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes().filter(|b| *b != b'=') {
        let value = T.iter().position(|t| *t == byte)? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AutoClawState {
        AutoClawState {
            api_base_url: "http://127.0.0.1:1".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
            device_id: "d".into(),
        }
    }

    #[test]
    fn exp_is_read_from_the_jwt_payload_without_verifying_the_signature() {
        // payloads: {"exp":1900} / {"exp":0} / {"iat":1900} / {"exp":"1900"}
        assert_eq!(jwt_exp("h.eyJleHAiOjE5MDB9.s"), Some(1900));
        assert_eq!(jwt_exp("h.eyJleHAiOjB9.s"), None, "0 is treated as absent");
        assert_eq!(jwt_exp("h.eyJpYXQiOjE5MDB9.s"), None, "no exp claim");
        assert_eq!(
            jwt_exp("h.eyJleHAiOiIxOTAwIn0.s"),
            None,
            "exp must be a number"
        );
        assert_eq!(
            jwt_exp("h.eyJleHAiOjE5MDAwMDAwMH0=.s"),
            Some(190000000),
            "padding is ignored"
        );
        assert_eq!(jwt_exp("not-a-jwt"), None);
        assert_eq!(jwt_exp("h.!!!.s"), None);
    }

    #[test]
    fn save_is_private_and_round_trips_and_rejects_an_incomplete_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        state().save(&path).unwrap();
        assert_eq!(AutoClawState::load(&path).unwrap().device_id, "d");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        AutoClawState {
            refresh_token: String::new(),
            ..state()
        }
        .save(&path)
        .unwrap();
        assert!(AutoClawState::load(&path).is_err());
        assert!(AutoClawState::load(&dir.path().join("missing")).is_err());
    }
}
