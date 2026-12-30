//! Serving a port: who gets in, how many, and for how long they may be slow.
//!
//! The three ports of the gateway share nothing but this code: each has its
//! router, its protection and its [`Limits`], and what fills one up does not
//! touch the others. A connection is dealt with in a task of its own:
//!
//! 1. Above `max_connections` a new connection is closed at once. A connection
//!    counts until it is closed, a WebSocket included.
//! 2. The TLS handshake must be over within `handshake_timeout`. On the port of
//!    the agents the certificate then says which node it is
//!    ([`PeerIdentity`]), or the connection is closed.
//! 3. The headers of each request must have arrived within `header_timeout`
//!    of when the gateway began to wait for them. That is also how long a
//!    connection may stay idle between two requests.
//! 4. A peer that takes nothing of what is being written to it for
//!    `write_timeout` is disconnected (see [`stream`]). One that reads slowly
//!    is not, as long as it goes on and the time is not too short to see it.
//!    What the connection was doing is dropped, and with it the call and its
//!    place on the node.
//!
//! How long a body may take is for whoever reads it.
//!
//! [`Stop`] ends it in two steps: first no new connection and no new request,
//! while what is under way goes on; then, nothing.

mod stream;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{Extension, Router};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::agent_link::PeerIdentity;
use crate::throttle::{Counter, is_round};
use crate::tls::node_of;
use stream::Stream;

/// After an `accept` that fails for lack of descriptors: trying again at once
/// would only use the processor.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: usize,
    pub handshake_timeout: Duration,
    pub header_timeout: Duration,
    pub write_timeout: Duration,
}

impl Limits {
    /// The usual times: 10 seconds to say who one is and what one wants, 5
    /// minutes without reading.
    pub fn with_connections(max_connections: usize) -> Self {
        Self {
            max_connections,
            handshake_timeout: Duration::from_secs(10),
            header_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(300),
        }
    }
}

/// What stands between the network and the router of a port.
#[derive(Clone)]
pub enum Protection {
    /// Nothing: for loopback.
    Plain,
    Tls(Arc<ServerConfig>),
    /// TLS in both directions, with a configuration that wants the certificate
    /// of a node. Requests carry the [`PeerIdentity`].
    Nodes(Arc<ServerConfig>),
}

/// The two steps of stopping.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    /// No new connections and no new requests.
    pub gently: CancellationToken,
    /// Every connection is closed, whatever it is doing.
    pub now: CancellationToken,
}

struct Port {
    /// For the log.
    name: &'static str,
    protection: Protection,
    limits: Limits,
    router: Router,
    stop: Stop,
    /// Connections that did not get as far as a request.
    refused: Counter,
}

/// How long a WebSocket may outlive the second step of stopping: it is up to
/// whoever serves it to close it.
const WEBSOCKET_GRACE: Duration = Duration::from_secs(1);

/// Serves `router` on `listener` until told to stop, and returns when the last
/// connection is closed.
pub async fn serve(
    name: &'static str,
    listener: TcpListener,
    protection: Protection,
    limits: Limits,
    router: Router,
    stop: Stop,
) {
    // More than there can be descriptors.
    let max = u32::try_from(limits.max_connections).unwrap_or(u32::MAX);
    let places = Arc::new(Semaphore::new(limits.max_connections));
    let port = Arc::new(Port {
        name,
        protection,
        limits,
        router,
        stop,
        refused: Counter::default(),
    });
    let mut connections = JoinSet::new();
    let (mut turned_away, mut failures) = (0, 0);
    loop {
        let accepted = tokio::select! {
            biased;
            () = port.stop.gently.cancelled() => break,
            () = port.stop.now.cancelled() => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((tcp, peer)) => match Arc::clone(&places).try_acquire_owned() {
                Ok(place) => {
                    let stream = Stream::new(tcp, limits.write_timeout, place);
                    connections.spawn(connection(Arc::clone(&port), stream, peer));
                }
                Err(_) => {
                    turned_away += 1;
                    if is_round(turned_away) {
                        let max = limits.max_connections;
                        tracing::warn!(
                            port = name,
                            max,
                            count = turned_away,
                            "too many connections: a new one was closed"
                        );
                    }
                }
            },
            Err(error) => {
                failures += 1;
                if is_round(failures) {
                    tracing::warn!(port = name, %error, count = failures, "cannot accept a connection");
                }
                sleep(ACCEPT_PAUSE).await;
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    // A WebSocket is out of the hands of the server, and keeps its place until
    // it is closed.
    tokio::select! {
        _ = places.acquire_many(max) => {}
        () = async {
            port.stop.now.cancelled().await;
            sleep(WEBSOCKET_GRACE).await;
        } => {}
    }
}

async fn connection(port: Arc<Port>, stream: Stream, peer: SocketAddr) {
    let serving = async {
        match &port.protection {
            Protection::Plain => requests(&port, stream, port.router.clone(), peer).await,
            Protection::Tls(config) => {
                if let Some(stream) = handshake(&port, config, stream, peer).await {
                    requests(&port, stream, port.router.clone(), peer).await;
                }
            }
            Protection::Nodes(config) => {
                let Some(stream) = handshake(&port, config, stream, peer).await else {
                    return;
                };
                match node_of(stream.get_ref().1.peer_certificates()) {
                    Ok(node) => {
                        let router = port.router.clone().layer(Extension(PeerIdentity(node)));
                        requests(&port, stream, router, peer).await;
                    }
                    Err(error) => port.refuse(peer, &error),
                }
            }
        }
    };
    tokio::select! {
        biased;
        () = port.stop.now.cancelled() => {}
        () = serving => {}
    }
}

impl Port {
    /// Anybody can cause this, as often as they like.
    fn refuse(&self, peer: SocketAddr, reason: &dyn std::fmt::Display) {
        let count = self.refused.next();
        if is_round(count) {
            tracing::warn!(port = self.name, %peer, %reason, count, "connection refused");
        }
    }
}

async fn handshake(
    port: &Port,
    config: &Arc<ServerConfig>,
    stream: Stream,
    peer: SocketAddr,
) -> Option<TlsStream<Stream>> {
    let accepting = TlsAcceptor::from(Arc::clone(config)).accept(stream);
    let shaken = tokio::select! {
        biased;
        () = port.stop.gently.cancelled() => return None,
        shaken = timeout(port.limits.handshake_timeout, accepting) => shaken,
    };
    match shaken {
        Ok(Ok(stream)) => return Some(stream),
        Ok(Err(error)) => port.refuse(peer, &error),
        Err(_) => port.refuse(peer, &"the TLS handshake took too long"),
    }
    None
}

/// Serves one request after another, until either side has had enough.
async fn requests<S>(port: &Port, stream: S, router: Router, peer: SocketAddr)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let serving = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(port.limits.header_timeout)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
        .with_upgrades();
    let mut serving = std::pin::pin!(serving);
    let served = tokio::select! {
        biased;
        () = port.stop.gently.cancelled() => {
            serving.as_mut().graceful_shutdown();
            serving.await
        }
        served = serving.as_mut() => served,
    };
    // Mostly a peer that went away: only who has to look for a fault cares.
    if let Err(error) = served {
        let cause = std::error::Error::source(&error).map(ToString::to_string);
        tracing::debug!(port = port.name, %peer, %error, cause, "connection broken off");
    }
}
