//! The WebSocket endpoint the node agents connect to (`/agent/v1`).
//!
//! The link speaks for the gateway: it checks who connects, tells the
//! consumer what happens as [`LinkEvent`]s and hands it a [`LinkHandle`] per
//! connection to write back and to close it. It decides nothing about nodes or
//! calls.
//!
//! # Who is connecting
//!
//! The identity of the peer is not decided here. Whoever terminates TLS and
//! has checked the client certificate puts a [`PeerIdentity`] in the request
//! extensions (a layer in front of this router); a request without one is
//! refused with 401 before the upgrade. The `hello` of the agent must name
//! that same node.
//!
//! # Life of a connection
//!
//! 1. The agent must send `hello` within `hello_timeout`: a protocol version
//!    the gateway speaks (the current and the previous one), the node of the
//!    certificate, sane text fields. Otherwise the link closes with a code
//!    from [`close_code`] and a short reason, and nothing is emitted.
//! 2. The link answers `welcome` and emits [`LinkEvent::Connected`]. From
//!    here the connection counts as accepted.
//!    When its values change, the agents that are connected get another one.
//! 3. Every message of a known type is emitted as [`LinkEvent::Message`]. A
//!    message is of an unknown type if its `type` is not one of
//!    [`AgentMessage::KNOWN_TYPES`]: it is ignored (a debug line), so that a
//!    newer agent can send new kinds. One of a known type that does not parse
//!    is malformed whatever the parser says (a known type that holds an enum
//!    with a variant this build does not know is malformed, not unknown): it
//!    is ignored too, with a warning that never holds its content and is
//!    written only at the first, tenth, hundredth... occurrence on a
//!    connection, so a broken peer cannot flood the log. A second `hello` is
//!    ignored too.
//! 4. A connection that is silent for `heartbeat_timeout` (no message of a
//!    known type; the agent sends a heartbeat every `welcome.heartbeat_s`), or
//!    that does not take what the gateway writes for that long, or that sends
//!    a message above `max_message_bytes`, is closed. What the peer has already
//!    sent is read before the time is declared up, but the time is checked
//!    after every frame too, so a peer that sends nothing but noise is as
//!    silent as one that sends nothing. The consumer can close a connection
//!    too ([`LinkHandle::close`], code [`close_code::CLOSED`]): the agent is
//!    expected to connect again. Or it can send the agent away
//!    ([`LinkHandle::send_away`], code [`close_code::UNKNOWN_NODE`]): the link
//!    does not know which nodes there are, the consumer does. The link logs
//!    neither the beginning nor the end of such a connection, because the
//!    agent comes back for as long as its machine is on.
//! 5. When it ends, for any reason, the link emits [`LinkEvent::Disconnected`].
//!
//! # What has been written may never be read
//!
//! A connection can be dead for as long as `heartbeat_timeout` before the link
//! notices, and until then writing to it goes well. The consumer that has to
//! know asks for a confirmation ([`LinkHandle::try_send_confirmed`]). It takes
//! nothing new from the agent: a ping goes out after the message, any
//! WebSocket answers it, and to get to it the agent has read the message.
//!
//! # Events and replaced connections
//!
//! Exactly one `Connected` and one `Disconnected` are emitted for every
//! accepted connection, in that order, with every `Message` of the
//! connection in between. A node has at most one connection: when its agent
//! connects again, the link closes the old connection. The new `Connected`
//! may come before the old `Disconnected`, so the consumer cannot tell by the
//! node and the boot id (the same agent reconnecting has the same boot id)
//! which connection ended. Every event carries the [`ConnectionId`] of its
//! connection, which grows with each accepted connection and is in the order
//! of the `Connected` events of a node: **the consumer keeps the id of the
//! last `Connected` it saw for each node and ignores any `Message` or
//! `Disconnected` carrying another id.** Acting on the `Disconnected` of a
//! replaced connection would put the node that has just reconnected back to
//! `Unreachable`.

use std::collections::{HashMap, VecDeque};
use std::error::Error as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::FromRequestParts;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use deceneo_proto::{AgentMessage, GatewayMessage, Hello, NodeId, PROTOCOL_VERSION, Welcome};
use futures_util::{Sink, SinkExt};
use serde::Deserialize;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite;

use crate::throttle::is_round;

/// The identity of the peer, as established by whoever checked its
/// certificate. Inserted in the request extensions; its absence means the
/// request was not authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity(pub NodeId);

/// Names one accepted connection; larger for later connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(pub u64);

/// What happens on the connections of the agents. See the module
/// documentation for the order and for replaced connections.
#[derive(Debug)]
pub enum LinkEvent {
    /// The agent said hello and has been welcomed. `link` writes to it and
    /// can close it.
    Connected {
        node: NodeId,
        connection: ConnectionId,
        hello: Hello,
        link: LinkHandle,
    },
    /// A message of a known type, other than `hello`.
    Message {
        node: NodeId,
        connection: ConnectionId,
        message: AgentMessage,
    },
    /// The connection is gone. `boot_id` is the one of its `hello`.
    Disconnected {
        node: NodeId,
        connection: ConnectionId,
        boot_id: String,
    },
}

/// Why a message could not be handed to a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The peer is not taking what is written to it as fast as it is sent.
    #[error("the write queue of the connection is full")]
    Full,
    /// The connection has ended.
    #[error("the connection has ended")]
    Closed,
}

/// A message for the agent.
#[derive(Debug)]
struct Outgoing {
    message: GatewayMessage,
    /// Who wants to know that it has been read.
    read: Option<oneshot::Sender<()>>,
}

/// What the consumer holds of one connection: a way to write to it and a way
/// to close it. Cheap to clone; every clone is the same connection. Neither
/// call waits for the peer or for the link, so they are safe to use from the
/// task that also reads the events (a wait could deadlock with a full events
/// channel).
#[derive(Debug, Clone)]
pub struct LinkHandle {
    outbound: mpsc::Sender<Outgoing>,
    /// How the connection is to be closed, once somebody has asked for it.
    closing: Arc<watch::Sender<Option<Close>>>,
}

impl LinkHandle {
    /// A handle with no connection behind it.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            outbound: mpsc::channel(1).0,
            closing: Arc::new(watch::channel(None).0),
        }
    }

    /// Queues `message` for the agent. The queue is bounded: a peer that does
    /// not read is disconnected after a while, and until then `Full` is the
    /// answer once the queue is.
    pub fn try_send(&self, message: GatewayMessage) -> Result<(), LinkError> {
        self.push(message, None)
    }

    /// The same; the receiver hears when the agent has read the message. If the
    /// connection ends before that is known, it hears that it never will.
    pub fn try_send_confirmed(
        &self,
        message: GatewayMessage,
    ) -> Result<oneshot::Receiver<()>, LinkError> {
        let (read, confirmation) = oneshot::channel();
        self.push(message, Some(read))?;
        Ok(confirmation)
    }

    fn push(
        &self,
        message: GatewayMessage,
        read: Option<oneshot::Sender<()>>,
    ) -> Result<(), LinkError> {
        self.outbound
            .try_send(Outgoing { message, read })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => LinkError::Full,
                mpsc::error::TrySendError::Closed(_) => LinkError::Closed,
            })
    }

    /// Asks the link to close the connection, with [`close_code::CLOSED`].
    /// The usual single [`LinkEvent::Disconnected`] follows. Closing a
    /// connection that has ended, or twice, does nothing; closing one that
    /// another connection of the node has replaced does not touch the new one.
    pub fn close(&self) {
        self.ask(CLOSED);
    }

    /// The same, with [`close_code::UNKNOWN_NODE`]: the agent is not to come
    /// back soon.
    pub fn send_away(&self) {
        self.ask(UNKNOWN_NODE);
    }

    /// What was asked first stands.
    fn ask(&self, close: Close) {
        self.closing.send_if_modified(|asked| {
            let first = asked.is_none();
            asked.get_or_insert(close);
            first
        });
    }

    /// The connection has ended (or is about to).
    pub fn is_closed(&self) -> bool {
        self.outbound.is_closed()
    }
}

/// Limits of a link, in real time.
#[derive(Debug, Clone)]
pub struct LinkOptions {
    /// A connection silent for this long is closed. Also bounds how long a
    /// write to the peer may take.
    pub heartbeat_timeout: Duration,
    /// How long a new connection may take to send `hello`.
    pub hello_timeout: Duration,
    /// The largest message accepted, in bytes.
    pub max_message_bytes: usize,
}

impl LinkOptions {
    /// Three heartbeats, ten seconds for the hello, 1 MiB. A zero heartbeat
    /// interval would disconnect every peer at once: it counts as one second.
    pub fn production(welcome: &Welcome) -> Self {
        Self {
            heartbeat_timeout: Duration::from_secs(welcome.heartbeat_s.max(1).saturating_mul(3)),
            hello_timeout: Duration::from_secs(10),
            max_message_bytes: 1024 * 1024,
        }
    }
}

/// Codes of the close frames the link sends, with the reasons in plain
/// words. The agent can tell from the code whether trying again can help.
pub mod close_code {
    /// The first message was not a valid `hello`.
    pub const BAD_HELLO: u16 = 4400;
    /// The protocol version is not one the gateway speaks.
    pub const UNSUPPORTED_VERSION: u16 = 4401;
    /// The `hello` names another node than the certificate does.
    pub const IDENTITY_MISMATCH: u16 = 4403;
    /// No hello in time, silent for too long, or not reading.
    pub const TIMEOUT: u16 = 4408;
    /// The same node connected again.
    pub const REPLACED: u16 = 4409;
    /// The node of the certificate is not in the configuration of the
    /// gateway. It may be put back: trying again helps then, and not before.
    pub const UNKNOWN_NODE: u16 = 4404;
    /// The gateway closed the connection on purpose (for instance because the
    /// node did not wake). The agent should connect again.
    pub const CLOSED: u16 = 4410;
    /// A message above the size limit (the standard code).
    pub const TOO_BIG: u16 = 1009;
    /// The gateway is not listening to the link any more.
    pub const GOING_AWAY: u16 = 1001;
}

/// Messages waiting to be written to one agent.
const OUTBOUND_QUEUE: usize = 32;

/// How long a closing handshake may take.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// Longest text accepted in the fields of a `hello`, in bytes.
const MAX_BOOT_ID: usize = 128;
const MAX_AGENT_VERSION: usize = 128;
const MAX_HOSTNAME: usize = 255;

pub fn agent_router(
    events: mpsc::Sender<LinkEvent>,
    welcome: watch::Receiver<Welcome>,
    options: LinkOptions,
) -> Router {
    let shared = Arc::new(Shared {
        events,
        welcome,
        options,
        last_id: AtomicU64::new(0),
        current: Mutex::new(HashMap::new()),
    });
    Router::new()
        .route("/agent/v1", get(upgrade))
        .with_state(shared)
}

struct Shared {
    events: mpsc::Sender<LinkEvent>,
    welcome: watch::Receiver<Welcome>,
    options: LinkOptions,
    last_id: AtomicU64,
    /// The connection each node currently has. Replacing an entry drops its
    /// sender, which tells the old connection to close.
    current: Mutex<HashMap<NodeId, Current>>,
}

struct Current {
    id: ConnectionId,
    _replaced: oneshot::Sender<()>,
}

/// The node of the request's [`PeerIdentity`]; 401 without one, before
/// anything else about the request is looked at.
struct Peer(NodeId);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        parts
            .extensions
            .get::<PeerIdentity>()
            .map(|PeerIdentity(node)| Self(node.clone()))
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

async fn upgrade(
    State(shared): State<Arc<Shared>>,
    Peer(node): Peer,
    upgrade: WebSocketUpgrade,
) -> Response {
    if shared.events.is_closed() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let max = shared.options.max_message_bytes;
    upgrade
        .max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| serve(socket, node, shared))
}

/// Why a connection ends.
#[derive(Debug)]
enum Ending {
    /// The peer closed, or the transport failed: nothing to say to it.
    PeerGone,
    /// The gateway closes, with a code and a reason the peer can read.
    Close(Close),
    /// Nobody listens to the events any more.
    ConsumerGone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Close {
    code: u16,
    /// At most 123 bytes: what a close frame can carry.
    reason: &'static str,
}

const NO_HELLO: Close = Close {
    code: close_code::TIMEOUT,
    reason: "no hello in time",
};
const SILENT: Close = Close {
    code: close_code::TIMEOUT,
    reason: "no message in time",
};
const NOT_READING: Close = Close {
    code: close_code::TIMEOUT,
    reason: "not reading what the gateway sends",
};
const BAD_HELLO: Close = Close {
    code: close_code::BAD_HELLO,
    reason: "the first message must be a valid hello",
};
const UNSUPPORTED_VERSION: Close = Close {
    code: close_code::UNSUPPORTED_VERSION,
    reason: "unsupported protocol version",
};
const IDENTITY_MISMATCH: Close = Close {
    code: close_code::IDENTITY_MISMATCH,
    reason: "the hello does not match the certificate",
};
const REPLACED: Close = Close {
    code: close_code::REPLACED,
    reason: "replaced by a new connection of the same node",
};
const UNKNOWN_NODE: Close = Close {
    code: close_code::UNKNOWN_NODE,
    reason: "this node is not in the configuration of the gateway",
};
const CLOSED: Close = Close {
    code: close_code::CLOSED,
    reason: "closed by the gateway",
};
const GOING_AWAY: Close = Close {
    code: close_code::GOING_AWAY,
    reason: "the gateway is shutting down",
};
const TOO_BIG: Close = Close {
    code: close_code::TOO_BIG,
    reason: "message too big",
};

async fn serve(mut socket: WebSocket, node: NodeId, shared: Arc<Shared>) {
    let options = &shared.options;
    let hello = match timeout(options.hello_timeout, read_hello(&mut socket, &node)).await {
        Ok(Ok(hello)) => hello,
        Ok(Err(ending)) => return refuse(socket, &node, ending).await,
        Err(_) => return refuse(socket, &node, Ending::Close(NO_HELLO)).await,
    };

    // The welcome goes out before anything else can be written to the agent.
    let mut news = shared.welcome.clone();
    let welcome = news.borrow_and_update().clone();
    if write(
        &mut socket,
        options.hello_timeout,
        &GatewayMessage::Welcome(welcome.clone()),
        None,
    )
    .await
    .is_err()
    {
        return;
    }

    let (tx, outbound) = mpsc::channel(OUTBOUND_QUEUE);
    let (closing_tx, closing) = watch::channel(None);
    let link = LinkHandle {
        outbound: tx,
        closing: Arc::new(closing_tx),
    };
    let Some((connection, replaced)) = accept(&shared, &node, &hello, link).await else {
        return refuse(socket, &node, Ending::ConsumerGone).await;
    };

    let ending = run(
        &mut socket,
        &shared,
        &node,
        connection,
        Channels {
            outbound,
            replaced,
            closing,
            welcome,
            news,
        },
    )
    .await;

    // In this order: the node's entry goes first, so a reconnection that
    // follows is not mistaken for this one; the receiver is dropped (it moved
    // into `run`), so the consumer sees `tx` closed when it learns of the end.
    forget(&shared, &node, connection).await;
    if !matches!(ending, Ending::Close(UNKNOWN_NODE)) {
        tracing::info!(node = %node, connection = connection.0, reason = describe(&ending), "agent disconnected");
    }
    let disconnected = LinkEvent::Disconnected {
        node,
        connection,
        boot_id: hello.boot_id,
    };
    // The consumer may be gone: then there is nobody to tell.
    let _ = shared.events.send(disconnected).await;
    say_goodbye(socket, ending).await;
}

/// Registers the connection as the node's current one, closing the previous,
/// and tells the consumer. Done under one lock, so that the `Connected` events
/// of a node are in the order of the ids. `None` if nobody listens.
async fn accept(
    shared: &Shared,
    node: &NodeId,
    hello: &Hello,
    link: LinkHandle,
) -> Option<(ConnectionId, oneshot::Receiver<()>)> {
    let mut current = shared.current.lock().await;
    let id = ConnectionId(shared.last_id.fetch_add(1, Ordering::Relaxed) + 1);
    let (replaced_tx, replaced_rx) = oneshot::channel();
    // The old entry, if any, is dropped here: its connection sees it.
    current.insert(
        node.clone(),
        Current {
            id,
            _replaced: replaced_tx,
        },
    );
    let connected = LinkEvent::Connected {
        node: node.clone(),
        connection: id,
        hello: hello.clone(),
        link,
    };
    if shared.events.send(connected).await.is_err() {
        current.remove(node);
        return None;
    }
    Some((id, replaced_rx))
}

/// Removes the node's entry, unless a newer connection has taken it.
async fn forget(shared: &Shared, node: &NodeId, connection: ConnectionId) {
    let mut current = shared.current.lock().await;
    if current
        .get(node)
        .is_some_and(|entry| entry.id == connection)
    {
        current.remove(node);
    }
}

/// A connection that was never accepted: nothing is emitted.
async fn refuse(socket: WebSocket, node: &NodeId, ending: Ending) {
    tracing::info!(node = %node, reason = describe(&ending), "agent connection refused");
    say_goodbye(socket, ending).await;
}

/// Tells the peer why, if it is still there.
async fn say_goodbye(socket: WebSocket, ending: Ending) {
    match ending {
        Ending::Close(close) => finish(socket, close).await,
        Ending::ConsumerGone => finish(socket, GOING_AWAY).await,
        Ending::PeerGone => {}
    }
}

fn describe(ending: &Ending) -> &'static str {
    match ending {
        Ending::PeerGone => "peer closed or lost",
        Ending::Close(close) => close.reason,
        Ending::ConsumerGone => "events are not listened to",
    }
}

/// Sends a close frame and waits a little for the peer's. Dropping the socket
/// right after the frame could reset the connection before the peer has read
/// it.
async fn finish(mut socket: WebSocket, close: Close) {
    let frame = Message::Close(Some(CloseFrame {
        code: close.code,
        reason: close.reason.into(),
    }));
    let closing = async {
        if socket.send(frame).await.is_err() {
            return;
        }
        while let Some(Ok(_)) = socket.recv().await {}
    };
    let _ = timeout(CLOSE_GRACE, closing).await;
}

/// Writes a message, and the ping that has to follow it if there is one. The
/// limit is for all of it: meanwhile the link looks at nothing else.
async fn write<S: Sink<Message> + Unpin>(
    socket: &mut S,
    limit: Duration,
    message: &GatewayMessage,
    ping: Option<Message>,
) -> Result<(), ()> {
    let Ok(text) = serde_json::to_string(message) else {
        // Only plain data goes in: this cannot happen. Skip the message.
        return Ok(());
    };
    let writing = async {
        socket.send(Message::Text(text.into())).await?;
        if let Some(ping) = ping {
            socket.send(ping).await?;
        }
        Ok::<_, S::Error>(())
    };
    match timeout(limit, writing).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// The messages of a connection that somebody wants to know the agent has read.
#[derive(Default)]
struct Confirmations {
    /// The number of the last ping.
    last: u64,
    /// By the number of the ping that followed them.
    open: VecDeque<(u64, oneshot::Sender<()>)>,
}

impl Confirmations {
    /// The ping to send after the message.
    fn ask(&mut self, read: oneshot::Sender<()>) -> Message {
        self.last += 1;
        self.open.push_back((self.last, read));
        Message::Ping(self.last.to_be_bytes().to_vec().into())
    }

    /// A pong answers its ping and those before it: a peer that finds several
    /// may answer the latest alone. One that answers none of them means nothing.
    fn pong(&mut self, payload: &[u8]) {
        let number = payload.try_into().map(u64::from_be_bytes);
        let Some(number) = number.ok().filter(|number| *number <= self.last) else {
            return;
        };
        while let Some((_, read)) = self.open.pop_front_if(|(ping, _)| *ping <= number) {
            // Whoever asked may have stopped listening.
            let _ = read.send(());
        }
    }
}

/// The versions the gateway speaks: the current and the previous one.
fn speaks(version: u32) -> bool {
    let oldest = PROTOCOL_VERSION.saturating_sub(1).max(1);
    (oldest..=PROTOCOL_VERSION).contains(&version)
}

/// Text that ends up in logs and in the database: bounded, and without
/// control characters.
fn plain(text: &str, max: usize) -> bool {
    text.len() <= max && !text.chars().any(char::is_control)
}

fn check_hello(text: &str, identity: &NodeId) -> Result<Hello, Ending> {
    let Ok(AgentMessage::Hello(hello)) = serde_json::from_str(text) else {
        return Err(Ending::Close(BAD_HELLO));
    };
    if !speaks(hello.protocol_version) {
        return Err(Ending::Close(UNSUPPORTED_VERSION));
    }
    if hello.node_id != *identity {
        return Err(Ending::Close(IDENTITY_MISMATCH));
    }
    let usable = !hello.boot_id.is_empty()
        && plain(&hello.boot_id, MAX_BOOT_ID)
        && plain(&hello.agent_version, MAX_AGENT_VERSION)
        && plain(&hello.hostname, MAX_HOSTNAME);
    if !usable {
        return Err(Ending::Close(BAD_HELLO));
    }
    Ok(hello)
}

async fn read_hello(socket: &mut WebSocket, identity: &NodeId) -> Result<Hello, Ending> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(text))) => return check_hello(text.as_str(), identity),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Binary(_))) => return Err(Ending::Close(BAD_HELLO)),
            Some(Ok(Message::Close(_))) | None => return Err(Ending::PeerGone),
            Some(Err(error)) => return Err(read_failed(&error)),
        }
    }
}

/// A read that fails is the end of the connection. A message above the limit
/// is the one failure the peer is told about.
fn read_failed(error: &axum::Error) -> Ending {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(tungstenite::Error::Capacity(_)) = cause.downcast_ref::<tungstenite::Error>() {
            return Ending::Close(TOO_BIG);
        }
        source = cause.source();
    }
    Ending::PeerGone
}

/// What was ignored on a connection, to log the first of each kind, then
/// every tenth, hundredth, thousandth...
#[derive(Default)]
struct Ignored {
    unknown: u64,
    malformed: u64,
}

enum Parsed {
    /// Boxed: a message is much larger than the other two cases.
    Message(Box<AgentMessage>),
    /// A type this build does not know: a newer agent.
    Unknown,
    Malformed(serde_json::Error),
}

/// The `type` field alone, whatever else the message holds.
#[derive(Deserialize)]
struct Tag {
    #[serde(rename = "type")]
    kind: Option<String>,
}

/// The `type` is read first and compared with the names this build knows: the
/// message is unknown only if that is a name it does not know. A message that
/// serde cannot read although its type is known is malformed, whatever the
/// error says (a known type that holds an enum with an unknown variant reads
/// like an unknown type to serde).
fn parse(text: &str) -> Parsed {
    match serde_json::from_str::<Tag>(text) {
        Ok(Tag { kind: Some(kind) }) if !AgentMessage::is_known_type(&kind) => Parsed::Unknown,
        Ok(_) => match serde_json::from_str::<AgentMessage>(text) {
            Ok(message) => Parsed::Message(Box::new(message)),
            Err(error) => Parsed::Malformed(error),
        },
        Err(error) => Parsed::Malformed(error),
    }
}

/// The `type` of a message, if it looks like one of ours: short snake_case.
/// Anything else is not worth logging.
fn message_type(text: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(text).ok();
    value
        .as_ref()
        .and_then(|value| value.get("type"))
        .and_then(serde_json::Value::as_str)
        .filter(|kind| {
            kind.len() <= 32
                && kind
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        })
        .unwrap_or("-")
        .to_owned()
}

/// What can end or feed a connection from the inside.
struct Channels {
    outbound: mpsc::Receiver<Outgoing>,
    /// Closed when a newer connection takes the node.
    replaced: oneshot::Receiver<()>,
    /// Written by [`LinkHandle`].
    closing: watch::Receiver<Option<Close>>,
    /// The values the agent has, and where others may come from.
    welcome: Welcome,
    news: watch::Receiver<Welcome>,
}

/// Waits until the consumer wants the connection closed.
async fn asked_to_close(closing: &mut watch::Receiver<Option<Close>>) -> Close {
    let asked = closing.wait_for(Option::is_some).await;
    match asked.ok().and_then(|close| *close) {
        Some(close) => close,
        // It has let go of every handle: it cannot ask any more.
        None => std::future::pending().await,
    }
}

/// Reads and writes until the connection ends.
async fn run(
    socket: &mut WebSocket,
    shared: &Shared,
    node: &NodeId,
    connection: ConnectionId,
    channels: Channels,
) -> Ending {
    let Channels {
        mut outbound,
        mut replaced,
        mut closing,
        mut welcome,
        mut news,
    } = channels;
    let options = &shared.options;
    let mut deadline = Instant::now() + options.heartbeat_timeout;
    let mut ignored = Ignored::default();
    let mut confirmations = Confirmations::default();
    // The consumer may let go of every `tx` and only listen.
    let mut writable = true;
    // And the values may be fixed.
    let mut changing = true;
    loop {
        // In this order, not at random: a peer that has already sent
        // something is not silent, even if this task was too busy to look
        // until after the time was up, so the deadline is the last thing
        // looked at. What the consumer writes comes before what the peer
        // sends, so a chatty peer cannot hold back the gateway's messages.
        // The price is that a peer that always has a frame waiting never lets
        // the deadline be looked at: that is what the check after a frame is
        // for.
        tokio::select! {
            biased;
            _ = &mut replaced => return Ending::Close(REPLACED),
            close = asked_to_close(&mut closing) => return Ending::Close(close),
            () = shared.events.closed() => return Ending::ConsumerGone,
            changed = news.changed(), if changing => {
                changing = changed.is_ok();
                let latest = news.borrow_and_update().clone();
                if latest != welcome {
                    welcome = latest;
                    let message = GatewayMessage::Welcome(welcome.clone());
                    if write(socket, options.heartbeat_timeout, &message, None).await.is_err() {
                        return Ending::Close(NOT_READING);
                    }
                }
            }
            message = outbound.recv(), if writable => match message {
                Some(Outgoing { message, read }) => {
                    let ping = read.map(|read| confirmations.ask(read));
                    let limit = options.heartbeat_timeout;
                    if write(socket, limit, &message, ping).await.is_err() {
                        return Ending::Close(NOT_READING);
                    }
                }
                None => writable = false,
            },
            frame = socket.recv() => {
                match frame {
                None | Some(Ok(Message::Close(_))) => return Ending::PeerGone,
                Some(Err(error)) => return read_failed(&error),
                Some(Ok(Message::Ping(_))) => {}
                Some(Ok(Message::Pong(payload))) => confirmations.pong(&payload),
                Some(Ok(Message::Binary(_))) => {
                    ignored.malformed += 1;
                    log_malformed(node, connection, &ignored, None);
                }
                Some(Ok(Message::Text(text))) => {
                    let text = text.as_str();
                    if text.len() > options.max_message_bytes {
                        return Ending::Close(TOO_BIG);
                    }
                    match parse(text) {
                        // A second hello changes nothing.
                        Parsed::Message(message) if matches!(*message, AgentMessage::Hello(_)) => {}
                        Parsed::Message(message) => {
                            let event = LinkEvent::Message {
                                node: node.clone(),
                                connection,
                                message: *message,
                            };
                            if shared.events.send(event).await.is_err() {
                                return Ending::ConsumerGone;
                            }
                            // Time spent waiting for the consumer is not the
                            // peer's silence.
                            deadline = Instant::now() + options.heartbeat_timeout;
                        }
                        Parsed::Unknown => {
                            ignored.unknown += 1;
                            if is_round(ignored.unknown) {
                                tracing::debug!(
                                    node = %node,
                                    connection = connection.0,
                                    count = ignored.unknown,
                                    message_type = %message_type(text),
                                    "message of an unknown type ignored"
                                );
                            }
                        }
                        Parsed::Malformed(error) => {
                            ignored.malformed += 1;
                            log_malformed(node, connection, &ignored, Some((text, &error)));
                        }
                    }
                }
                }
                // What was just read was not a sign of life (that would have
                // moved the deadline): a peer that keeps sending noise is as
                // silent as one that sends nothing.
                if Instant::now() >= deadline {
                    return Ending::Close(SILENT);
                }
            }
            () = sleep_until(deadline) => return Ending::Close(SILENT),
        }
    }
}

/// Logs the first malformed message and then every tenth power of ten, with
/// what is safe to say about it: its size, its type if it looks like one of
/// ours, and where parsing stopped, never what it said.
fn log_malformed(
    node: &NodeId,
    connection: ConnectionId,
    ignored: &Ignored,
    text: Option<(&str, &serde_json::Error)>,
) {
    if !is_round(ignored.malformed) {
        return;
    }
    match text {
        Some((text, error)) => tracing::warn!(
            node = %node,
            connection = connection.0,
            count = ignored.malformed,
            bytes = text.len(),
            message_type = %message_type(text),
            error_kind = ?error.classify(),
            line = error.line(),
            column = error.column(),
            "malformed message ignored"
        ),
        None => tracing::warn!(
            node = %node,
            connection = connection.0,
            count = ignored.malformed,
            "malformed message ignored: not a text frame"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use deceneo_proto::UnixMs;
    use tokio::time::sleep;

    use super::*;

    /// Two writes that end in time each by itself hold the link for longer than
    /// the limit.
    #[tokio::test]
    async fn a_message_and_its_ping_have_one_limit() {
        let slow = Duration::from_millis(60);
        let limit = Duration::from_millis(100);
        let peer = futures_util::sink::unfold((), |(), _: Message| async move {
            sleep(slow).await;
            Ok::<_, Infallible>(())
        });
        let mut peer = std::pin::pin!(peer);
        let message = GatewayMessage::KeepAwake {
            reason: "over".to_owned(),
            until: UnixMs(0),
        };
        let ping = Message::Ping(vec![0; 8].into());
        let written = write(&mut peer, limit, &message, Some(ping)).await;
        assert_eq!(written, Err(()));
    }
}
