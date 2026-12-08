//! Test harness: a gateway on an ephemeral port plus small WS/REST clients.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use gateway::md::L2Book;
use gateway::protocol::{BookSnapshot, ServerMsg};
use gateway::{AppState, Gateway, GatewayConfig};
use http_body_util::BodyExt;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;

pub const TIMEOUT: Duration = Duration::from_secs(10);

pub struct TestServer {
    pub addr: SocketAddr,
    pub router: Router,
    pub state: AppState,
    /// A REST session token; `rest`/`rest_raw` send it.
    pub token: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

pub async fn start(config: GatewayConfig) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let gw = Gateway::start(config).unwrap();
    let router = gw.router();
    let state = gw.state().clone();
    let drain = state.clone();
    let (stop, stopped) = oneshot::channel::<()>();
    let app = router.clone();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
            drain.drain().await;
        })
        .await
        .unwrap();
        gw.shutdown().await;
    });
    let token = new_token(&router).await;
    TestServer {
        addr,
        router,
        state,
        token,
        stop: Some(stop),
        task: Some(task),
    }
}

impl TestServer {
    /// Graceful shutdown; panics if it does not finish in time.
    pub async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(TIMEOUT, self.task.take().unwrap())
            .await
            .expect("graceful shutdown timed out")
            .unwrap();
    }

    /// REST call with this server's default session token.
    pub async fn rest(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        rest_as(&self.router, &self.token, method, uri, body).await
    }

    pub async fn rest_raw(&self, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        rest_raw(&self.router, Some(&self.token), method, uri, body).await
    }

    /// REST call with another caller's token.
    pub async fn rest_as(
        &self,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        rest_as(&self.router, token, method, uri, body).await
    }

    /// A new REST session (a distinct owner).
    pub async fn new_token(&self) -> String {
        new_token(&self.router).await
    }

    pub async fn ws(&self, path: &str) -> Ws {
        let url = format!("ws://{}{}", self.addr, path);
        let (stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Ws { stream }
    }

    /// The server's full mirror book and its feed seq.
    pub fn server_book(&self) -> (L2Book, u64) {
        let snap = self.state.market_data().snapshot(usize::MAX);
        let mut book = L2Book::default();
        book.load(&snap);
        (book, snap.seq)
    }

    pub fn feed_seq(&self) -> u64 {
        self.state.market_data().seqs().0
    }
}

/// REST call without credentials.
pub async fn rest(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    rest_raw(router, None, method, uri, body).await
}

/// REST call as the session `token`.
pub async fn rest_as(
    router: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    rest_raw(router, Some(token), method, uri, body).await
}

/// Creates a REST session and returns its token.
pub async fn new_token(router: &Router) -> String {
    let (status, body) = rest(router, "POST", "/session", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["token"].as_str().unwrap().to_string()
}

pub async fn rest_raw(
    router: &Router,
    token: Option<&str>,
    method: &str,
    uri: &str,
    body: Body,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let req = req.body(body).unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

pub struct Ws {
    pub stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Ws {
    pub async fn send_json(&mut self, v: Value) {
        self.send_text(v.to_string()).await;
    }

    pub async fn send_text(&mut self, text: String) {
        self.stream.send(Message::Text(text.into())).await.unwrap();
    }

    pub async fn send_binary(&mut self, bytes: Vec<u8>) {
        self.stream
            .send(Message::Binary(bytes.into()))
            .await
            .unwrap();
    }

    /// Next data frame, or `None` on timeout/close.
    pub async fn next_frame(&mut self, wait: Duration) -> Option<Message> {
        loop {
            match tokio::time::timeout(wait, self.stream.next()).await {
                Ok(Some(Ok(m @ (Message::Text(_) | Message::Binary(_) | Message::Close(_))))) => {
                    return Some(m)
                }
                Ok(Some(Ok(_))) => continue,
                _ => return None,
            }
        }
    }

    /// Next JSON message; panics on timeout.
    pub async fn recv(&mut self) -> ServerMsg {
        self.try_recv(TIMEOUT).await.expect("no message in time")
    }

    pub async fn try_recv(&mut self, wait: Duration) -> Option<ServerMsg> {
        match self.next_frame(wait).await? {
            Message::Text(t) => Some(serde_json::from_str(&t).expect("valid server JSON")),
            other => panic!("unexpected frame {other:?}"),
        }
    }

    /// Subscribes and returns the initial snapshot.
    pub async fn subscribe(&mut self, conflate_ms: Option<u64>) -> BookSnapshot {
        let mut req = serde_json::json!({"type": "subscribe"});
        if let Some(ms) = conflate_ms {
            req["conflate_ms"] = ms.into();
        }
        self.send_json(req).await;
        match self.recv().await {
            ServerMsg::Snapshot(s) => s,
            other => panic!("expected snapshot, got {other:?}"),
        }
    }
}

/// Deterministic order flow around price 100 for driving the feed.
pub struct Flow(u64);

impl Flow {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A JSON new-order body: mostly limits within `spread` ticks of 100,
    /// some crossing, a few market orders.
    pub fn order(&mut self, cid: u64, spread: u64) -> Value {
        let side = if self.next().is_multiple_of(2) {
            "buy"
        } else {
            "sell"
        };
        let qty = 1 + self.next() % 9;
        if self.next().is_multiple_of(20) {
            return serde_json::json!({"client_order_id": cid, "side": side, "order_type": "market", "qty": qty});
        }
        let off = (self.next() % (2 * spread + 1)) as i64 - spread as i64;
        serde_json::json!({"client_order_id": cid, "side": side, "order_type": "limit", "price": 100 + off, "qty": qty})
    }
}
