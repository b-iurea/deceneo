#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The ports of the gateway as a peer finds them: TLS, certificates of the
//! nodes, and the limits on peers that are slow or many.

mod support;

use std::fmt::Debug;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::routing::get;
use bytes::Bytes;
use deceneo_gateway::agent_link::{LinkEvent, LinkOptions, agent_router, close_code};
use deceneo_gateway::proxy::node_client;
use deceneo_gateway::serve::{Limits, Protection, Stop, serve};
use deceneo_gateway::tls;
use deceneo_proto::Welcome;
use deceneo_sim::{Authority, TlsFront, Usage, trusting};
use futures_util::{SinkExt, StreamExt, stream};
use serde_json::{Value, json};
use support::machine::{Files, Link, encrypted, link, say_hello, showing};
use support::*;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::version::TLS12;
use tokio_rustls::rustls::{ClientConfig, ProtocolVersion, RootCertStore, crypto};
use tokio_tungstenite::tungstenite::Message as Frame;

/// Longer than any test: what is over within `WAIT` is not over because of
/// these.
const PATIENT: Limits = Limits {
    max_connections: 100,
    handshake_timeout: Duration::from_secs(60),
    header_timeout: Duration::from_secs(60),
    write_timeout: Duration::from_secs(60),
};

struct Port {
    addr: SocketAddr,
    stop: Stop,
    served: JoinHandle<()>,
}

impl Port {
    async fn open(protection: Protection, limits: Limits, router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Stop::default();
        let served = tokio::spawn(serve(
            "test",
            listener,
            protection,
            limits,
            router,
            stop.clone(),
        ));
        Self { addr, stop, served }
    }

    async fn plain(limits: Limits, router: Router) -> Self {
        Self::open(Protection::Plain, limits, router).await
    }

    async fn connect(&self) -> TcpStream {
        TcpStream::connect(self.addr).await.unwrap()
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.served.abort();
    }
}

fn hello() -> Router {
    Router::new().route("/", get(|| async { "hello" }))
}

async fn ask(stream: &mut (impl AsyncWrite + Unpin)) {
    let request = b"GET / HTTP/1.1\r\nhost: gateway\r\n\r\n";
    stream.write_all(request).await.unwrap();
}

/// Reads until `text` has arrived.
async fn expect(stream: &mut (impl AsyncRead + Unpin), text: &str) {
    let mut read = Vec::new();
    while !String::from_utf8_lossy(&read).contains(text) {
        let count = within(stream.read_buf(&mut read)).await.unwrap();
        assert!(count > 0, "over: {}", String::from_utf8_lossy(&read));
    }
}

/// Waits for the gateway to close the connection without another byte.
async fn expect_end(stream: &mut (impl AsyncRead + Unpin)) {
    let mut rest = Vec::new();
    // A reset is an end too.
    let _ = within(stream.read_to_end(&mut rest)).await;
    assert_eq!(String::from_utf8_lossy(&rest), "");
}

// TLS.

fn for_clients(ca: &Authority) -> Protection {
    let files = Files::new();
    let (cert, key) = files.identity(&ca.issue(&["127.0.0.1"], Usage::Server));
    Protection::Tls(tls::for_clients(&cert, &key).unwrap())
}

fn for_agents(ca: &Authority) -> Protection {
    let files = Files::new();
    let (cert, key) = files.identity(&ca.issue(&["127.0.0.1"], Usage::Server));
    let authority = files.write("ca.pem", &ca.pem(), 0o644);
    Protection::Nodes(tls::for_agents(&cert, &key, &authority).unwrap())
}

#[tokio::test]
async fn clients_are_served_over_tls_1_3_alone() {
    let ca = Authority::new("ours");
    let port = Port::open(for_clients(&ca), PATIENT, hello()).await;

    let mut stream = encrypted(port.addr, trusting(&[&ca])).await.unwrap();
    let session = stream.get_ref().1;
    assert_eq!(session.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    ask(&mut stream).await;
    expect(&mut stream, "hello").await;

    // One that would rather speak HTTP/2 is told that it cannot.
    let mut config = trusting(&[&ca]);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let stream = encrypted(port.addr, config).await.unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));

    // Who does not trust the authority does not go on.
    let other = Authority::new("other");
    let error = encrypted(port.addr, trusting(&[&other])).await.unwrap_err();
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");

    // An old protocol gets nowhere, and neither does none at all.
    let mut roots = RootCertStore::empty();
    let authority = CertificateDer::from_pem_slice(ca.pem().as_bytes()).unwrap();
    roots.add(authority).unwrap();
    #[expect(deprecated, reason = "the provider of the project")]
    let provider = Arc::new(crypto::ring::default_provider());
    let old = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let error = encrypted(port.addr, old).await.unwrap_err();
    assert!(error.to_string().contains("ProtocolVersion"), "{error}");

    let mut clear = port.connect().await;
    ask(&mut clear).await;
    let mut answer = Vec::new();
    let _ = within(clear.read_to_end(&mut answer)).await;
    assert!(!String::from_utf8_lossy(&answer).contains("HTTP"));
}

/// The key goes with the certificate, and nobody else on the machine can read
/// it. No error repeats it.
#[test]
fn unusable_files_are_refused_by_name() {
    let ca = Authority::new("ours");
    let files = Files::new();
    let identity = ca.issue(&["gateway"], Usage::Server);
    let secret = identity.key.lines().nth(1).unwrap().to_owned();
    let (cert, key) = files.identity(&identity);
    assert!(tls::for_clients(&cert, &key).is_ok());

    let other_key = ca.issue(&["gateway"], Usage::Server).key;
    let open = files.write("open.pem", &identity.key, 0o604);
    let foreign = files.write("foreign.pem", &other_key, 0o600);
    let damaged = files.write("damaged.pem", &identity.key[..60], 0o600);
    let missing = files.path("missing.pem");
    for (cert, key, reason) in [
        (&cert, &open, "every user of this machine"),
        (&cert, &foreign, "do not go together"),
        (&cert, &damaged, "no usable private key"),
        (&cert, &missing, "cannot read"),
        (&missing, &key, "cannot read"),
        (&key, &key, "no certificate"),
    ] {
        let error = format!("{:#}", tls::for_clients(cert, key).unwrap_err());
        assert!(error.contains(reason), "{reason}: {error}");
        assert!(error.contains(".pem"), "{error}");
        assert!(!error.contains(&secret), "{error}");
    }
}

/// Nodes are reached if the internal authority vouches for them, and only
/// then. And no other part of the process has to prepare anything first: no
/// provider is installed in this test binary.
#[tokio::test]
async fn nodes_are_checked_against_the_internal_authority() {
    let (ours, other) = (Authority::new("ours"), Authority::new("other"));
    let engine = engine().await;
    let files = Files::new();
    let ca = files.write("ca.pem", &ours.pem(), 0o644);
    let client = node_client(tls::to_nodes(Some(&ca)).unwrap()).unwrap();
    assert!(crypto::CryptoProvider::get_default().is_none());

    for (signer, name, reached) in [
        (&ours, "127.0.0.1", true),
        (&other, "127.0.0.1", false),
        // Another machine of the same network.
        (&ours, "node-b", false),
    ] {
        let front = TlsFront::start(&engine.url(), &signer.issue(&[name], Usage::Server)).await;
        let answer = within(client.get(format!("{}/health", front.url())).send()).await;
        assert_eq!(answer.is_ok(), reached, "{answer:?}");
    }
}

// The nodes.

async fn agents_port(ca: &Authority) -> (Port, mpsc::Receiver<LinkEvent>) {
    let welcome = Welcome {
        heartbeat_s: 10,
        telemetry_s: 30,
        idle_timeout_s: 900,
        orphan_timeout_s: 1800,
    };
    let options = LinkOptions::production(&welcome);
    let (events_tx, events) = mpsc::channel(16);
    let router = agent_router(events_tx, watch::channel(welcome).1, options);
    (Port::open(for_agents(ca), PATIENT, router).await, events)
}

/// The code of the close frame, after whatever comes before it.
async fn close_code_of(link: &mut Link) -> u16 {
    loop {
        match within(link.next()).await {
            Some(Ok(Frame::Close(Some(frame)))) => return frame.code.into(),
            Some(Ok(_)) => {}
            other => panic!("no close frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_certificate_says_which_node_it_is() {
    let ca = Authority::new("ours");
    let (port, mut events) = agents_port(&ca).await;
    let identity = |names: &[&str], usage| ca.issue(names, usage);

    // Made for clients, or for anything. An address besides the name is fine:
    // the same certificate may serve llama-swap.
    for (node, identity) in [
        ("node-a", identity(&["node-a"], Usage::Client)),
        ("node-b", identity(&["node-b"], Usage::Any)),
        ("node-c", identity(&["node-c", "203.0.113.3"], Usage::Any)),
    ] {
        let mut link = link(port.addr, showing(&ca, Some(&identity)))
            .await
            .unwrap();
        say_hello(&mut link, node).await;
        let Some(LinkEvent::Connected { node: id, .. }) = within(events.recv()).await else {
            panic!("{node} is not connected");
        };
        assert_eq!(id.as_str(), node);
        drop(link);
        let event = within(events.recv()).await;
        assert!(matches!(event, Some(LinkEvent::Disconnected { .. })));
    }

    // The name in the hello cannot be another.
    let a = identity(&["node-a"], Usage::Client);
    let mut as_b = link(port.addr, showing(&ca, Some(&a))).await.unwrap();
    say_hello(&mut as_b, "node-b").await;
    assert_eq!(
        close_code_of(&mut as_b).await,
        close_code::IDENTITY_MISMATCH
    );

    let other = Authority::new("other");
    let mut accepted = Vec::new();
    for (case, identity) in [
        ("no certificate", None),
        (
            "another authority",
            Some(other.issue(&["node-a"], Usage::Client)),
        ),
        ("for servers", Some(identity(&["node-a"], Usage::Server))),
        ("no name", Some(identity(&[], Usage::Client))),
        (
            "only an address",
            Some(identity(&["203.0.113.1"], Usage::Any)),
        ),
        (
            "two names",
            Some(identity(&["node-a", "node-b"], Usage::Client)),
        ),
        (
            "the same name twice",
            Some(identity(&["node-a", "node-a"], Usage::Client)),
        ),
        // The second one counts even if it is not a name at all.
        (
            "a name and a wildcard",
            Some(identity(&["node-a", "*.lan"], Usage::Client)),
        ),
        (
            "a wildcard and a name",
            Some(identity(&["*.lan", "node-a"], Usage::Client)),
        ),
        (
            "a name and some text",
            Some(identity(&["node-a", "not a name"], Usage::Client)),
        ),
        (
            "a name and a mistake",
            Some(identity(&["node-a", "node_b!"], Usage::Client)),
        ),
        ("some text", Some(identity(&["not a name"], Usage::Client))),
        // That address is what the gateway asks about to be told the names.
        (
            "an address that is none",
            Some(identity(&["node-a", "node-b", "0.0.0.0"], Usage::Client)),
        ),
        ("not an id", Some(identity(&["Node-A"], Usage::Client))),
        ("a wildcard", Some(identity(&["*.nodes"], Usage::Client))),
    ] {
        // With TLS 1.3 a client learns that it is refused when it reads.
        let refused = link(port.addr, showing(&ca, identity.as_ref())).await;
        if refused.is_ok() {
            accepted.push(case);
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:?}");
    assert!(events.try_recv().is_err());
}

/// The lines logged at `info` or above by all the tests here. A subscriber for
/// one test alone would miss what another test has logged first.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Those about `node` since the last time.
fn logged_about(node: &str) -> Vec<String> {
    let mut lines = LINES.lock().unwrap();
    let (these, rest) = lines.drain(..).partition(|line| line.contains(node));
    *lines = rest;
    these
}

struct Lines;

impl tracing::Subscriber for Lines {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn Debug) {
                self.0 += &format!("{field}={value:?} ");
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        LINES.lock().unwrap().push(text.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The scheduler sends away who is not in the configuration: here through the
/// real port, and for a node that is taken out while it is connected.
#[tokio::test]
async fn a_node_that_is_not_in_the_configuration_is_sent_away() {
    tracing::subscriber::set_global_default(Lines).unwrap();
    let nodes = |ids: &[&str]| {
        let nodes: Vec<_> = ids
            .iter()
            .map(|id| (*id, "http://127.0.0.1:9".to_owned()))
            .collect();
        config(&nodes)
    };
    let gateway = Setup::new(nodes(&["taken-out", "left-alone"]))
        .start()
        .await;
    let ca = Authority::new("ours");
    let welcome = Welcome {
        heartbeat_s: 10,
        telemetry_s: 30,
        idle_timeout_s: 900,
        orphan_timeout_s: 1800,
    };
    let options = LinkOptions::production(&welcome);
    let router = agent_router(
        gateway.scheduler.link_events(),
        watch::channel(welcome).1,
        options,
    );
    let port = Port::open(for_agents(&ca), PATIENT, router).await;
    let connect = async |node: &str| {
        let identity = ca.issue(&[node], Usage::Client);
        let mut link = link(port.addr, showing(&ca, Some(&identity)))
            .await
            .unwrap();
        say_hello(&mut link, node).await;
        link
    };

    // It comes back for as long as it is on: the log says so once.
    for attempt in 0..4 {
        let mut stranger = connect("never-there").await;
        assert_eq!(close_code_of(&mut stranger).await, close_code::UNKNOWN_NODE);
        let logged = logged_about("never-there");
        assert_eq!(logged.len(), usize::from(attempt == 0), "{logged:?}");
    }

    let mut a = connect("taken-out").await;
    let mut b = connect("left-alone").await;
    let ready = json!({"type": "inference", "ready": true, "models": [], "in_flight": 0});
    for (link, node) in [(&mut a, "taken-out"), (&mut b, "left-alone")] {
        link.send(Frame::text(ready.to_string())).await.unwrap();
        gateway.until_ready(node).await;
    }
    assert!(
        logged_about("taken-out")
            .iter()
            .any(|line| line.contains("agent connected"))
    );
    gateway.replace_config(nodes(&["left-alone"])).await;
    assert_eq!(close_code_of(&mut a).await, close_code::UNKNOWN_NODE);
    // Something has changed: the log says it again, once.
    for (node, said) in [
        ("taken-out", 2),
        ("taken-out", 0),
        ("never-there", 1),
        ("never-there", 0),
    ] {
        let mut link = connect(node).await;
        assert_eq!(close_code_of(&mut link).await, close_code::UNKNOWN_NODE);
        let logged = logged_about(node);
        assert_eq!(logged.len(), said, "{logged:?}");
    }
    // The other one has not noticed. Put back, the node is welcome.
    gateway.until_ready("left-alone").await;
    gateway
        .replace_config(nodes(&["taken-out", "left-alone"]))
        .await;
    let mut a = connect("taken-out").await;
    a.send(Frame::text(ready.to_string())).await.unwrap();
    gateway.until_ready("taken-out").await;
}

// Slow peers.

#[tokio::test]
async fn a_handshake_that_does_not_end_is_cut() {
    let ca = Authority::new("ours");
    let limits = Limits {
        handshake_timeout: Duration::from_millis(100),
        ..PATIENT
    };
    let port = Port::open(for_clients(&ca), limits, hello()).await;
    let mut silent = port.connect().await;
    let mut halfway = port.connect().await;
    // The beginning of a record that never comes.
    halfway.write_all(&[22, 3, 1, 2, 0, 1]).await.unwrap();
    expect_end(&mut silent).await;
    expect_end(&mut halfway).await;
}

#[tokio::test]
async fn headers_that_do_not_end_are_cut() {
    let limits = Limits {
        header_timeout: Duration::from_millis(150),
        ..PATIENT
    };
    let port = Port::plain(limits, hello()).await;
    let mut silent = port.connect().await;
    // Sending a little now and then does not help.
    let mut dribbling = port.connect().await;
    let dribble = tokio::spawn(async move {
        dribbling.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        let started = Instant::now();
        while dribbling.write_all(b"x: y\r\n").await.is_ok() {
            assert!(started.elapsed() < WAIT, "nobody stops it");
            sleep(Duration::from_millis(20)).await;
        }
    });
    expect_end(&mut silent).await;
    dribble.await.unwrap();

    // A connection serves several requests, and an idle one is closed.
    let mut busy = port.connect().await;
    for _ in 0..3 {
        ask(&mut busy).await;
        expect(&mut busy, "hello").await;
        sleep(Duration::from_millis(50)).await;
    }
    expect_end(&mut busy).await;
}

/// The next connection after the last place is closed at once; who is inside
/// does not notice, and a place that is given back can be taken.
#[tokio::test]
async fn connections_above_the_limit_are_closed_at_once() {
    let limits = Limits {
        max_connections: 2,
        ..PATIENT
    };
    let port = Port::plain(limits, hello()).await;
    let mut first = port.connect().await;
    ask(&mut first).await;
    expect(&mut first, "hello").await;
    // A place is taken by who says nothing too.
    let silent = port.connect().await;
    let mut third = port.connect().await;
    expect_end(&mut third).await;
    ask(&mut first).await;
    expect(&mut first, "hello").await;

    drop(silent);
    eventually("the place is free", || async {
        let mut next = port.connect().await;
        let request = b"GET / HTTP/1.1\r\nhost: gateway\r\n\r\n";
        let mut answer = [0; 8];
        next.write_all(request).await.is_ok() && within(next.read_exact(&mut answer)).await.is_ok()
    })
    .await;
}

/// The connection of an agent leaves the HTTP server when it becomes a
/// WebSocket. It must keep its place all the same.
#[tokio::test]
async fn an_open_websocket_keeps_its_place() {
    let ca = Authority::new("ours");
    let welcome = Welcome {
        heartbeat_s: 10,
        telemetry_s: 30,
        idle_timeout_s: 900,
        orphan_timeout_s: 1800,
    };
    let options = LinkOptions::production(&welcome);
    let (events_tx, mut events) = mpsc::channel(16);
    let limits = Limits {
        max_connections: 1,
        ..PATIENT
    };
    let router = agent_router(events_tx, watch::channel(welcome).1, options);
    let port = Port::open(for_agents(&ca), limits, router).await;
    let node_a = ca.issue(&["node-a"], Usage::Client);
    let mut first = link(port.addr, showing(&ca, Some(&node_a))).await.unwrap();
    say_hello(&mut first, "node-a").await;
    let connected = within(events.recv()).await;
    assert!(matches!(connected, Some(LinkEvent::Connected { .. })));

    let node_b = ca.issue(&["node-b"], Usage::Client);
    assert!(
        encrypted(port.addr, showing(&ca, Some(&node_b)))
            .await
            .is_err()
    );
    drop(first);
    let gone = within(events.recv()).await;
    assert!(matches!(gone, Some(LinkEvent::Disconnected { .. })));
    eventually("the place is free", || async {
        encrypted(port.addr, showing(&ca, Some(&node_b)))
            .await
            .is_ok()
    })
    .await;
}

/// An answer without end, as fast as it is read, that says when it is dropped.
fn endless() -> (Router, mpsc::UnboundedReceiver<()>) {
    struct Told(mpsc::UnboundedSender<()>);
    impl Drop for Told {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let (dropped_tx, dropped) = mpsc::unbounded_channel();
    let router = Router::new().route(
        "/",
        get(move || {
            let told = Told(dropped_tx.clone());
            async move {
                let piece = Bytes::from(vec![b'x'; 16 * 1024]);
                Body::from_stream(stream::repeat_with(move || {
                    let _told = &told;
                    Ok::<_, std::io::Error>(piece.clone())
                }))
            }
        }),
    );
    (router, dropped)
}

#[tokio::test]
async fn a_client_that_stops_reading_is_disconnected() {
    let limits = Limits {
        write_timeout: Duration::from_millis(300),
        ..PATIENT
    };
    let (router, mut dropped) = endless();
    let port = Port::plain(limits, router).await;
    let mut stuck = port.connect().await;
    ask(&mut stuck).await;
    // It begins to read, and stops.
    let mut some = vec![0; 100_000];
    within(stuck.read_exact(&mut some)).await.unwrap();
    assert!(dropped.try_recv().is_err());
    within(dropped.recv()).await.unwrap();
}

/// Reading at a tenth of what fills the buffers in the time allowed, for much
/// longer than that time.
#[tokio::test]
async fn a_client_that_reads_slowly_is_left_alone() {
    let limits = Limits {
        write_timeout: Duration::from_millis(500),
        ..PATIENT
    };
    let (router, mut dropped) = endless();
    let port = Port::plain(limits, router).await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 * 1024).unwrap();
    let mut slow = socket.connect(port.addr).await.unwrap();
    ask(&mut slow).await;
    let started = Instant::now();
    let mut some = vec![0; 32 * 1024];
    while started.elapsed() < Duration::from_millis(1600) {
        within(slow.read_exact(&mut some)).await.unwrap();
        assert!(dropped.try_recv().is_err(), "after {:?}", started.elapsed());
        sleep(Duration::from_millis(40)).await;
    }
    drop(slow);
    within(dropped.recv()).await.unwrap();
}

/// The kernel says when it will probe a connection on which nothing moves.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn silent_connections_are_probed() {
    let port = Port::plain(PATIENT, hello()).await;
    let mut client = port.connect().await;
    ask(&mut client).await;
    expect(&mut client, "hello").await;
    let ours = client.local_addr().unwrap().port();
    // Columns: address, remote address, state (01: established), queues, timer
    // (02: keepalive) and when, in hundredths of a second.
    let timer = || {
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        let line = table.lines().find_map(|line| {
            let columns: Vec<&str> = line.split_whitespace().collect();
            let theirs = columns[2].ends_with(&format!(":{ours:04X}")) && columns[3] == "01";
            theirs.then(|| columns[5].to_owned())
        });
        line.unwrap()
    };
    eventually("the probe is set", || async { timer().starts_with("02:") }).await;
    let when = u64::from_str_radix(timer().split_once(':').unwrap().1, 16).unwrap();
    assert!((2800..=3000).contains(&when), "{when}");
}

// Stopping.

#[tokio::test]
async fn stopping_lets_the_request_under_way_finish() {
    let (go, wait) = oneshot::channel::<()>();
    let wait = Arc::new(tokio::sync::Mutex::new(Some(wait)));
    let router = hello().route(
        "/slow",
        get(move || async move {
            let wait = wait.lock().await.take().unwrap();
            let _ = wait.await;
            "done"
        }),
    );
    let mut port = Port::plain(PATIENT, router).await;
    let mut idle = port.connect().await;
    ask(&mut idle).await;
    expect(&mut idle, "hello").await;
    let mut slow = port.connect().await;
    let request = b"GET /slow HTTP/1.1\r\nhost: gateway\r\n\r\n";
    slow.write_all(request).await.unwrap();
    // The other connection answers after it has been accepted.
    let mut probe = port.connect().await;
    ask(&mut probe).await;
    expect(&mut probe, "hello").await;

    port.stop.gently.cancel();
    expect_end(&mut idle).await;
    eventually("no new connection", || async {
        TcpStream::connect(port.addr).await.is_err()
    })
    .await;
    assert!(!port.served.is_finished());
    go.send(()).unwrap();
    expect(&mut slow, "done").await;
    expect_end(&mut slow).await;
    within(&mut port.served).await.unwrap();
}

#[tokio::test]
async fn the_second_step_of_stopping_waits_for_nobody() {
    let (router, mut dropped) = endless();
    let mut port = Port::plain(PATIENT, router).await;
    let mut client = port.connect().await;
    ask(&mut client).await;
    expect(&mut client, "xxxx").await;
    port.stop.gently.cancel();
    sleep(Duration::from_millis(30)).await;
    assert!(dropped.try_recv().is_err());
    port.stop.now.cancel();
    within(dropped.recv()).await.unwrap();
    within(&mut port.served).await.unwrap();
}

/// What a client that stops reading costs: its place on the node, which goes
/// to the next one, and a row that says who gave up.
#[tokio::test]
async fn the_node_is_freed_from_a_client_that_stopped_reading() {
    let engine = ScriptedEngine::start(|number| {
        if number > 0 {
            return axum::response::IntoResponse::into_response("{}");
        }
        let piece = Bytes::from(vec![b'x'; 16 * 1024]);
        let body = stream::repeat_with(move || Ok::<_, std::io::Error>(piece.clone()));
        let mut response = axum::response::Response::new(Body::from_stream(body));
        let kind = "text/event-stream".parse().unwrap();
        response.headers_mut().insert("content-type", kind);
        response
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let limits = Limits {
        write_timeout: Duration::from_millis(300),
        ..PATIENT
    };
    let port = Port::plain(limits, gateway.client_router()).await;
    let mut stuck = port.connect().await;
    let body = json!({"model": "smart", "messages": [], "stream": true}).to_string();
    let request = format!(
        "POST {CHAT} HTTP/1.1\r\nhost: gateway\r\nx-api-key: key-alice\r\n\
         content-length: {}\r\n\r\n{body}",
        body.len()
    );
    stuck.write_all(request.as_bytes()).await.unwrap();
    expect(&mut stuck, "xxxx").await;
    gateway.until_active(1).await;

    // The model has one place: this one waits for it.
    let body: Value = json!({"model": "smart", "messages": []});
    let next = Answer::of(gateway.post(CHAT, "alice", body)).await;
    assert_eq!(next.status, 200);
    let records = gateway.records().await;
    assert_eq!(
        records[0].outcome,
        deceneo_gateway::store::Outcome::ClientGone
    );
    drop(stuck);
}
