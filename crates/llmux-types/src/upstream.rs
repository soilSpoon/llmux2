//! Shared upstream-endpoint rules: HTTPS everywhere, plain HTTP only to loopback.

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Uri};
use http_body_util::Full;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use std::net::IpAddr;

pub type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Sent on every outbound upstream request: Nous's Cloudflare and Vercel edges
/// answer 403 to a request with no `User-Agent`.
pub const USER_AGENT: &str = concat!("llmux/", env!("CARGO_PKG_VERSION"));

/// Adds [`USER_AGENT`] unless the deployment's own headers already set one.
pub fn default_user_agent(headers: &mut HeaderMap) {
    headers
        .entry(http::header::USER_AGENT)
        .or_insert(HeaderValue::from_static(USER_AGENT));
}

/// Whether a URI host is a loopback IP literal (no `localhost` name lookup).
pub fn host_is_loopback_ip(host: &str) -> bool {
    host.trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Whether an address is not the public internet: loopback, private
/// (RFC 1918 and IPv6 unique-local and link-local), unspecified, multicast,
/// documentation, or a carrier-grade NAT range.
pub fn ip_addr_is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.segments()[0] & 0xfe00 == 0xfc00
                || v6.segments()[0] & 0xffc0 == 0xfe80
        }
    }
}

/// Whether a URI host is an IP literal on a network that is not the public
/// internet. A name is not resolved here: only what the URI itself states.
pub fn host_is_private_ip_literal(host: &str) -> bool {
    host.trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(ip_addr_is_non_public)
}

/// Whether a URI host names the local machine: `localhost` or a loopback IP.
pub fn host_is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether the URI is HTTPS, or plain HTTP to a loopback host (tests only).
pub fn is_https_or_loopback_http(uri: &Uri) -> bool {
    match uri.scheme_str() {
        Some("https") => uri.host().is_some(),
        Some("http") => uri.host().is_some_and(host_is_loopback),
        _ => false,
    }
}

/// One TLS-capable connector for every upstream client.
pub fn https_connector() -> HttpsConnector<HttpConnector> {
    HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build()
}

/// The shared upstream HTTP client (no retry of canceled requests).
pub fn http_client() -> HttpClient {
    Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https_connector())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ip_literals_are_named_as_such() {
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::",
        ] {
            assert!(host_is_private_ip_literal(host), "{host}");
        }
        for host in ["example.com", "8.8.8.8", "1.1.1.1", "2606:4700::1111", ""] {
            assert!(!host_is_private_ip_literal(host), "{host}");
        }
    }

    #[test]
    fn loopback_hosts_and_https_rules() {
        for host in ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]"] {
            assert!(host_is_loopback(host), "{host}");
        }
        for host in [
            "example.com",
            "8.8.8.8",
            "0.0.0.0",
            "localhost.evil.com",
            "",
        ] {
            assert!(!host_is_loopback(host), "{host}");
        }
        for uri in [
            "https://api.example.com/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(is_https_or_loopback_http(&uri.parse().unwrap()), "{uri}");
        }
        for uri in [
            "http://example.com",
            "ftp://127.0.0.1",
            "/relative/path",
            "http://localhost.evil.com",
        ] {
            assert!(!is_https_or_loopback_http(&uri.parse().unwrap()), "{uri}");
        }
    }
}
