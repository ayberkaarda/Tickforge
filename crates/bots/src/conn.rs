//! WebSocket plumbing: binary order-entry sockets, JSON market-data sockets,
//! and connecting with exponential backoff.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gateway::protocol::{BinClientMsg, BinServerMsg, ClientMsg, ServerMsg};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;

use crate::rng::Rng;

/// How long one connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// First retry delay; doubles up to [`BACKOFF_MAX`].
pub const BACKOFF_START: Duration = Duration::from_millis(100);
pub const BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Why a connection ended.
#[derive(Debug)]
pub enum ConnError {
    Closed,
    Io(String),
    Decode(String),
    /// The gateway refused the account key (unknown or expired).
    Unauthorized,
}

impl std::fmt::Display for ConnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(f, "connection closed"),
            Self::Io(e) => write!(f, "socket error: {e}"),
            Self::Decode(e) => write!(f, "undecodable message: {e}"),
            Self::Unauthorized => write!(f, "account key refused"),
        }
    }
}

/// An open WebSocket to the gateway.
#[derive(Debug)]
pub struct Conn {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Conn {
    /// Opens `url` (e.g. `ws://host:8080/ws/bin`).
    ///
    /// # Errors
    /// On connect failure or timeout.
    pub async fn connect(url: &str) -> Result<Self, ConnError> {
        match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url)).await {
            Ok(Ok((ws, _))) => Ok(Self { ws }),
            Ok(Err(tungstenite::Error::Http(resp))) if resp.status().as_u16() == 401 => {
                Err(ConnError::Unauthorized)
            }
            Ok(Err(e)) => Err(ConnError::Io(e.to_string())),
            Err(_) => Err(ConnError::Io("connect timed out".into())),
        }
    }

    /// Queues binary messages and flushes them once.
    ///
    /// # Errors
    /// If the socket fails.
    pub async fn send_bin(&mut self, msgs: &[BinClientMsg]) -> Result<(), ConnError> {
        for msg in msgs {
            let bytes = postcard::to_allocvec(msg).map_err(|e| ConnError::Decode(e.to_string()))?;
            self.ws
                .feed(Message::Binary(bytes.into()))
                .await
                .map_err(|e| ConnError::Io(e.to_string()))?;
        }
        self.ws
            .flush()
            .await
            .map_err(|e| ConnError::Io(e.to_string()))
    }

    /// Sends one JSON message.
    ///
    /// # Errors
    /// If the socket fails.
    pub async fn send_json(&mut self, msg: &ClientMsg) -> Result<(), ConnError> {
        let text = serde_json::to_string(msg).map_err(|e| ConnError::Decode(e.to_string()))?;
        self.ws
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| ConnError::Io(e.to_string()))
    }

    /// Next binary server message. Cancel-safe. An undecodable frame is
    /// logged and skipped: reconnecting would cancel every resting order.
    ///
    /// # Errors
    /// On close or socket error.
    pub async fn recv_bin(&mut self) -> Result<BinServerMsg, ConnError> {
        loop {
            match self.next_data().await? {
                Message::Binary(b) => match postcard::from_bytes(&b) {
                    Ok(msg) => return Ok(msg),
                    Err(e) => {
                        tracing::warn!(error = %e, len = b.len(), "skipping undecodable binary message")
                    }
                },
                Message::Text(t) => {
                    tracing::debug!(text = %t.as_str(), "text frame on binary socket")
                }
                _ => {}
            }
        }
    }

    /// Next JSON server message. Cancel-safe. An undecodable message is
    /// logged and skipped.
    ///
    /// # Errors
    /// On close or socket error.
    pub async fn recv_json(&mut self) -> Result<ServerMsg, ConnError> {
        loop {
            if let Message::Text(t) = self.next_data().await? {
                match serde_json::from_str(t.as_str()) {
                    Ok(msg) => return Ok(msg),
                    Err(e) => tracing::warn!(error = %e, "skipping undecodable JSON message"),
                }
            }
        }
    }

    /// Next text/binary frame; pings are answered by the library while reading.
    async fn next_data(&mut self) -> Result<Message, ConnError> {
        loop {
            match self.ws.next().await {
                None | Some(Ok(Message::Close(_))) => return Err(ConnError::Closed),
                Some(Err(e)) => return Err(ConnError::Io(e.to_string())),
                Some(Ok(m @ (Message::Binary(_) | Message::Text(_)))) => return Ok(m),
                Some(Ok(_)) => {}
            }
        }
    }

    /// Sends a close frame and waits briefly for the server's.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = self.ws.close(None).await;
            while let Some(Ok(_)) = self.ws.next().await {}
        })
        .await;
    }
}

/// Exponential backoff with +-25 % jitter.
#[derive(Debug, Clone)]
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: BACKOFF_START,
        }
    }
}

impl Backoff {
    /// The delay to wait now; the following one doubles (capped).
    pub fn next_delay(&mut self, rng: &mut Rng) -> Duration {
        let base = self.next;
        self.next = (self.next * 2).min(BACKOFF_MAX);
        base.mul_f64(rng.uniform(0.75, 1.25))
    }

    pub fn reset(&mut self) {
        self.next = BACKOFF_START;
    }
}

/// A connection that stayed up this long counts as healthy: the next
/// reconnect starts again from [`BACKOFF_START`].
pub const HEALTHY_AFTER: Duration = Duration::from_secs(5);

/// Connects and reconnects one bot. The backoff carries over between
/// connections, so a gateway that accepts and drops at once is not hammered.
#[derive(Debug, Default)]
pub struct Reconnect {
    backoff: Backoff,
    connected_at: Option<tokio::time::Instant>,
}

impl Reconnect {
    /// Connects to `url`, retrying with backoff. After a previous connection
    /// it first waits one backoff step (reset if that connection was healthy).
    /// `None` if `shutdown` fires first.
    pub async fn connect(
        &mut self,
        url: &str,
        name: &str,
        shutdown: &CancellationToken,
        rng: &mut Rng,
    ) -> Option<Conn> {
        self.connect_inner(url, "", None, name, shutdown, rng).await
    }

    /// Like [`Reconnect::connect`] for `base_url` + `path`, bound to the
    /// account in `key`: the same key is reused across reconnects; a new
    /// account is created when there is none yet or the gateway refused it.
    pub async fn connect_bound(
        &mut self,
        base_url: &str,
        path: &str,
        key: &mut Option<String>,
        name: &str,
        shutdown: &CancellationToken,
        rng: &mut Rng,
    ) -> Option<Conn> {
        self.connect_inner(base_url, path, Some(key), name, shutdown, rng)
            .await
    }

    async fn connect_inner(
        &mut self,
        base_url: &str,
        path: &str,
        mut key: Option<&mut Option<String>>,
        name: &str,
        shutdown: &CancellationToken,
        rng: &mut Rng,
    ) -> Option<Conn> {
        if let Some(at) = self.connected_at.take() {
            if at.elapsed() >= HEALTHY_AFTER {
                self.backoff.reset();
            }
            let delay = self.backoff.next_delay(rng);
            tokio::select! {
                () = shutdown.cancelled() => return None,
                () = tokio::time::sleep(delay) => {}
            }
        }
        let mut attempts = 0u32;
        loop {
            let attempt = async {
                let url = match key.as_deref_mut() {
                    None => format!("{base_url}{path}"),
                    Some(slot) => {
                        if slot.is_none() {
                            let created = create_account(base_url).await?;
                            tracing::info!(bot = name, "account created");
                            *slot = Some(created);
                        }
                        let k = slot.as_deref().unwrap_or_default();
                        format!("{base_url}{path}?account_key={k}")
                    }
                };
                match Conn::connect(&url).await {
                    Err(ConnError::Unauthorized) => {
                        if let Some(slot) = key.as_deref_mut() {
                            tracing::info!(
                                bot = name,
                                "account key refused, creating a new account"
                            );
                            *slot = None;
                        }
                        Err(ConnError::Unauthorized)
                    }
                    other => other,
                }
            };
            let res = tokio::select! {
                () = shutdown.cancelled() => return None,
                res = attempt => res,
            };
            match res {
                Ok(conn) => {
                    if attempts > 0 {
                        tracing::info!(bot = name, attempts, "reconnected");
                    }
                    self.connected_at = Some(tokio::time::Instant::now());
                    return Some(conn);
                }
                Err(e) => {
                    attempts += 1;
                    let delay = self.backoff.next_delay(rng);
                    // Quiet while the gateway is still starting; loud once it persists.
                    if attempts % 10 == 1 {
                        tracing::warn!(bot = name, attempts, error = %e, ?delay, "connect failed, retrying");
                    }
                    tokio::select! {
                        () = shutdown.cancelled() => return None,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }
}

/// `POST /accounts` on the gateway at `base_url` (`ws://host:port`); returns
/// the new account key.
///
/// # Errors
/// On a network error, a timeout or a non-201 answer (e.g. `account_limit`).
pub async fn create_account(base_url: &str) -> Result<String, ConnError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let host = base_url
        .strip_prefix("ws://")
        .unwrap_or(base_url)
        .trim_end_matches('/');
    let exchange = async {
        let mut stream = TcpStream::connect(host).await?;
        let request = format!(
            "POST /accounts HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::with_capacity(512);
        stream.take(64 * 1024).read_to_end(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    };
    let response = tokio::time::timeout(CONNECT_TIMEOUT, exchange)
        .await
        .map_err(|_| ConnError::Io("account request timed out".into()))?
        .map_err(|e| ConnError::Io(e.to_string()))?;
    parse_account_response(&response)
}

/// Extracts the key from a raw `201` HTTP response with a JSON body.
fn parse_account_response(raw: &[u8]) -> Result<String, ConnError> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| ConnError::Decode("incomplete HTTP response".into()))?;
    let status = head.split_whitespace().nth(1).unwrap_or_default();
    if status != "201" {
        return Err(ConnError::Io(format!(
            "POST /accounts answered {status}: {}",
            body.trim()
        )));
    }
    let resp: gateway::protocol::AccountResponse =
        serde_json::from_str(body.trim()).map_err(|e| ConnError::Decode(e.to_string()))?;
    if resp.account_key.is_empty() || !resp.account_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ConnError::Decode("account key is not hex".into()));
    }
    Ok(resp.account_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_response_is_parsed_and_errors_are_reported() {
        let ok = b"HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: 50\r\n\r\n{\"account_key\":\"00ff\",\"idle_timeout_s\":1800}";
        assert_eq!(parse_account_response(ok).unwrap(), "00ff");
        let full = b"HTTP/1.1 503 Service Unavailable\r\n\r\n{\"code\":\"account_limit\",\"message\":\"x\"}";
        assert!(matches!(parse_account_response(full), Err(ConnError::Io(m)) if m.contains("503")));
        let bad = b"HTTP/1.1 201 Created\r\n\r\n{\"account_key\":\"../x\",\"idle_timeout_s\":1}";
        assert!(parse_account_response(bad).is_err());
        assert!(parse_account_response(b"HTTP/1.1 201").is_err());
    }

    #[test]
    fn backoff_doubles_with_jitter_and_caps() {
        let mut rng = Rng::new(1);
        let mut b = Backoff::default();
        let delays: Vec<Duration> = (0..10).map(|_| b.next_delay(&mut rng)).collect();
        assert!(delays[0] >= Duration::from_millis(75) && delays[0] <= Duration::from_millis(125));
        assert!(delays[1] >= Duration::from_millis(150) && delays[1] <= Duration::from_millis(250));
        assert!(delays.iter().all(|&d| d <= BACKOFF_MAX.mul_f64(1.25)));
        assert!(delays[9] >= BACKOFF_MAX.mul_f64(0.75));
        b.reset();
        assert!(b.next_delay(&mut rng) <= Duration::from_millis(125));
    }
}
