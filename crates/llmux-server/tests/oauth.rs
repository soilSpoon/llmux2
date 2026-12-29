use axum::{body::Bytes, routing::post, Json, Router};
use http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use llmux_config::RuntimeConfig;
use llmux_testkit::TestServer;
use serde_json::json;
use std::{
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

fn config(url: &str) -> RuntimeConfig {
    let secrets = tempfile::tempdir().unwrap();
    for (name, value) in [
        ("client", "gateway-key"),
        ("refresh", "refresh-secret"),
        ("secret", "client-secret"),
    ] {
        fs::write(secrets.path().join(name), value).unwrap();
    }
    let path = secrets.path().display();
    RuntimeConfig::parse(&format!(
        r#"
[server]
client_keys = ["file:{path}/client"]
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{url}/token"
client_id = "client-id"
client_secret = "file:{path}/secret"
refresh_token = "file:{path}/refresh"
scopes = ["read", "write"]
refresh_skew_ms = 1000
request_timeout_ms = 2000
[[models]]
name = "model"
[[models.deployments]]
id = "oauth-deployment"
credential = "oauth"
base_url = "{url}/v1"
upstream_model = "upstream"
"#
    ))
    .unwrap()
}

#[tokio::test]
async fn file_rotation_survives_restart_and_resource_is_forwarded() {
    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    let client = secrets.path().join("client");
    fs::write(&refresh, "original").unwrap();
    fs::write(&client, "gateway-key").unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint_hits = hits.clone();
    let upstream = TestServer::start(Router::new().route("/token", post(move |body: String| {
        let hits = endpoint_hits.clone();
        async move {
            let hit = hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let expected = if hit == 0 { "original" } else { "rotated" };
            assert_eq!(body, format!("grant_type=refresh_token&client_id=client-id&refresh_token={expected}&resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
            Json(json!({"access_token":"access", "token_type":"Bearer", "expires_in":3600, "refresh_token":"rotated"}))
        }
    }))).await.unwrap();
    let text = format!(
        r#"
[server]
client_keys = ["file:{}"]
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "client-id"
refresh_token = "file:{}"
resource = "https://api.openai.com/v1"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "oauth"
base_url = "{}/v1"
upstream_model = "upstream"
"#,
        client.display(),
        upstream.url(),
        refresh.display(),
        upstream.url()
    );
    for _ in 0..2 {
        let app = llmux_server::app(RuntimeConfig::parse(&text).unwrap())
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&refresh).unwrap(), "rotated");
        drop(app);
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[tokio::test]
async fn oauth_deployment_uses_initial_access_token() {
    let upstream = TestServer::start(Router::new()
        .route("/token", post(|headers: HeaderMap, body: String| async move {
            assert_eq!(headers[header::CONTENT_TYPE], "application/x-www-form-urlencoded");
            assert_eq!(body, "grant_type=refresh_token&client_id=client-id&refresh_token=refresh-secret&client_secret=client-secret&scope=read+write");
            Json(json!({"access_token":"access-token", "token_type":"Bearer", "expires_in":3600}))
        }))
        .route("/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer access-token");
            assert_eq!(body["model"], "upstream");
            Json(json!({"id":"oauth-response"}))
        }))).await.unwrap();
    let gateway = TestServer::start(llmux_server::app(config(&upstream.url())).await.unwrap())
        .await
        .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llmux-deployment"], "oauth-deployment");
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        r#"{"id":"oauth-response"}"#
    );
}

#[tokio::test]
async fn oauth_shared_file_rotation_keeps_running_gateway_routable() {
    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    fs::write(&refresh, "refresh-secret").unwrap();
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream = TestServer::start(
        Router::new()
            .route(
                "/token",
                post(move |body: String| {
                    let attempts = attempts.clone();
                    async move {
                        let (expected, access, refresh) =
                            match attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                                0 => ("refresh-secret", "initial-access", "first-rotation"),
                                1 => ("first-rotation", "other-access", "other-rotation"),
                                _ => ("other-rotation", "recovered-access", "last-rotation"),
                            };
                        if !body
                            .split('&')
                            .any(|field| field.strip_prefix("refresh_token=") == Some(expected))
                        {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error":"invalid_grant"})),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": access, "token_type": "Bearer",
                                "expires_in": 3600, "refresh_token": refresh
                            })),
                        )
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|headers: HeaderMap| async move {
                    if headers[header::AUTHORIZATION] == "Bearer recovered-access" {
                        (StatusCode::OK, Json(json!({"id":"oauth-response"})))
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    let start = || async {
        let mut cfg = config(&upstream.url());
        let oauth = cfg.oauth.get_mut("oauth").unwrap();
        oauth.refresh_token = fs::read_to_string(&refresh).unwrap().into();
        oauth.refresh_token_path = Some(refresh.clone());
        llmux_server::app(cfg).await.unwrap()
    };
    let first = start().await;
    let _other = start().await;
    let gateway = TestServer::start(first).await.unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    for _ in 0..2 {
        let response = client
            .request(
                Request::post(format!("{}/v1/chat/completions", gateway.url()))
                    .header(header::AUTHORIZATION, "Bearer gateway-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from_static(
                        br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn oauth_adopted_peer_token_retry_timeout_does_not_disable_credential() {
    use std::time::Duration;

    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    fs::write(&refresh, "refresh-secret").unwrap();
    let peer_grants = Arc::new(AtomicUsize::new(0));
    let upstream = TestServer::start(
        Router::new()
            .route(
                "/token",
                post({
                    let refresh = refresh.clone();
                    let peer_grants = peer_grants.clone();
                    move |body: String| {
                        let refresh = refresh.clone();
                        let peer_grants = peer_grants.clone();
                        async move {
                            let token = body
                                .split('&')
                                .find_map(|field| field.strip_prefix("refresh_token="));
                            let (access, rotated) = match token {
                                Some("refresh-secret") => ("old-access", "old-refresh"),
                                Some("old-refresh") => {
                                    fs::write(refresh, "peer-refresh").unwrap();
                                    return (
                                        StatusCode::BAD_REQUEST,
                                        Json(json!({"error":"invalid_grant"})),
                                    );
                                }
                                Some("peer-refresh") => {
                                    if peer_grants.fetch_add(1, Ordering::Relaxed) < 2 {
                                        std::future::pending::<()>().await;
                                    }
                                    ("recovered-access", "next-refresh")
                                }
                                _ => unreachable!("unexpected synthetic token"),
                            };
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": access, "token_type": "Bearer",
                                    "expires_in": 3600, "refresh_token": rotated
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|headers: HeaderMap| async move {
                    if headers[header::AUTHORIZATION] == "Bearer recovered-access" {
                        (StatusCode::OK, Json(json!({"id":"oauth-response"})))
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    let mut cfg = config(&upstream.url());
    let oauth = cfg.oauth.get_mut("oauth").unwrap();
    oauth.refresh_token_path = Some(refresh);
    oauth.request_timeout = Duration::from_secs(1);
    let gateway = TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let send = || {
        client.request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                )))
                .unwrap(),
        )
    };
    let first = send().await.unwrap().status();
    assert_eq!(peer_grants.load(Ordering::Relaxed), 1);
    let second = send().await.unwrap().status();
    assert_eq!(peer_grants.load(Ordering::Relaxed), 2);
    assert_eq!(
        send().await.unwrap().status(),
        StatusCode::OK,
        "credential stayed disabled after two adopted-token grant timeouts"
    );
    assert_eq!(first, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(second, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(peer_grants.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn oauth_shared_file_lock_timeout_does_not_disable_credential() {
    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    fs::write(&refresh, "refresh-secret").unwrap();
    let grants = Arc::new(AtomicUsize::new(0));
    let endpoint_grants = grants.clone();
    let upstream = TestServer::start(
        Router::new()
            .route(
                "/token",
                post(move |body: String| {
                    let grants = endpoint_grants.clone();
                    async move {
                        grants.fetch_add(1, Ordering::Relaxed);
                        let access = if body.split('&').any(|f| f == "refresh_token=refresh-secret")
                        {
                            "initial-access"
                        } else {
                            "recovered-access"
                        };
                        Json(json!({
                            "access_token": access, "token_type": "Bearer",
                            "expires_in": 3600, "refresh_token": "updated-refresh"
                        }))
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|headers: HeaderMap| async move {
                    if headers[header::AUTHORIZATION] == "Bearer recovered-access" {
                        (StatusCode::OK, Json(json!({"id":"oauth-response"})))
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            ),
    )
    .await
    .unwrap();
    let mut cfg = config(&upstream.url());
    let oauth = cfg.oauth.get_mut("oauth").unwrap();
    oauth.refresh_token_path = Some(refresh);
    oauth.request_timeout = std::time::Duration::from_millis(250);
    let gateway = TestServer::start(llmux_server::app(cfg).await.unwrap())
        .await
        .unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(secrets.path().join("refresh.lock"))
        .unwrap();
    lock.lock().unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let send = || {
        client.request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                )))
                .unwrap(),
        )
    };
    let blocked = tokio::time::timeout(std::time::Duration::from_secs(2), send()).await;
    assert_eq!(
        grants.load(Ordering::Relaxed),
        1,
        "only startup may contact the token endpoint while the peer holds the lock"
    );
    drop(lock);
    assert_eq!(
        blocked
            .expect("refresh exceeded its configured timeout")
            .unwrap()
            .status(),
        StatusCode::GATEWAY_TIMEOUT
    );
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn oauth_shared_file_lock_wait_leaves_a_full_grant_timeout() {
    use std::time::Duration;

    fn hold_clock_for_loopback_io() -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || held.recv().ok());
        release
    }

    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    fs::write(&refresh, "refresh-secret").unwrap();
    let lock = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(secrets.path().join("refresh.lock"))
        .unwrap();
    lock.lock().unwrap();
    let clock_guard = Arc::new(std::sync::Mutex::new(None));
    let endpoint_guard = clock_guard.clone();
    let upstream = TestServer::start(Router::new().route(
        "/token",
        post(move |body: String| {
            let clock_guard = endpoint_guard.clone();
            async move {
                if !body
                    .split('&')
                    .any(|field| field == "refresh_token=peer-refresh")
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":"invalid_grant"})),
                    );
                }
                clock_guard.lock().unwrap().take();
                tokio::time::sleep(Duration::from_millis(600)).await;
                clock_guard
                    .lock()
                    .unwrap()
                    .replace(hold_clock_for_loopback_io());
                (
                    StatusCode::OK,
                    Json(json!({
                        "access_token": "access", "token_type": "Bearer",
                        "expires_in": 3600, "refresh_token": "rotated"
                    })),
                )
            }
        }),
    ))
    .await
    .unwrap();
    let mut cfg = config(&upstream.url());
    let oauth = cfg.oauth.get_mut("oauth").unwrap();
    oauth.refresh_token_path = Some(refresh.clone());
    oauth.request_timeout = Duration::from_secs(1);

    let (result, ()) = tokio::join!(llmux_server::app(cfg), async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        fs::write(&refresh, "peer-refresh").unwrap();
        clock_guard
            .lock()
            .unwrap()
            .replace(hold_clock_for_loopback_io());
        drop(lock);
        tokio::time::advance(Duration::from_millis(40)).await;
    });
    clock_guard.lock().unwrap().take();
    assert!(
        result.is_ok(),
        "grant lost its timeout budget to the lock wait"
    );
    assert_eq!(fs::read_to_string(&refresh).unwrap(), "rotated");
}

#[tokio::test]
async fn oauth_startup_degrades_a_refused_or_empty_token_response_without_leaking_secrets() {
    for (status, body) in [
        (
            StatusCode::BAD_REQUEST,
            r#"{"error_description":"refresh-secret client-secret"}"#,
        ),
        (
            StatusCode::OK,
            r#"{"access_token":"","token_type":"Bearer"}"#,
        ),
        (StatusCode::OK, "{}"),
    ] {
        let upstream = TestServer::start(
            Router::new().route("/token", post(move || async move { (status, body) })),
        )
        .await
        .unwrap();
        let gateway = TestServer::start(
            llmux_server::app(config(&upstream.url()))
                .await
                .expect("a refused OAuth sign-in must not end the build"),
        )
        .await
        .unwrap();
        let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
        let response = client
            .request(
                Request::post(format!("{}/v1/chat/completions", gateway.url()))
                    .header(header::AUTHORIZATION, "Bearer gateway-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from_static(
                        br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let text =
            String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
                .to_string();
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "a source with no material fails over: {text}"
        );
        assert!(!text.contains("refresh-secret"), "{text}");
        assert!(!text.contains("client-secret"), "{text}");
        drop(gateway);
    }
}

#[tokio::test]
async fn unopenable_request_log_fails_build_before_credential_refresh() {
    let secrets = tempfile::tempdir().unwrap();
    let refresh = secrets.path().join("refresh");
    let client = secrets.path().join("client");
    fs::write(&refresh, "original").unwrap();
    fs::write(&client, "gateway-key").unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint_hits = hits.clone();
    let upstream = TestServer::start(Router::new().route("/token", post(move || {
        let hits = endpoint_hits.clone();
        async move {
            hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Json(json!({"access_token":"access","token_type":"Bearer","expires_in":3600,"refresh_token":"rotated"}))
        }
    }))).await.unwrap();
    // OpenOptions creates the file but not missing parents, so this open fails.
    let request_log = secrets.path().join("missing").join("requests.jsonl");
    let text = format!(
        r#"
[server]
client_keys = ["file:{}"]
request_log = "{}"
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{}/token"
client_id = "client-id"
refresh_token = "file:{}"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "oauth"
base_url = "{}/v1"
upstream_model = "upstream"
"#,
        client.display(),
        request_log.display(),
        upstream.url(),
        refresh.display(),
        upstream.url()
    );
    llmux_server::app(RuntimeConfig::parse(&text).unwrap())
        .await
        .expect_err("build must fail on an unopenable request log");
    assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(fs::read_to_string(&refresh).unwrap(), "original");
}

#[tokio::test]
async fn oauth_token_field_id_token_is_used_as_bearer() {
    let secrets = tempfile::tempdir().unwrap();
    for (name, value) in [("client", "gateway-key"), ("refresh", "refresh-secret")] {
        fs::write(secrets.path().join(name), value).unwrap();
    }
    let path = secrets.path().display();
    let upstream = TestServer::start(Router::new()
        .route("/token", post(|body: String| async move {
            assert_eq!(body, "grant_type=refresh_token&client_id=client-id&refresh_token=refresh-secret");
            Json(json!({"access_token":"access-token","id_token":"id-token-value","token_type":"Bearer","expires_in":3600}))
        }))
        .route("/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer id-token-value");
            assert_eq!(body["model"], "upstream");
            Json(json!({"id":"oauth-response"}))
        }))).await.unwrap();
    let text = format!(
        r#"
[server]
client_keys = ["file:{path}/client"]
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{url}/token"
client_id = "client-id"
refresh_token = "file:{path}/refresh"
token_field = "id_token"
[[models]]
name = "model"
[[models.deployments]]
id = "oauth-deployment"
credential = "oauth"
base_url = "{url}/v1"
upstream_model = "upstream"
"#,
        path = path,
        url = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&text).unwrap())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn oauth_token_field_missing_field_degrades_without_leaking() {
    let secrets = tempfile::tempdir().unwrap();
    for (name, value) in [("client", "gateway-key"), ("refresh", "refresh-secret")] {
        fs::write(secrets.path().join(name), value).unwrap();
    }
    let path = secrets.path().display();
    let upstream = TestServer::start(Router::new().route(
        "/token",
        post(|| async move {
            Json(json!({"access_token":"access-token","token_type":"Bearer","expires_in":3600}))
        }),
    ))
    .await
    .unwrap();
    let text = format!(
        r#"
[server]
client_keys = ["file:{path}/client"]
[[credentials]]
id = "oauth"
kind = "oauth"
provider = "openai_compat"
token_url = "{url}/token"
client_id = "client-id"
refresh_token = "file:{path}/refresh"
token_field = "id_token"
[[models]]
name = "model"
[[models.deployments]]
id = "deployment"
credential = "oauth"
base_url = "{url}/v1"
upstream_model = "upstream"
"#,
        path = path,
        url = upstream.url()
    );
    let gateway = TestServer::start(
        llmux_server::app(RuntimeConfig::parse(&text).unwrap())
            .await
            .expect("an unusable token field must not end the build"),
    )
    .await
    .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let response = client
        .request(
            Request::post(format!("{}/v1/chat/completions", gateway.url()))
                .header(header::AUTHORIZATION, "Bearer gateway-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"model":"model","messages":[{"role":"user","content":"Hello"}]}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let text = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert!(!text.contains("access-token"), "{text}");
    assert!(!text.contains("refresh-secret"), "{text}");
    drop(gateway);
}
