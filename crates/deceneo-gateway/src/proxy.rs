//! The proxy: takes a call from the queue to the last byte of its answer.
//!
//! The answer of the engine passes through unchanged, byte for byte; a copy is
//! read for the token counts. Of the request only the value of `model` is
//! replaced ([`replace_model`]), and its headers are filtered in both
//! directions: credentials, cookies, hop-by-hop headers and everything
//! called `X-Deceneo-*` stay on their side.
//!
//! [`exchange`] is the life of one call. It talks to the scheduler through the
//! call's ticket (the protocol is in [`crate::scheduler`]) and runs inside
//! the request it serves, with no task of its own: when the client goes away
//! the HTTP server drops it, and with it go the connection to the node and the
//! place in the queue.

mod body;
mod exchange;
mod failure;
mod headers;
mod keys;
mod loading;

use std::time::Duration;

use tokio_rustls::rustls::ClientConfig;

pub use body::{BodyError, Peeked, peek, replace_model};
pub(crate) use exchange::{Exchange, Request};
pub use keys::{NodeKeys, UnusableKey};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection idle for this long is closed. Shorter than the time a node
/// takes to start (about 40 s), so that a call for a node that has restarted
/// never goes out on a connection of its previous boot.
const IDLE_CONNECTION: Duration = Duration::from_secs(20);

/// A machine that lost power says nothing, and an engine that is loading a
/// model says nothing either for minutes. The difference is that the second
/// still answers these probes: after this long in silence, then this often,
/// and the connection is over when this many in a row get no answer.
pub(crate) const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const KEEPALIVE_RETRIES: u32 = 3;

/// The same time in all for what is sent and never acknowledged, when no
/// probes go out. It must not be shorter: Linux would apply it to the probes
/// too, in place of their number.
#[cfg(target_os = "linux")]
const UNACKNOWLEDGED: Duration = Duration::from_secs(60);

/// The HTTP client for the nodes. It goes where it is told: no redirects, no
/// proxy of the system. Only connecting has a time limit, because loading a
/// model can take minutes and an answer even longer. A node that is gone is
/// noticed by the scheduler or, at the latest, by TCP.
///
/// `tls` is made by [`crate::tls::to_nodes`]. This is the only place where the
/// gateway makes such a client, and it must stay so: left to itself `reqwest`
/// looks for the cryptography of the process, and panics without one.
pub fn node_client(tls: ClientConfig) -> reqwest::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(IDLE_CONNECTION)
        .tcp_keepalive(KEEPALIVE_IDLE)
        .tcp_keepalive_interval(KEEPALIVE_INTERVAL)
        .tcp_keepalive_retries(KEEPALIVE_RETRIES);
    #[cfg(target_os = "linux")]
    let builder = builder.tcp_user_timeout(UNACKNOWLEDGED);
    builder.build()
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use deceneo_sim::trusting;
    use tokio::net::TcpListener;

    use super::*;

    /// The kernel says when it will probe a connection on which nothing moves.
    #[tokio::test]
    async fn silent_connections_are_probed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let request = node_client(trusting(&[]))
            .unwrap()
            .get(format!("http://127.0.0.1:{port}"));
        let request = tokio::spawn(request.send());
        let (server, _) = listener.accept().await.unwrap();
        server.readable().await.unwrap();

        // Columns: address, remote address, state (01: established), queues,
        // timer (02: keepalive) and when, in hundredths of a second.
        let timer = || {
            let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
            let line = table.lines().find_map(|line| {
                let columns: Vec<&str> = line.split_whitespace().collect();
                let ours = columns[2].ends_with(&format!(":{port:04X}")) && columns[3] == "01";
                ours.then(|| columns[5].to_owned())
            });
            line.unwrap()
        };
        // Until the request is acknowledged the timer is another.
        while !timer().starts_with("02:") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let when = u64::from_str_radix(timer().split_once(':').unwrap().1, 16).unwrap();
        let idle = KEEPALIVE_IDLE.as_secs() * 100;
        assert!((idle - 200..=idle).contains(&when), "{when}");
        request.abort();
    }
}
