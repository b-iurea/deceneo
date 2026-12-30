#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The agent link over real WebSockets on loopback. Every wait is bounded and
//! short: the timeouts under test are a few tens of milliseconds.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use deceneo_gateway::agent_link::{
    ConnectionId, LinkError, LinkEvent, LinkHandle, LinkOptions, PeerIdentity, agent_router,
    close_code,
};
use deceneo_proto::{AgentMessage, GatewayMessage, NodeId, PROTOCOL_VERSION, UnixMs, Welcome};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message as Frame};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};

const WAIT: Duration = Duration::from_secs(2);

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn node_id(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn welcome() -> Welcome {
    Welcome {
        heartbeat_s: 10,
        telemetry_s: 30,
        idle_timeout_s: 900,
        orphan_timeout_s: 1800,
    }
}

/// Generous limits, for tests that are not about time.
fn relaxed() -> LinkOptions {
    LinkOptions {
        heartbeat_timeout: Duration::from_secs(30),
        hello_timeout: Duration::from_secs(30),
        max_message_bytes: 1024 * 1024,
    }
}

/// A gateway with the link on an ephemeral port. The identity of the peer
/// comes from a header, as the certificate would do in production.
struct Gateway {
    addr: SocketAddr,
    events: mpsc::Receiver<LinkEvent>,
    _server: JoinHandle<()>,
}

async fn identify(mut request: Request, next: Next) -> Response {
    let identity = request
        .headers()
        .get("x-test-identity")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| NodeId::new(value).ok());
    if let Some(identity) = identity {
        request.extensions_mut().insert(PeerIdentity(identity));
    }
    next.run(request).await
}

async fn start(options: LinkOptions) -> Gateway {
    start_with(options, watch::channel(welcome()).1).await
}

async fn start_with(options: LinkOptions, welcome: watch::Receiver<Welcome>) -> Gateway {
    capture_logs();
    let (events_tx, events) = mpsc::channel(256);
    let app = agent_router(events_tx, welcome, options).layer(middleware::from_fn(identify));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Gateway {
        addr,
        events,
        _server: server,
    }
}

impl Gateway {
    async fn connect(&self, identity: Option<&str>) -> Result<Client, tungstenite::Error> {
        let mut request = format!("ws://{}/agent/v1", self.addr)
            .into_client_request()
            .unwrap();
        if let Some(identity) = identity {
            request
                .headers_mut()
                .insert("x-test-identity", identity.parse().unwrap());
        }
        let (client, _) = tokio_tungstenite::connect_async(request).await?;
        Ok(client)
    }

    /// A connected client that has said hello and been welcomed.
    async fn agent(&mut self, node: &str, boot_id: &str) -> Agent {
        let mut client = self.connect(Some(node)).await.unwrap();
        send(&mut client, hello(node, boot_id)).await;
        let Some(GatewayMessage::Welcome(_)) = recv_gateway(&mut client).await else {
            panic!("no welcome");
        };
        let LinkEvent::Connected {
            connection, link, ..
        } = self.next().await
        else {
            panic!("not Connected");
        };
        Agent {
            client,
            connection,
            link,
        }
    }

    async fn next(&mut self) -> LinkEvent {
        within(self.events.recv())
            .await
            .expect("link events closed")
    }

    /// Nothing is emitted for a while.
    async fn assert_quiet(&mut self) {
        if let Ok(event) = timeout(Duration::from_millis(150), self.events.recv()).await {
            panic!("unexpected event: {event:?}");
        }
    }
}

struct Agent {
    client: Client,
    connection: ConnectionId,
    link: LinkHandle,
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(WAIT, future).await.expect("timed out")
}

fn hello(node: &str, boot_id: &str) -> serde_json::Value {
    hello_version(node, boot_id, PROTOCOL_VERSION)
}

fn hello_version(node: &str, boot_id: &str, version: u32) -> serde_json::Value {
    json!({
        "type": "hello",
        "protocol_version": version,
        "node_id": node,
        "boot_id": boot_id,
        "agent_version": "0.1.0",
        "hostname": node,
    })
}

fn heartbeat() -> serde_json::Value {
    json!({"type": "heartbeat", "uptime_s": 42})
}

async fn send(client: &mut Client, message: serde_json::Value) {
    send_text(client, message.to_string()).await;
}

async fn send_text(client: &mut Client, text: String) {
    client.send(Frame::text(text)).await.unwrap();
}

/// The next frame, skipping pings; `None` when the stream is over.
async fn recv_frame(client: &mut Client) -> Option<Frame> {
    loop {
        match within(client.next()).await? {
            Ok(Frame::Ping(_) | Frame::Pong(_)) => {}
            Ok(frame) => return Some(frame),
            Err(_) => return None,
        }
    }
}

async fn recv_gateway(client: &mut Client) -> Option<GatewayMessage> {
    match recv_frame(client).await? {
        Frame::Text(text) => Some(serde_json::from_str(text.as_str()).unwrap()),
        other => panic!("not a text frame: {other:?}"),
    }
}

/// Reads until the close frame and returns its code and reason.
async fn recv_close(client: &mut Client) -> (u16, String) {
    loop {
        match recv_frame(client).await {
            Some(Frame::Close(Some(frame))) => {
                return (u16::from(frame.code), frame.reason.to_string());
            }
            Some(Frame::Close(None)) => panic!("close without a code"),
            Some(_) => {}
            None => panic!("the connection ended without a close frame"),
        }
    }
}

// Logs, to check what is written and what is not.

#[derive(Debug, Clone)]
struct Logged {
    fields: BTreeMap<String, String>,
}

impl Logged {
    fn message(&self) -> &str {
        self.fields.get("message").map_or("", String::as_str)
    }

    fn level(&self) -> &str {
        self.fields.get("level").map_or("", String::as_str)
    }
}

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
}

struct Capture(Arc<Mutex<Vec<Logged>>>);

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        fields
            .0
            .insert("level".to_owned(), event.metadata().level().to_string());
        self.0.lock().unwrap().push(Logged { fields: fields.0 });
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

static LOGS: OnceLock<Arc<Mutex<Vec<Logged>>>> = OnceLock::new();

/// Installs a subscriber that keeps every event of this test binary.
fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let logs = LOGS.get_or_init(Arc::default).clone();
        tracing::subscriber::set_global_default(Capture(logs)).unwrap();
    });
}

/// What was logged about `node`.
fn logs_about(node: &str) -> Vec<Logged> {
    LOGS.get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|logged| logged.fields.get("node").map(String::as_str) == Some(node))
        .cloned()
        .collect()
}

// The tests.

#[tokio::test]
async fn welcome_follows_hello() {
    let mut gateway = start(relaxed()).await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    send(&mut client, hello("node-a", "boot-1")).await;

    assert_eq!(
        recv_gateway(&mut client).await,
        Some(GatewayMessage::Welcome(welcome()))
    );
    match gateway.next().await {
        LinkEvent::Connected { node, hello, .. } => {
            assert_eq!(node, node_id("node-a"));
            assert_eq!(hello.boot_id, "boot-1");
            assert_eq!(hello.node_id, node_id("node-a"));
            assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
        }
        other => panic!("{other:?}"),
    }
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn rejects_wrong_protocol_version() {
    let mut gateway = start(relaxed()).await;
    // The current and the previous version are spoken; there is no version 0.
    let rejected = [0, PROTOCOL_VERSION + 1, u32::MAX];
    for version in rejected {
        let mut client = gateway.connect(Some("node-a")).await.unwrap();
        send(&mut client, hello_version("node-a", "boot-1", version)).await;
        let (code, reason) = recv_close(&mut client).await;
        assert_eq!(code, close_code::UNSUPPORTED_VERSION, "version {version}");
        assert!(reason.contains("version"), "{reason}");
    }
    gateway.assert_quiet().await;

    // The previous version is accepted, when there is one.
    if PROTOCOL_VERSION > 1 {
        let mut client = gateway.connect(Some("node-a")).await.unwrap();
        send(
            &mut client,
            hello_version("node-a", "boot-1", PROTOCOL_VERSION - 1),
        )
        .await;
        assert!(matches!(
            recv_gateway(&mut client).await,
            Some(GatewayMessage::Welcome(_))
        ));
    }
}

#[tokio::test]
async fn rejects_node_id_mismatch() {
    let mut gateway = start(relaxed()).await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    send(&mut client, hello("node-b", "boot-1")).await;
    let (code, reason) = recv_close(&mut client).await;
    assert_eq!(code, close_code::IDENTITY_MISMATCH);
    assert!(!reason.is_empty());
    assert!(!reason.contains("node-b"), "the reason repeats the claim");
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn no_identity_is_401() {
    let mut gateway = start(relaxed()).await;
    match gateway.connect(None).await {
        Err(tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected a 401, got {:?}", other.map(|_| ())),
    }
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn without_a_consumer_the_link_is_unavailable() {
    let Gateway {
        addr,
        events,
        _server,
    } = start(relaxed()).await;
    // The consumer is gone: nothing could be told about a connection.
    drop(events);
    let mut request = format!("ws://{addr}/agent/v1")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-test-identity", "node-a".parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 503),
        other => panic!("expected a 503, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test]
async fn first_message_must_be_hello() {
    let mut gateway = start(relaxed()).await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    send(&mut client, heartbeat()).await;
    let (code, _) = recv_close(&mut client).await;
    assert_eq!(code, close_code::BAD_HELLO);
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn a_hello_with_unusable_fields_is_refused() {
    let mut gateway = start(relaxed()).await;
    let long = "x".repeat(500);
    let bad = [
        hello("node-a", ""),
        hello("node-a", "boot\n1"),
        hello("node-a", &long),
        json!({"type": "hello", "protocol_version": 1, "node_id": "node-a",
               "boot_id": "b", "agent_version": long, "hostname": "h"}),
        json!({"type": "hello", "protocol_version": 1, "node_id": "node-a",
               "boot_id": "b", "agent_version": "1", "hostname": "h\u{7}"}),
        // Not even a hello of this shape.
        json!({"type": "hello", "protocol_version": "one"}),
    ];
    for message in bad {
        let mut client = gateway.connect(Some("node-a")).await.unwrap();
        send(&mut client, message.clone()).await;
        let (code, _) = recv_close(&mut client).await;
        assert_eq!(code, close_code::BAD_HELLO, "{message}");
    }
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn a_binary_first_frame_is_refused() {
    let mut gateway = start(relaxed()).await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    client.send(Frame::binary(vec![1, 2, 3])).await.unwrap();
    let (code, _) = recv_close(&mut client).await;
    assert_eq!(code, close_code::BAD_HELLO);
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn silence_before_hello_is_cut_off() {
    let mut gateway = start(LinkOptions {
        hello_timeout: Duration::from_millis(100),
        ..relaxed()
    })
    .await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    let started = Instant::now();
    let (code, _) = recv_close(&mut client).await;
    assert_eq!(code, close_code::TIMEOUT);
    assert!(started.elapsed() >= Duration::from_millis(90));
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn events_come_in_order_one_connected_one_disconnected() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    send(&mut agent.client, heartbeat()).await;
    send(
        &mut agent.client,
        json!({"type": "inference", "ready": true, "models": [], "in_flight": 0}),
    )
    .await;
    send(&mut agent.client, json!({"type": "shutdown_cancelled"})).await;

    for expected in ["heartbeat", "inference", "shutdown_cancelled"] {
        match gateway.next().await {
            LinkEvent::Message {
                node,
                connection,
                message,
            } => {
                assert_eq!(node, node_id("node-a"));
                assert_eq!(connection, agent.connection);
                let json = serde_json::to_value(&message).unwrap();
                assert_eq!(json["type"], expected);
            }
            other => panic!("{other:?}"),
        }
    }

    agent.client.close(None).await.unwrap();
    match gateway.next().await {
        LinkEvent::Disconnected {
            node,
            connection,
            boot_id,
        } => {
            assert_eq!(node, node_id("node-a"));
            assert_eq!(connection, agent.connection);
            assert_eq!(boot_id, "boot-1");
        }
        other => panic!("{other:?}"),
    }
    gateway.assert_quiet().await;
    assert!(agent.link.is_closed(), "the channel to the agent is closed");
}

#[tokio::test]
async fn an_abrupt_loss_is_a_disconnection() {
    let mut gateway = start(relaxed()).await;
    let agent = gateway.agent("node-a", "boot-1").await;
    drop(agent.client);
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { connection, .. } if connection == agent.connection
    ));
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn the_gateway_can_write_to_the_agent() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    let keep_awake = GatewayMessage::KeepAwake {
        reason: "job soon".to_owned(),
        until: UnixMs(1_700_000_000_000),
    };
    agent.link.try_send(keep_awake.clone()).unwrap();
    assert_eq!(recv_gateway(&mut agent.client).await, Some(keep_awake));
}

/// Written is not read: a connection that is dead takes what is written to it
/// until somebody notices.
#[tokio::test]
async fn the_gateway_hears_when_a_message_has_been_read() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    let message = |until| GatewayMessage::KeepAwake {
        reason: "over".to_owned(),
        until: UnixMs(until),
    };
    let mut first = agent.link.try_send_confirmed(message(1)).unwrap();
    let mut second = agent.link.try_send_confirmed(message(2)).unwrap();
    // What the agent says of its own accord proves nothing, whatever it looks
    // like.
    let pongs = [Vec::new(), b"hello".to_vec(), u64::MAX.to_be_bytes().into()];
    for pong in pongs {
        let pong = Frame::Pong(pong.into());
        agent.client.send(pong).await.unwrap();
    }
    send(&mut agent.client, heartbeat()).await;
    assert!(matches!(gateway.next().await, LinkEvent::Message { .. }));
    assert_eq!(first.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(recv_gateway(&mut agent.client).await, Some(message(1)));
    assert_eq!(recv_gateway(&mut agent.client).await, Some(message(2)));
    // The second is confirmed when the agent reads on.
    let third = agent.link.try_send_confirmed(message(3)).unwrap();
    assert_eq!(recv_gateway(&mut agent.client).await, Some(message(3)));
    within(&mut first).await.unwrap();
    within(&mut second).await.unwrap();

    // Of several pings a peer may answer the last alone. This one reads
    // nothing, and cannot know when it has been sent.
    let mut fourth = agent.link.try_send_confirmed(message(4)).unwrap();
    within(async {
        while fourth.try_recv().is_err() {
            let answer = Frame::Pong(4_u64.to_be_bytes().to_vec().into());
            agent.client.send(answer).await.unwrap();
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    within(third).await.unwrap();

    // The agent stops reading, and its connection ends.
    let fifth = agent.link.try_send_confirmed(message(5)).unwrap();
    agent.link.close();
    assert!(within(fifth).await.is_err());
    let late = agent.link.try_send_confirmed(message(6));
    assert_eq!(late.unwrap_err(), LinkError::Closed);
}

#[tokio::test]
async fn the_consumer_can_close_a_connection() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    let other = gateway.agent("node-b", "boot-b").await;

    agent.link.close();
    let (code, _) = recv_close(&mut agent.client).await;
    assert_eq!(code, close_code::CLOSED);
    // The usual single Disconnected, for that connection and no other.
    match gateway.next().await {
        LinkEvent::Disconnected {
            node,
            connection,
            boot_id,
        } => {
            assert_eq!(node, node_id("node-a"));
            assert_eq!(connection, agent.connection);
            assert_eq!(boot_id, "boot-1");
        }
        other => panic!("{other:?}"),
    }
    gateway.assert_quiet().await;
    assert!(agent.link.is_closed());
    assert_eq!(
        agent.link.try_send(GatewayMessage::KeepAwake {
            reason: "too late".to_owned(),
            until: UnixMs(1),
        }),
        Err(LinkError::Closed)
    );
    // Closing again, or an ended connection, is harmless; another node is
    // not touched.
    agent.link.close();
    assert!(!other.link.is_closed());

    // The agent connects again and is a new connection.
    let mut again = gateway.agent("node-a", "boot-1").await;
    assert!(again.connection > agent.connection);
    gateway.assert_quiet().await;

    // There is another way to close it, for a node that is not wanted. What
    // was asked first stands.
    again.link.send_away();
    again.link.close();
    let (code, _) = recv_close(&mut again.client).await;
    assert_eq!(code, close_code::UNKNOWN_NODE);
}

#[tokio::test]
async fn closing_a_replaced_connection_leaves_the_new_one_alone() {
    let mut gateway = start(relaxed()).await;
    let mut old = gateway.agent("node-a", "boot-1").await;
    let mut new = gateway.agent("node-a", "boot-1").await;
    let (code, _) = recv_close(&mut old.client).await;
    assert_eq!(code, close_code::REPLACED);
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { connection, .. } if connection == old.connection
    ));
    // A consumer that still holds the old handle closes it: nothing happens
    // to the connection that took its place.
    old.link.close();
    gateway.assert_quiet().await;
    assert!(!new.link.is_closed());
    send(&mut new.client, heartbeat()).await;
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Message { connection, .. } if connection == new.connection
    ));
}

#[tokio::test]
async fn writing_never_waits_when_the_queue_is_full() {
    let mut gateway = start(relaxed()).await;
    let agent = gateway.agent("node-a", "boot-1").await;
    // Nothing runs the link while this loop does: the queue fills, and the
    // answer is an error at once, not a wait.
    let message = GatewayMessage::KeepAwake {
        reason: "x".repeat(1000),
        until: UnixMs(0),
    };
    let started = Instant::now();
    let mut accepted = 0;
    let mut full = 0;
    for _ in 0..200 {
        match agent.link.try_send(message.clone()) {
            Ok(()) => accepted += 1,
            Err(LinkError::Full) => full += 1,
            Err(LinkError::Closed) => panic!("closed"),
        }
    }
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(accepted > 0 && full > 0, "{accepted} accepted, {full} full");
}

#[tokio::test]
async fn new_connection_replaces_old() {
    let mut gateway = start(relaxed()).await;
    let mut old = gateway.agent("node-a", "boot-1").await;
    // The same agent, with the same boot, reconnects.
    let mut new = gateway.agent("node-a", "boot-1").await;
    assert!(new.connection > old.connection);

    // The old connection is told it was replaced, and its Disconnected is
    // for the old id: the consumer can tell it from the new connection.
    let (code, _) = recv_close(&mut old.client).await;
    assert_eq!(code, close_code::REPLACED);
    match gateway.next().await {
        LinkEvent::Disconnected {
            connection,
            boot_id,
            ..
        } => {
            assert_eq!(connection, old.connection);
            assert_eq!(boot_id, "boot-1");
        }
        other => panic!("{other:?}"),
    }
    assert!(old.link.is_closed());

    // The new one is not touched by it.
    gateway.assert_quiet().await;
    assert!(!new.link.is_closed());
    send(&mut new.client, heartbeat()).await;
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Message { connection, .. } if connection == new.connection
    ));
    let message = GatewayMessage::KeepAwake {
        reason: "still here".to_owned(),
        until: UnixMs(1),
    };
    new.link.try_send(message.clone()).unwrap();
    assert_eq!(recv_gateway(&mut new.client).await, Some(message));

    // The old connection's end did not take the new one's place in the
    // registry: a third connection still replaces it, with a different boot.
    let third = gateway.agent("node-a", "boot-2").await;
    assert!(third.connection > new.connection);
    let (code, _) = recv_close(&mut new.client).await;
    assert_eq!(code, close_code::REPLACED);
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { connection, boot_id, .. }
            if connection == new.connection && boot_id == "boot-1"
    ));
    gateway.assert_quiet().await;
    assert!(!third.link.is_closed());
}

#[tokio::test]
async fn different_nodes_do_not_replace_each_other() {
    let mut gateway = start(relaxed()).await;
    let a = gateway.agent("node-a", "boot-a").await;
    let b = gateway.agent("node-b", "boot-b").await;
    assert_ne!(a.connection, b.connection);
    gateway.assert_quiet().await;
    assert!(!a.link.is_closed() && !b.link.is_closed());
}

#[tokio::test]
async fn three_missed_heartbeats_disconnect() {
    // An interval of 50 ms: the link gives up after three.
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(150),
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    let started = Instant::now();
    let (code, _) = recv_close(&mut agent.client).await;
    assert_eq!(code, close_code::TIMEOUT);
    assert!(started.elapsed() >= Duration::from_millis(140), "too early");
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { connection, .. } if connection == agent.connection
    ));
}

#[tokio::test]
async fn heartbeats_keep_the_link_alive() {
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(150),
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    // Well beyond three intervals.
    for _ in 0..12 {
        sleep(Duration::from_millis(50)).await;
        send(&mut agent.client, heartbeat()).await;
        assert!(matches!(gateway.next().await, LinkEvent::Message { .. }));
    }
    assert!(!agent.link.is_closed());
}

#[tokio::test]
async fn unknown_message_type_is_ignored() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    // A newer agent: a type this build does not know, fields included.
    send(
        &mut agent.client,
        json!({"type": "brand_new_kind", "anything": [1, 2, 3]}),
    )
    .await;
    send(&mut agent.client, heartbeat()).await;
    // The next event is the heartbeat: the unknown message was dropped and the
    // link is open.
    match gateway.next().await {
        LinkEvent::Message { message, .. } => {
            assert_eq!(message, AgentMessage::Heartbeat { uptime_s: 42 });
        }
        other => panic!("{other:?}"),
    }
    assert!(!agent.link.is_closed());
}

#[tokio::test]
async fn messages_that_cannot_be_read_are_ignored() {
    let mut gateway = start(relaxed()).await;
    // A node name of its own, so that the logs of other tests do not mix.
    let mut agent = gateway.agent("node-unread", "boot-1").await;
    for text in [
        // First, because only the 1st, 10th... malformed message is logged:
        // a known type whose body holds a variant this build does not know.
        r#"{"type":"command_update","command_id":"c1","status":{"type":"paused"}}"#.to_owned(),
        "not json at all".to_owned(),
        "[1, 2, 3]".to_owned(),
        r#"{"no_type": true}"#.to_owned(),
        r#"{"type": 7}"#.to_owned(),
        r#"{"type": "heartbeat", "uptime_s": "soon"}"#.to_owned(),
        r#"{"type": "inference", "ready": true}"#.to_owned(),
    ] {
        send_text(&mut agent.client, text).await;
    }
    agent.client.send(Frame::binary(vec![0, 1])).await.unwrap();
    // A second hello is not a way to change identity half way.
    send(&mut agent.client, hello("node-unread", "boot-2")).await;
    send(&mut agent.client, heartbeat()).await;
    match gateway.next().await {
        LinkEvent::Message { message, .. } => {
            assert_eq!(message, AgentMessage::Heartbeat { uptime_s: 42 });
        }
        other => panic!("{other:?}"),
    }
    assert!(!agent.link.is_closed());

    // The one warning (8 malformed messages: only the first is logged) is
    // about the first message, and none of them was taken for an unknown type.
    let logs = logs_about("node-unread");
    let warnings: Vec<&Logged> = logs
        .iter()
        .filter(|logged| logged.level() == "WARN")
        .collect();
    assert_eq!(warnings.len(), 1, "{logs:?}");
    assert!(warnings[0].message().contains("malformed"), "{logs:?}");
    assert_eq!(warnings[0].fields["message_type"], "command_update");
    assert_eq!(warnings[0].fields["count"], "1");
    assert!(
        logs.iter()
            .all(|logged| !logged.message().contains("unknown type")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn a_known_type_with_an_unreadable_body_is_malformed_not_unknown() {
    let mut gateway = start(relaxed()).await;
    let mut agent = gateway.agent("node-kind", "boot-1").await;
    // `command_update` is ours; the `paused` inside it is not. serde words
    // that like an unknown type, but it is a malformed message: it is
    // reported as one.
    send_text(
        &mut agent.client,
        r#"{"type":"command_update","command_id":"c1","status":{"type":"paused"}}"#.to_owned(),
    )
    .await;
    // A type nobody knows is another matter.
    send(&mut agent.client, json!({"type": "brand_new_kind"})).await;
    send(&mut agent.client, heartbeat()).await;
    assert!(matches!(gateway.next().await, LinkEvent::Message { .. }));

    let logs = logs_about("node-kind");
    let warnings: Vec<&Logged> = logs
        .iter()
        .filter(|logged| logged.level() == "WARN" && logged.message().contains("malformed"))
        .collect();
    assert_eq!(warnings.len(), 1, "{logs:?}");
    assert_eq!(warnings[0].fields["message_type"], "command_update");
    let unknown: Vec<&Logged> = logs
        .iter()
        .filter(|logged| logged.message().contains("unknown type"))
        .collect();
    assert_eq!(unknown.len(), 1, "only the brand new kind: {logs:?}");
    assert_eq!(unknown[0].fields["message_type"], "brand_new_kind");
}

#[tokio::test]
async fn a_message_waiting_to_be_read_is_not_a_silent_peer() {
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(40),
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    for round in 0..10 {
        send(&mut agent.client, heartbeat()).await;
        // Nothing else runs on this thread, the gateway included, for longer
        // than the timeout: when it looks again the heartbeat is waiting in
        // the socket and the time is up, both at once. Reading comes first.
        std::thread::sleep(Duration::from_millis(80));
        match gateway.next().await {
            LinkEvent::Message { .. } => {}
            other => panic!("round {round}: a waiting heartbeat did not count: {other:?}"),
        }
    }
}

/// A peer that has a lot to say, none of it a heartbeat, is silent: reading
/// what it sends must not keep the time from being up.
#[tokio::test]
async fn a_flood_of_unreadable_frames_does_not_keep_a_connection_alive() {
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(40),
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-flood", "boot-1").await;
    // Text frames made by hand: a mask of zeros leaves the text as it is, so
    // this is `not json`, 14 bytes a frame, with no sign of life in it. They
    // are written without waiting, until the socket takes no more. The
    // gateway runs on this thread too and reads none of it meanwhile.
    let frame: Vec<u8> = [&[0x81, 0x88, 0, 0, 0, 0][..], b"not json"].concat();
    let pile: Vec<u8> = frame.repeat(4096);
    let MaybeTlsStream::Plain(tcp) = agent.client.get_mut() else {
        panic!("not a plain connection");
    };
    while tcp.try_write(&pile).is_ok() {}
    // The time is up before the gateway looks, with the whole pile waiting.
    std::thread::sleep(Duration::from_millis(80));
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { .. }
    ));
    // It read one frame, saw the time was up and closed. (Without the check
    // it reads them all first: there is always another one to read.)
    let counts: Vec<String> = logs_about("node-flood")
        .iter()
        .filter(|logged| logged.message().contains("malformed"))
        .map(|logged| logged.fields["count"].clone())
        .collect();
    assert_eq!(counts, ["1"], "frames were read after the time was up");
}

#[tokio::test]
async fn unreadable_messages_do_not_keep_a_silent_link_alive() {
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(200),
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    // Noise is not a heartbeat.
    for _ in 0..8 {
        sleep(Duration::from_millis(40)).await;
        if agent
            .client
            .send(Frame::text(r#"{"type": "brand_new_kind"}"#))
            .await
            .is_err()
        {
            break;
        }
    }
    let (code, _) = recv_close(&mut agent.client).await;
    assert_eq!(code, close_code::TIMEOUT);
}

#[tokio::test]
async fn malformed_messages_are_logged_without_content_and_not_flooded() {
    let mut gateway = start(relaxed()).await;
    // A node name of its own, so that the logs of other tests do not mix.
    let mut agent = gateway.agent("node-log", "boot-1").await;
    let secret = "SECRET-PROMPT-TEXT";
    for _ in 0..25 {
        send_text(
            &mut agent.client,
            format!(r#"{{"type": "heartbeat", "uptime_s": "{secret}"}}"#),
        )
        .await;
    }
    // A type this build does not know is not malformed: not logged as such.
    for _ in 0..12 {
        send(&mut agent.client, json!({"type": "brand_new_kind"})).await;
    }
    send(&mut agent.client, heartbeat()).await;
    assert!(matches!(gateway.next().await, LinkEvent::Message { .. }));

    let malformed: Vec<Logged> = logs_about("node-log")
        .into_iter()
        .filter(|logged| logged.message().contains("malformed"))
        .collect();
    // The first one and the tenth, and the twenty-fifth is not a round number.
    assert_eq!(malformed.len(), 2, "{malformed:?}");
    assert_eq!(malformed[0].fields["count"], "1");
    assert_eq!(malformed[1].fields["count"], "10");
    assert_eq!(malformed[0].fields["message_type"], "heartbeat");
    for logged in logs_about("node-log") {
        for value in logged.fields.values() {
            assert!(!value.contains(secret), "content in the log: {logged:?}");
        }
    }
}

#[tokio::test]
async fn an_oversized_message_disconnects() {
    let mut gateway = start(LinkOptions {
        max_message_bytes: 1024,
        ..relaxed()
    })
    .await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    // Just under the limit is fine.
    send(
        &mut agent.client,
        json!({"type": "shutting_down", "reason": "x".repeat(900)}),
    )
    .await;
    assert!(matches!(gateway.next().await, LinkEvent::Message { .. }));

    send(
        &mut agent.client,
        json!({"type": "shutting_down", "reason": "x".repeat(4096)}),
    )
    .await;
    let (code, _) = recv_close(&mut agent.client).await;
    assert_eq!(code, close_code::TOO_BIG);
    assert!(matches!(
        gateway.next().await,
        LinkEvent::Disconnected { connection, .. } if connection == agent.connection
    ));
}

#[tokio::test]
async fn an_oversized_hello_is_refused() {
    let mut gateway = start(LinkOptions {
        max_message_bytes: 1024,
        ..relaxed()
    })
    .await;
    let mut client = gateway.connect(Some("node-a")).await.unwrap();
    send(&mut client, hello("node-a", &"b".repeat(4096))).await;
    let (code, _) = recv_close(&mut client).await;
    assert_eq!(code, close_code::TOO_BIG);
    gateway.assert_quiet().await;
}

#[tokio::test]
async fn a_peer_that_does_not_read_is_disconnected() {
    let mut gateway = start(LinkOptions {
        heartbeat_timeout: Duration::from_millis(200),
        ..relaxed()
    })
    .await;
    let agent = gateway.agent("node-a", "boot-1").await;
    // The peer keeps sending heartbeats, so it is not silent, but it never
    // reads what the gateway writes.
    let (mut sink, _unread) = agent.client.split();
    let heartbeats = tokio::spawn(async move {
        while sink
            .send(Frame::text(heartbeat().to_string()))
            .await
            .is_ok()
        {
            sleep(Duration::from_millis(40)).await;
        }
    });

    let message = GatewayMessage::KeepAwake {
        reason: "x".repeat(60_000),
        until: UnixMs(0),
    };
    let started = Instant::now();
    loop {
        match agent.link.try_send(message.clone()) {
            Ok(()) => {}
            // The queue is bounded: the gateway is not made to wait.
            Err(LinkError::Full) => sleep(Duration::from_millis(1)).await,
            Err(LinkError::Closed) => break,
        }
        assert!(started.elapsed() < WAIT, "the peer was never disconnected");
    }
    // Skip the heartbeats that were forwarded meanwhile.
    loop {
        match gateway.next().await {
            LinkEvent::Disconnected { connection, .. } => {
                assert_eq!(connection, agent.connection);
                break;
            }
            LinkEvent::Message { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    heartbeats.abort();
}

#[test]
fn production_options_follow_the_welcome() {
    let options = LinkOptions::production(&welcome());
    assert_eq!(options.heartbeat_timeout, Duration::from_secs(30));
    assert_eq!(options.hello_timeout, Duration::from_secs(10));
    assert_eq!(options.max_message_bytes, 1024 * 1024);

    let quick = Welcome {
        heartbeat_s: 2,
        ..welcome()
    };
    assert_eq!(
        LinkOptions::production(&quick).heartbeat_timeout,
        Duration::from_secs(6)
    );
    // A zero interval would cut every peer off at once.
    let zero = Welcome {
        heartbeat_s: 0,
        ..welcome()
    };
    assert_eq!(
        LinkOptions::production(&zero).heartbeat_timeout,
        Duration::from_secs(3)
    );
}

/// The policy can change while agents are connected: they hear of it at once,
/// and those that come later start with it.
#[tokio::test]
async fn agents_are_told_when_the_values_change() {
    let (values, latest) = watch::channel(welcome());
    let mut gateway = start_with(relaxed(), latest).await;
    let mut agent = gateway.agent("node-a", "boot-1").await;
    let changed = Welcome {
        idle_timeout_s: 60,
        ..welcome()
    };
    // The same again is not news.
    values.send_replace(welcome());
    values.send_replace(changed.clone());
    let Some(GatewayMessage::Welcome(told)) = recv_gateway(&mut agent.client).await else {
        panic!("not a welcome");
    };
    assert_eq!(told, changed);

    let mut later = gateway.connect(Some("node-b")).await.unwrap();
    send(&mut later, hello("node-b", "boot-1")).await;
    let Some(GatewayMessage::Welcome(told)) = recv_gateway(&mut later).await else {
        panic!("not a welcome");
    };
    assert_eq!(told, changed);

    // From here they are fixed: the connections go on.
    drop(values);
    agent
        .link
        .try_send(GatewayMessage::KeepAwake {
            reason: "test".to_owned(),
            until: UnixMs(1),
        })
        .unwrap();
    let message = recv_gateway(&mut agent.client).await;
    assert!(matches!(message, Some(GatewayMessage::KeepAwake { .. })));
}
