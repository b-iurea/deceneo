//! The port that the whole house can reach: who gets a connection, and for how
//! long.
//!
//! Nothing else protects this port, and a connection costs something before
//! anybody has said a password. So:
//!
//! 1. There are only so many, in all and for one address. When there is no room
//!    the new one gets in, and one that has not signed in is closed: the oldest
//!    of the same address if that has too many, otherwise the oldest of the
//!    address that has the most of these. One that has signed in is never closed
//!    for this, nor one whose password is being checked. So whoever fills the
//!    port up from a few addresses takes the room from himself. From about as
//!    many addresses as there are places (fewer, if the owner's browser holds
//!    several connections before it signs in) he can still close what is new to
//!    all: the owner gets in as long as his browser says who it is, in two round
//!    trips, before the others have filled the whole port again.
//! 2. The TLS handshake, the headers of each request and the body of a form have
//!    a few seconds each. The time for the headers is also how long a connection
//!    may stay idle.
//! 3. No connection lasts for more than a few minutes, whatever it does: this is
//!    for a client that asks and does not read. A browser opens another one and
//!    nobody notices.
//!
//! `serve.rs` of the gateway does much the same for its ports, where an answer
//! can last an hour and a client is known by its key.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::{Extension, Router};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_util::sync::CancellationToken;

use crate::guessing::network_of;
use crate::{Limits, STOP_TIMEOUT};

/// After an `accept` that fails for lack of descriptors: trying again at once
/// would only use the processor.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// How long a request under way may go on when its connection has to end.
const GRACE: Duration = Duration::from_secs(10);
/// Without a connection closed for this long, a flood has ended.
const FLOOD_ENDS: Duration = Duration::from_secs(60);
/// For the first line and the headers. A browser sends to this address also the
/// cookies of the other programs of the same machine.
const MAX_HEADERS: usize = 32 * 1024;

/// Who is at the other end. Every request carries it.
#[derive(Clone)]
pub(crate) struct Visitor {
    pub(crate) address: IpAddr,
    place: Arc<Place>,
}

impl Visitor {
    /// Whether the last request of this connection came from somebody who has
    /// signed in, or whose password is being checked.
    pub(crate) fn is_in(&self, is_in: bool) {
        self.place.is_in.store(is_in, Ordering::Relaxed);
    }
}

struct Port {
    tls: TlsAcceptor,
    limits: Limits,
    router: Router,
    shutdown: CancellationToken,
    /// Connections that did not get as far as a request.
    refused: AtomicU64,
}

/// Serves `router` until told to stop.
pub(crate) async fn serve(
    listener: TcpListener,
    tls: Arc<ServerConfig>,
    limits: Limits,
    router: Router,
    shutdown: CancellationToken,
) {
    let port = Arc::new(Port {
        tls: TlsAcceptor::from(tls),
        limits,
        router,
        shutdown,
        refused: AtomicU64::new(0),
    });
    let places = Places::new(limits);
    let mut connections = JoinSet::new();
    let (mut full, mut failures) = (0, 0);
    loop {
        let accepted = tokio::select! {
            biased;
            () = port.shutdown.cancelled() => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((tcp, peer)) => {
                let address = peer.ip().to_canonical();
                if let Some(place) = places.take(address) {
                    let visitor = Visitor {
                        address,
                        place: Arc::new(place),
                    };
                    connections.spawn(connection(Arc::clone(&port), tcp, visitor));
                } else {
                    full += 1;
                    if is_round(full) {
                        tracing::warn!(%address, count = full, "too many connections: a new one was closed");
                    }
                }
            }
            Err(error) => {
                failures += 1;
                if is_round(failures) {
                    tracing::warn!(%error, count = failures, "cannot accept a connection");
                }
                sleep(ACCEPT_PAUSE).await;
            }
        }
    }
    drop(listener);
    let ended = async { while connections.join_next().await.is_some() {} };
    // Those that are left end here.
    let _ = timeout(STOP_TIMEOUT, ended).await;
}

async fn connection(port: Arc<Port>, tcp: TcpStream, visitor: Visitor) {
    let leave = visitor.place.leave.clone();
    tokio::select! {
        biased;
        () = leave.cancelled() => {}
        () = requests(&port, tcp, visitor) => {}
    }
}

async fn requests(port: &Port, tcp: TcpStream, visitor: Visitor) {
    let address = visitor.address;
    // It can fail only on a socket that is not open any more.
    let _ = tcp.set_nodelay(true);
    let stream = match timeout(port.limits.handshake, port.tls.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return port.refuse(address, &error),
        Err(_) => return port.refuse(address, &"the TLS handshake took too long"),
    };
    let router = port.router.clone().layer(Extension(visitor));
    let serving = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(port.limits.headers)
        .max_buf_size(MAX_HEADERS)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router));
    let mut serving = std::pin::pin!(serving);
    // How it ends is of no interest: mostly somebody who went away.
    tokio::select! {
        biased;
        () = port.shutdown.cancelled() => {}
        () = sleep(port.limits.connection) => {}
        _ = serving.as_mut() => return,
    }
    serving.as_mut().graceful_shutdown();
    let _ = timeout(GRACE, serving).await;
}

impl Port {
    /// Anybody can cause this, as often as they like.
    fn refuse(&self, address: IpAddr, reason: &dyn std::fmt::Display) {
        let count = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
        if is_round(count) {
            tracing::warn!(%address, %reason, count, "connection refused");
        }
    }
}

/// True for 1, 10, 100, ...: when a repeated event is worth a log line.
pub(crate) fn is_round(count: u64) -> bool {
    count
        .checked_ilog10()
        .is_some_and(|digits| count == 10_u64.pow(digits))
}

/// The connections closed to make room, as many as there have been in this
/// flood. The log says only 1, 10, 100, ...: a second flood has to be heard too.
#[derive(Default)]
struct Flood {
    count: u64,
    last: Option<Instant>,
}

impl Flood {
    /// The count with the one that is closed at `now`.
    fn another(&mut self, now: Instant) -> u64 {
        let has_ended = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) >= FLOOD_ENDS);
        if has_ended {
            self.count = 0;
        }
        self.count += 1;
        self.last = Some(now);
        self.count
    }
}

/// Who has a connection now, oldest first.
struct Places {
    limits: Limits,
    taken: Mutex<Vec<Taken>>,
    next: AtomicU64,
    /// Connections closed to make room.
    closed: Mutex<Flood>,
}

struct Taken {
    id: u64,
    /// As it is counted: see [`network_of`].
    address: IpAddr,
    leave: CancellationToken,
    is_in: Arc<AtomicBool>,
}

/// The place of one connection, free again when this is dropped.
struct Place {
    places: Arc<Places>,
    id: u64,
    /// Somebody else needs the place.
    leave: CancellationToken,
    is_in: Arc<AtomicBool>,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.places.taken().retain(|taken| taken.id != self.id);
    }
}

impl Places {
    fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            taken: Mutex::default(),
            next: AtomicU64::new(0),
            closed: Mutex::default(),
        })
    }

    fn taken(&self) -> MutexGuard<'_, Vec<Taken>> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for a new connection, taken from another one if it has to be.
    /// `None` if all those that could be closed have signed in or have a
    /// password being checked.
    fn take(self: &Arc<Self>, address: IpAddr) -> Option<Place> {
        let address = network_of(address);
        let mut taken = self.taken();
        let can_go = |it: &Taken| !it.is_in.load(Ordering::Relaxed);
        let of_address = taken.iter().filter(|it| it.address == address).count();
        let has_too_many = of_address >= self.limits.per_address;
        let mut closed = None;
        if has_too_many || taken.len() >= self.limits.connections {
            // Only those that can go count: else who has the page open would have
            // the most, and lose each new one.
            let of = |address| {
                let of_address = taken.iter().filter(|it| it.address == address);
                of_address.filter(|it| can_go(it)).count()
            };
            let (index, _) = taken
                .iter()
                .enumerate()
                // Of the best ones `max_by_key` gives the last: from here, the oldest.
                .rev()
                .filter(|(_, it)| can_go(it))
                .filter(|(_, it)| !has_too_many || it.address == address)
                .max_by_key(|(_, it)| of(it.address))?;
            let it = taken.remove(index);
            it.leave.cancel();
            closed = Some(it.address);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let place = Place {
            places: Arc::clone(self),
            id,
            leave: CancellationToken::new(),
            is_in: Arc::default(),
        };
        taken.push(Taken {
            id,
            address,
            leave: place.leave.clone(),
            is_in: Arc::clone(&place.is_in),
        });
        drop(taken);
        if let Some(closed_address) = closed {
            let mut flood = self.closed.lock().unwrap_or_else(PoisonError::into_inner);
            let count = flood.another(Instant::now());
            drop(flood);
            // The address is that of the one that was closed, not of the new one.
            if is_round(count) {
                tracing::warn!(%closed_address, count, "too many connections: one was closed to make room");
            }
        }
        Some(place)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn places() -> Arc<Places> {
        Places::new(Limits {
            connections: 6,
            per_address: 3,
            ..Limits::default()
        })
    }

    fn address(n: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, n])
    }

    fn closed(places: &[Place]) -> Vec<bool> {
        places.iter().map(|it| it.leave.is_cancelled()).collect()
    }

    #[test]
    fn an_address_takes_the_room_from_itself() {
        let places = places();
        let other = places.take(address(2)).unwrap();
        let mut one = Vec::new();
        for _ in 0..5 {
            one.push(places.take(address(1)).unwrap());
        }
        assert_eq!(closed(&one), [true, true, false, false, false]);
        assert!(!other.leave.is_cancelled());
        // One that ends leaves its place.
        drop(one.pop());
        one.push(places.take(address(1)).unwrap());
        assert_eq!(closed(&one), [true, true, false, false, false]);
        assert_eq!(places.taken().len(), 4);
    }

    #[test]
    fn when_it_is_full_the_one_with_most_gives_way() {
        let places = places();
        let owner = places.take(address(9)).unwrap();
        let mut others = Vec::new();
        for n in [1, 2, 2, 3, 3] {
            others.push(places.take(address(n)).unwrap());
        }
        let more = places.take(address(4)).unwrap();
        assert_eq!(closed(&others), [false, true, false, false, false]);
        assert!(!owner.leave.is_cancelled());
        assert!(!more.leave.is_cancelled());
    }

    /// Those that cannot be closed do not make an address the one with most: else
    /// the only one to go would be the new one of who has the page open.
    #[test]
    fn an_open_page_does_not_count_against_its_address() {
        let places = places();
        let page: Vec<Place> = (0..2).map(|_| places.take(address(9)).unwrap()).collect();
        for place in &page {
            place.is_in.store(true, Ordering::Relaxed);
        }
        let mut others = Vec::new();
        for n in [1, 2, 3] {
            others.push(places.take(address(n)).unwrap());
        }
        let new = places.take(address(9)).unwrap();
        others.push(places.take(address(4)).unwrap());
        assert_eq!(closed(&others), [true, false, false, false]);
        assert!(!new.leave.is_cancelled());
        assert_eq!(closed(&page), [false, false]);
    }

    #[test]
    fn who_has_signed_in_is_left_alone() {
        let places = places();
        let taken: Vec<Place> = [1, 1, 1, 2, 2, 3]
            .into_iter()
            .map(|n| places.take(address(n)).unwrap())
            .collect();
        for place in &taken[..5] {
            place.is_in.store(true, Ordering::Relaxed);
        }
        assert!(places.take(address(1)).is_none());
        let new = places.take(address(4)).unwrap();
        assert_eq!(closed(&taken), [false, false, false, false, false, true]);
        new.is_in.store(true, Ordering::Relaxed);
        assert!(places.take(address(5)).is_none());
    }

    #[test]
    fn the_count_of_a_flood_starts_again_when_it_has_ended() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut flood = Flood::default();
        assert_eq!(flood.another(at(0)), 1);
        // Less than a minute from the last one: still the same flood.
        assert_eq!(flood.another(at(59)), 2);
        assert_eq!(flood.another(at(118)), 3);
        // A minute without any: the next is the first of another.
        assert_eq!(flood.another(at(178)), 1);
        assert_eq!(flood.another(at(179)), 2);
    }

    #[test]
    fn round_counts() {
        let round: Vec<u64> = (0..=1000).filter(|n| is_round(*n)).collect();
        assert_eq!(round, [1, 10, 100, 1000]);
    }
}
