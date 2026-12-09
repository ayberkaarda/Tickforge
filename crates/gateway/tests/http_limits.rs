//! HTTP transport limits through the production accept path.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{start, TIMEOUT};
use gateway::GatewayConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

async fn http(addr: SocketAddr, request: &[u8]) -> TcpStream {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(request).await.unwrap();
    socket
}

#[tokio::test]
async fn tcp_cap_counts_upgraded_sockets_and_releases_on_disconnect() {
    let srv = start(GatewayConfig {
        max_tcp_connections_per_ip: 1,
        ..GatewayConfig::default()
    })
    .await;
    let ws = srv.ws("/ws").await;
    let mut extra = TcpStream::connect(srv.addr).await.unwrap();
    match timeout(Duration::from_secs(2), extra.read(&mut [0])).await {
        Ok(Ok(0)) => {}
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected excess connection to close at accept, got {other:?}"),
    }
    drop(ws);
    timeout(TIMEOUT, async {
        while srv.rest("GET", "/stats", None).await.1["connections"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("socket did not disconnect");

    let mut socket = http(
        srv.addr,
        b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    let mut response = Vec::new();
    timeout(TIMEOUT, socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 "), "{response:?}");
    srv.stop().await;
}

#[tokio::test]
async fn incomplete_http_headers_time_out() {
    let srv = start(GatewayConfig {
        http_header_timeout: Duration::from_millis(100),
        ..GatewayConfig::default()
    })
    .await;
    let mut socket = http(srv.addr, b"GET /health HTTP/1.1\r\nHost: localhost\r\n").await;
    match timeout(Duration::from_secs(2), socket.read(&mut [0])).await {
        Ok(Ok(0)) => {}
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected incomplete headers to close, got {other:?}"),
    }
    srv.stop().await;
}

#[tokio::test]
async fn idle_http_keep_alive_times_out_and_releases_the_tcp_slot() {
    let srv = start(GatewayConfig {
        max_tcp_connections_per_ip: 1,
        http_header_timeout: Duration::from_millis(500),
        ..GatewayConfig::default()
    })
    .await;
    let mut socket = http(srv.addr, b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let mut response = Vec::new();
    timeout(TIMEOUT, async {
        let mut buf = [0; 256];
        while !response.ends_with(br#"{"status":"ok"}"#) {
            let n = socket.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "connection closed before the health response");
            response.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 "));

    let mut byte = [0];
    assert!(
        timeout(Duration::from_millis(25), socket.read(&mut byte))
            .await
            .is_err(),
        "connection did not stay open after the response"
    );
    assert_eq!(
        timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .expect("idle keep-alive did not close")
            .unwrap(),
        0
    );
    drop(srv.ws("/ws").await);
    srv.stop().await;
}

#[tokio::test]
async fn global_tcp_cap_counts_upgrades_and_reopens_after_disconnect() {
    let srv = start(GatewayConfig {
        max_tcp_connections: 1,
        ..GatewayConfig::default()
    })
    .await;
    let ws = srv.ws("/ws").await;
    let mut extra = TcpStream::connect(srv.addr).await.unwrap();
    match timeout(Duration::from_secs(2), extra.read(&mut [0])).await {
        Ok(Ok(0)) => {}
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected excess connection to close at accept, got {other:?}"),
    }
    drop(ws);
    timeout(TIMEOUT, async {
        while srv.rest("GET", "/stats", None).await.1["connections"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("socket did not disconnect");
    drop(srv.ws("/ws").await);
    srv.stop().await;
}

#[tokio::test]
async fn incomplete_http_body_returns_408_and_closes() {
    let srv = start(GatewayConfig {
        http_body_timeout: Duration::from_millis(100),
        ..GatewayConfig::default()
    })
    .await;
    let mut socket = http(
        srv.addr,
        b"POST /session HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{",
    )
    .await;
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), socket.read_to_end(&mut response))
        .await
        .expect("body timeout did not release the connection")
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 408 "), "{response:?}");
    srv.stop().await;
}
