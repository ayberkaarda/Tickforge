//! Browser Origin policy for the terminal and state-changing REST routes.

mod common;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use common::{start, TIMEOUT};
use gateway::GatewayConfig;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
use tower::ServiceExt;

#[tokio::test]
async fn websocket_origin_allow_list_covers_both_encodings() {
    let mut config = GatewayConfig::default();
    config.apply_origin_env(|key| match key {
        "TICKFORGE_ALLOWED_ORIGINS" => {
            Some("https://terminal.example.test,http://mybox.lan:3000".to_owned())
        }
        "TICKFORGE_PUBLIC_WS" => Some("wss://192.0.2.10:8443/ws".to_owned()),
        "TICKFORGE_WEB_PORT" => Some("3100".to_owned()),
        _ => None,
    });
    let srv = start(config).await;

    for path in ["/ws", "/ws/bin"] {
        let request = || {
            format!("ws://{}{path}", srv.addr)
                .into_client_request()
                .unwrap()
        };
        for origin in [
            "https://foreign.example.test",
            "null",
            "http://localhost:3001",
        ] {
            let mut req = request();
            req.headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
            let result = tokio::time::timeout(TIMEOUT, tokio_tungstenite::connect_async(req))
                .await
                .unwrap();
            assert!(
                matches!(&result, Err(Error::Http(response)) if response.status() == StatusCode::FORBIDDEN),
                "{path} should reject {origin}: {result:?}"
            );
        }
        for origin in [
            "http://localhost:3000",
            "http://localhost:3100",
            "http://127.0.0.1:3000",
            "http://mybox.lan:3000",
            "https://terminal.example.test",
            "https://192.0.2.10:8443",
            "https://192.0.2.10:3100",
        ] {
            let mut req = request();
            req.headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
            let (_, response) =
                tokio::time::timeout(TIMEOUT, tokio_tungstenite::connect_async(req))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        }
        let mut req = request();
        for _ in 0..2 {
            req.headers_mut()
                .append(header::ORIGIN, "http://localhost:3000".parse().unwrap());
        }
        let result = tokio::time::timeout(TIMEOUT, tokio_tungstenite::connect_async(req))
            .await
            .unwrap();
        assert!(
            matches!(&result, Err(Error::Http(response)) if response.status() == StatusCode::FORBIDDEN),
            "{path} should reject repeated Origin: {result:?}"
        );
        drop(srv.ws(path).await);
    }
    srv.stop().await;
}

#[tokio::test]
async fn websocket_same_host_requires_a_non_loopback_ip_literal() {
    let mut config = GatewayConfig::default();
    config.apply_origin_env(|key| match key {
        "TICKFORGE_PUBLISH_IP" => Some("0.0.0.0".to_owned()),
        "TICKFORGE_PUBLIC_WS" => Some("ws://mybox.lan:8080/ws".to_owned()),
        _ => None,
    });
    let srv = start(config).await;

    for path in ["/ws", "/ws/bin"] {
        for (host, origin, expected) in [
            (
                "Rebound.example.test",
                "http://rebound.example.test:3000",
                StatusCode::FORBIDDEN,
            ),
            ("mybox.lan", "http://mybox.lan:3000", StatusCode::FORBIDDEN),
            ("mybox.lan", "http://mybox.lan:8080", StatusCode::FORBIDDEN),
            ("localhost", "http://localhost:3001", StatusCode::FORBIDDEN),
            (
                "localhost",
                "http://localhost:3000",
                StatusCode::SWITCHING_PROTOCOLS,
            ),
            ("127.0.0.1", "http://127.0.0.1:3001", StatusCode::FORBIDDEN),
            ("[::1]", "http://[::1]:3001", StatusCode::FORBIDDEN),
            (
                "[::ffff:7f00:1]",
                "http://[::ffff:7f00:1]:3001",
                StatusCode::FORBIDDEN,
            ),
            (
                "192.0.2.10",
                "http://192.0.2.10:3000",
                StatusCode::SWITCHING_PROTOCOLS,
            ),
            (
                "[2001:DB8::10]",
                "http://[2001:db8::10]:3000",
                StatusCode::SWITCHING_PROTOCOLS,
            ),
            (
                "192.0.2.10",
                "http://192.0.2.11:3000",
                StatusCode::FORBIDDEN,
            ),
            (
                "192.0.2.10",
                "http://192.0.2.10:3000/path",
                StatusCode::FORBIDDEN,
            ),
            (
                "192.0.2.10",
                "http://foreign.example@192.0.2.10:3000",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let mut req = format!("ws://{host}:{}{path}", srv.addr.port())
                .into_client_request()
                .unwrap();
            req.headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
            let stream = TcpStream::connect(srv.addr).await.unwrap();
            let result =
                tokio::time::timeout(TIMEOUT, tokio_tungstenite::client_async(req, stream))
                    .await
                    .unwrap();
            let status = match result {
                Ok((_, response)) => response.status(),
                Err(Error::Http(response)) => response.status(),
                Err(other) => panic!("unexpected WebSocket error: {other:?}"),
            };
            assert_eq!(status, expected, "{path} Host {host} Origin {origin}");
        }
    }
    srv.stop().await;
}

#[tokio::test]
async fn foreign_rest_origins_are_rejected_before_account_allocation() {
    let srv = start(GatewayConfig {
        max_accounts_per_ip: 2, // One slot is already held by the harness REST session.
        ..GatewayConfig::default()
    })
    .await;
    let request = |method: &str, uri: &str, origin: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "text/plain")
            .header(header::AUTHORIZATION, format!("Bearer {}", srv.token))
            .body(Body::empty())
            .unwrap()
    };
    let foreign = "https://foreign.example.test";
    for (method, uri) in [
        ("POST", "/accounts"),
        ("POST", "/session"),
        ("DELETE", "/session"),
        ("POST", "/orders"),
        ("DELETE", "/orders/1"),
        ("PATCH", "/orders/1"),
    ] {
        let resp = srv
            .router
            .clone()
            .oneshot(request(method, uri, foreign))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
    let resp = srv
        .router
        .clone()
        .oneshot({
            let mut req = request("POST", "/accounts", "http://mybox.lan:3000");
            req.headers_mut()
                .insert(header::HOST, "mybox.lan:8080".parse().unwrap());
            req
        })
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = srv
        .router
        .clone()
        .oneshot(request("POST", "/accounts", "http://localhost:3000"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = srv
        .router
        .clone()
        .oneshot(request("GET", "/book", foreign))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    srv.stop().await;
}
