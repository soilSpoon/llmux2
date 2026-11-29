//! The deployed binary must say which commit it was built from, so
//! "merged but not deployed" is a mechanical check, not a guess.

use axum::body::Bytes;
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::Value;
use std::process::Command;

const CONFIG: &str = r#"
[server]
client_keys = ["env:LLMUX_BUILD_TEST_CLIENT"]
dashboard_key = "env:LLMUX_BUILD_TEST_ADMIN"
[[credentials]]
id = "key"
kind = "api_key"
provider = "openai_compat"
key = "env:LLMUX_BUILD_TEST_PROVIDER"
[[models]]
name = "shared"
[[models.deployments]]
id = "dep"
credential = "key"
base_url = "http://127.0.0.1:9/v1"
upstream_model = "test"
"#;

fn checkout_head() -> String {
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("git is available in test environments");
    assert!(head.status.success(), "tests run from a git checkout");
    String::from_utf8(head.stdout).unwrap().trim().to_string()
}

#[test]
fn build_commit_matches_its_source() {
    let commit = llmux_server::BUILD_SHA;
    match env!("LLMUX_BUILD_SHA_SOURCE") {
        "git" => {
            assert_eq!(commit.len(), 40, "full SHA, got {commit:?}");
            assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()), "{commit:?}");
            assert_eq!(commit, checkout_head());
        }
        // A tarball build passes the commit explicitly, or reports unknown.
        "env" => assert!(!commit.is_empty() && commit != "unknown", "{commit:?}"),
        "unknown" => assert_eq!(commit, "unknown"),
        other => panic!("unexpected build commit source {other:?}"),
    }
    // CI builds from a checkout without an override, so the git path is
    // the one exercised there.
    if std::env::var_os("CI").is_some() {
        assert_eq!(env!("LLMUX_BUILD_SHA_SOURCE"), "git");
    }
}

async fn gateway() -> TestServer {
    std::env::set_var("LLMUX_BUILD_TEST_CLIENT", "client-key");
    std::env::set_var("LLMUX_BUILD_TEST_ADMIN", "admin-key");
    std::env::set_var("LLMUX_BUILD_TEST_PROVIDER", "synthetic-key");
    let router = llmux_server::app(RuntimeConfig::parse(CONFIG).unwrap())
        .await
        .unwrap();
    TestServer::start(router).await.unwrap()
}

async fn get(url: String, key: Option<&str>) -> http::Response<Bytes> {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut request = Request::builder().uri(url);
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let response = client
        .request(request.body(Full::new(Bytes::new())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    http::Response::from_parts(parts, body.collect().await.unwrap().to_bytes())
}

#[tokio::test]
async fn healthz_names_the_build_commit_and_keeps_the_ok_body() {
    let gateway = gateway().await;
    let response = get(format!("{}/healthz", gateway.url()), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-llmux-build").unwrap(),
        llmux_server::BUILD_SHA
    );
    // Deploy, guard, alert and probe all compare the body to exactly `ok`.
    assert_eq!(response.body().as_ref(), b"ok");
}

#[tokio::test]
async fn admin_status_reports_the_build_commit() {
    let gateway = gateway().await;
    let response = get(format!("{}/admin/status", gateway.url()), Some("admin-key")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["commit"], llmux_server::BUILD_SHA);
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn version_flag_prints_the_commit_without_loading_config() {
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_llmux-server"))
            .arg(flag)
            // No llmux.toml here: the flag must not try to load one.
            .current_dir(std::env::temp_dir())
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "llmux-server {} ({})\n",
                env!("CARGO_PKG_VERSION"),
                llmux_server::BUILD_SHA
            ),
            "{flag}"
        );
    }
}
