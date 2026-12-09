//! HTTP/1 accept loop and transport admission.

use std::future::Future;
use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::pin::{pin, Pin};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::ConnectInfo;
use axum::serve::Listener;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{service_fn, Service};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::{AppState, IpLimits};

/// The IO owns its slot, including after Hyper hands it to the upgrade task.
struct TcpConnection {
    stream: TcpStream,
    _slot: TcpSlot,
}

struct TcpSlot {
    limits: Arc<IpLimits>,
    ip: IpAddr,
}

impl Drop for TcpSlot {
    fn drop(&mut self) {
        self.limits.release_tcp(self.ip);
    }
}

impl AsyncRead for TcpConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TcpConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub(crate) async fn serve(
    mut listener: TcpListener,
    router: Router,
    state: &AppState,
    signal: impl Future<Output = ()> + Send,
) {
    let mut signal = pin!(signal);
    let mut connections = JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            biased;
            () = &mut signal => break,
            () = state.stopping.cancelled() => break,
            Some(_) = connections.join_next() => continue,
            accepted = Listener::accept(&mut listener) => accepted,
        };
        let ip = peer.ip();
        if !state.ip_limits.acquire_tcp(
            ip,
            state.config.max_tcp_connections,
            state.config.max_tcp_connections_per_ip,
        ) {
            continue;
        }
        let io = TcpConnection {
            stream,
            _slot: TcpSlot {
                limits: state.ip_limits.clone(),
                ip,
            },
        };
        connections.spawn(serve_connection(io, peer, router.clone(), state.clone()));
    }
    drop(listener);
    state.drain().await;
    while connections.join_next().await.is_some() {}
}

async fn serve_connection(io: TcpConnection, peer: SocketAddr, router: Router, state: AppState) {
    let router = TowerToHyperService::new(router);
    let service = service_fn(move |mut req: hyper::Request<Incoming>| {
        req.extensions_mut().insert(ConnectInfo(peer));
        router.call(req)
    });
    let mut conn = pin!(http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(state.config.http_header_timeout)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades());
    let result = tokio::select! {
        result = conn.as_mut() => result,
        () = state.sockets_closing.cancelled() => {
            conn.as_mut().graceful_shutdown();
            conn.await
        }
    };
    if let Err(error) = result {
        tracing::trace!(%error, "HTTP connection ended");
    }
}
