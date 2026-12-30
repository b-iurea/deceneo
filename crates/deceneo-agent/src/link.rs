//! The connection with the gateway: a WebSocket the agent opens and opens
//! again for ever.
//!
//! One task connects, writes what it is given and passes on what it reads. It
//! decides nothing about the node. Whoever follows it gets, for every
//! connection, an [`Event::Opened`] with the [`Outbox`] to write to, then the
//! messages, then one [`Event::Closed`]. The first thing written must be
//! `hello`, and since every connection has an outbox of its own, nothing meant
//! for an old connection can come before it.
//!
//! # Rules
//!
//! - **Waiting before connecting again** starts at the minimum, doubles up to
//!   the maximum, with some chance in it, and starts again after a `welcome`.
//!   The code the gateway closes with (`close_code` in its `agent_link.rs`)
//!   can say better: 4410 and 1001 are asked to come back, so the wait is the
//!   minimum; 4401, 4403, 4404 and 4409 are not going to change by
//!   themselves, so it is the maximum, and the log says what to look at.
//! - **A dead connection is noticed.** With the gateway's machine gone without
//!   a word, TCP would take a quarter of an hour. So a ping goes out with every
//!   heartbeat interval, and three of them without anything read end the
//!   connection.
//! - Messages above 256 KiB end the connection. One of an unknown type is
//!   skipped, so that a newer gateway can send new kinds; so is one that does
//!   not parse. Neither is ever quoted in the log.
//! - Dropping the outbox writes what is in it and closes the connection.

use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

use deceneo_proto::{AgentMessage, GatewayMessage};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, sleep, timeout};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self, Message as Frame};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use tokio_util::sync::CancellationToken;

use crate::net::{Endpoint, Stream};
use crate::settings::{Settings, Timings};
use crate::task::AbortOnDrop;
use crate::tls;

const MAX_MESSAGE: usize = 256 * 1024;

/// Messages waiting to be written. The gateway reads as they come: with this
/// many waiting it is not reading at all. More than the main loop has to say
/// at once after `hello`, with all the updates that waited.
const OUTBOX: usize = 128;

/// The `type`s of [`GatewayMessage`] (a test compares them).
const KNOWN_TYPES: [&str; 3] = ["welcome", "keep_awake", "command"];

/// The codes of the gateway that mean more than "the connection is over".
mod close_code {
    pub(super) const GOING_AWAY: u16 = 1001;
    pub(super) const UNSUPPORTED_VERSION: u16 = 4401;
    pub(super) const IDENTITY_MISMATCH: u16 = 4403;
    pub(super) const UNKNOWN_NODE: u16 = 4404;
    pub(super) const REPLACED: u16 = 4409;
    pub(super) const CLOSED: u16 = 4410;
}

pub(crate) enum Event {
    /// Connected. Say `hello` first.
    Opened(Outbox),
    Message(GatewayMessage),
    /// The connection is over; another one will be opened.
    Closed,
}

pub(crate) struct Outgoing {
    pub(crate) message: AgentMessage,
    /// Told when the message has been written; dropped if it never will be.
    pub(crate) written: Option<oneshot::Sender<()>>,
}

/// The gateway is not reading, or the connection is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stuck;

/// Where to write the messages of one connection. Never waits.
pub(crate) struct Outbox(mpsc::Sender<Outgoing>);

impl Outbox {
    /// With the end of the writer, played by the test.
    #[cfg(test)]
    pub(crate) fn new() -> (Self, mpsc::Receiver<Outgoing>) {
        let (sender, receiver) = mpsc::channel(OUTBOX);
        (Self(sender), receiver)
    }

    pub(crate) fn send(&self, message: AgentMessage) -> Result<(), Stuck> {
        self.push(message, None)
    }

    /// Like `send`; the receiver hears when the message has been written to
    /// the connection, or that it never will.
    pub(crate) fn send_confirmed(
        &self,
        message: AgentMessage,
    ) -> Result<oneshot::Receiver<()>, Stuck> {
        let (written, confirmation) = oneshot::channel();
        self.push(message, Some(written))?;
        Ok(confirmation)
    }

    fn push(
        &self,
        message: AgentMessage,
        written: Option<oneshot::Sender<()>>,
    ) -> Result<(), Stuck> {
        self.0
            .try_send(Outgoing { message, written })
            .map_err(|_| Stuck)
    }
}

/// The task that keeps the connection, which lives as long as this.
pub(crate) struct Link {
    pub(crate) events: mpsc::Receiver<Event>,
    stop: CancellationToken,
    task: AbortOnDrop,
}

impl Link {
    /// Begins connecting to the gateway of the settings.
    pub(crate) fn open(settings: &Settings) -> anyhow::Result<Self> {
        let tls = match &settings.tls {
            Some(files) => Some(tls::to_gateway(files)?),
            None => None,
        };
        let address = settings.gateway()?;
        let scheme = if address.secure { "wss" } else { "ws" };
        let ms = Duration::from_millis;
        let timings = settings.timings;
        let (events, receiver) = mpsc::channel(64);
        let stop = CancellationToken::new();
        let connector = Connector {
            url: format!("{scheme}://{}/agent/v1", address.authority),
            endpoint: Endpoint::new(address, tls)?,
            limit: ms(timings.link_timeout_ms),
            timings,
            backoff: Backoff::new(ms(timings.backoff_min_ms), ms(timings.backoff_max_ms)),
            events,
        };
        let stopped = stop.clone();
        Ok(Self {
            events: receiver,
            stop,
            task: AbortOnDrop::spawn(connector.run(stopped)),
        })
    }

    /// Lets the last connection write what is left in its outbox, which must
    /// have been dropped, and ends.
    pub(crate) async fn finish(self, limit: Duration) {
        self.stop.cancel();
        // Nobody listens any more: what still arrives is thrown away.
        drop(self.events);
        self.task.finish(limit).await;
    }
}

/// What can end a connection, or keep it from beginning.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ending {
    /// The gateway closed it with a code.
    Closed(u16),
    /// Anything else.
    Failed(String),
}

impl Ending {
    fn failed(error: &dyn std::error::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

type Socket = WebSocketStream<Box<dyn Stream>>;

struct Connector {
    url: String,
    endpoint: Endpoint,
    /// For connecting, and for every write.
    limit: Duration,
    /// With the values of the last `welcome`.
    timings: Timings,
    backoff: Backoff,
    events: mpsc::Sender<Event>,
}

impl Connector {
    async fn run(mut self, stop: CancellationToken) {
        let mut last = None;
        while !stop.is_cancelled() {
            let connected = tokio::select! {
                () = stop.cancelled() => return,
                connected = timeout(self.limit, self.connect()) => connected,
            };
            let ending = match connected {
                Ok(Ok(socket)) => {
                    last = None;
                    let ending = self.serve(socket).await;
                    if self.events.send(Event::Closed).await.is_err() {
                        return;
                    }
                    ending
                }
                Ok(Err(ending)) => ending,
                Err(_) => Ending::Failed("no connection in time".to_owned()),
            };
            let wait = self.backoff.after(&ending, chance());
            // The same failure every half a minute is said once.
            if last.as_ref() != Some(&ending) {
                log(&ending, wait);
                last = Some(ending);
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = sleep(wait) => {}
            }
        }
    }

    /// The interval of the heartbeats, and of the pings.
    fn heartbeat(&self) -> Duration {
        Duration::from_millis(self.timings.heartbeat_ms)
    }

    async fn connect(&self) -> Result<Socket, Ending> {
        let stream = self
            .endpoint
            .connect()
            .await
            .map_err(|error| Ending::failed(&error))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = client_async_with_config(&self.url, stream, Some(config))
            .await
            .map_err(|error| Ending::failed(&error))?;
        Ok(socket)
    }

    /// Reads and writes until the connection ends.
    async fn serve(&mut self, mut socket: Socket) -> Ending {
        let (outbox, mut outgoing) = mpsc::channel(OUTBOX);
        if self
            .events
            .send(Event::Opened(Outbox(outbox)))
            .await
            .is_err()
        {
            return Ending::Failed("the agent is stopping".to_owned());
        }
        let mut pings = pings(self.heartbeat());
        let mut last_read = Instant::now();
        loop {
            tokio::select! {
                message = outgoing.recv() => match message {
                    Some(Outgoing { message, written }) => {
                        let Ok(text) = serde_json::to_string(&message) else {
                            // Only plain data goes in: this cannot happen.
                            continue;
                        };
                        if let Err(ending) = self.write(&mut socket, Frame::text(text)).await {
                            return ending;
                        }
                        if let Some(written) = written {
                            let _ = written.send(());
                        }
                    }
                    None => {
                        self.close(socket, None).await;
                        return Ending::Failed("closed by the agent".to_owned());
                    }
                },
                frame = socket.next() => {
                    last_read = Instant::now();
                    match frame {
                        Some(Ok(Frame::Text(text))) => {
                            let Some(message) = parse(text.as_str()) else {
                                continue;
                            };
                            if let GatewayMessage::Welcome(welcome) = &message {
                                self.backoff.welcomed();
                                // The main loop says which values are ignored.
                                let _ = self.timings.welcome(welcome);
                                pings = self::pings(self.heartbeat());
                            }
                            // Nobody listens: the agent is stopping, and what
                            // is in the outbox still has to be written.
                            let _ = self.events.send(Event::Message(message)).await;
                        }
                        Some(Ok(Frame::Close(frame))) => {
                            let code = frame.map(|frame| u16::from(frame.code));
                            // The answer to the closing handshake.
                            let _ = timeout(self.limit, socket.flush()).await;
                            return code.map_or_else(
                                || Ending::Failed("closed by the gateway".to_owned()),
                                Ending::Closed,
                            );
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return self.unreadable(socket, &error).await,
                        None => return Ending::Failed("connection lost".to_owned()),
                    }
                }
                _ = pings.tick() => {
                    if last_read.elapsed() > self.heartbeat().saturating_mul(3) {
                        return Ending::Failed("the gateway does not answer".to_owned());
                    }
                    let ping = Frame::Ping(tungstenite::Bytes::new());
                    if let Err(ending) = self.write(&mut socket, ping).await {
                        return ending;
                    }
                }
            }
        }
    }

    async fn write(&self, socket: &mut Socket, frame: Frame) -> Result<(), Ending> {
        match timeout(self.limit, socket.send(frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Ending::failed(&error)),
            Err(_) => Err(Ending::Failed("the gateway does not read".to_owned())),
        }
    }

    async fn unreadable(&self, socket: Socket, error: &tungstenite::Error) -> Ending {
        if matches!(error, tungstenite::Error::Capacity(_)) {
            let frame = CloseFrame {
                code: CloseCode::Size,
                reason: "message too big".into(),
            };
            self.close(socket, Some(frame)).await;
        }
        Ending::failed(error)
    }

    /// Closes and reads until the gateway has closed too: with something left
    /// unread the connection would be reset, and what was written last could
    /// be lost.
    async fn close(&self, mut socket: Socket, frame: Option<CloseFrame>) {
        let closing = async {
            if socket.close(frame).await.is_ok() {
                while let Some(Ok(_)) = socket.next().await {}
            }
        };
        let _ = timeout(self.limit, closing).await;
    }
}

fn pings(every: Duration) -> Interval {
    let mut pings = interval_at(Instant::now() + every, every);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    pings
}

fn log(ending: &Ending, wait: Duration) {
    let retry_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
    match ending {
        Ending::Closed(close_code::UNSUPPORTED_VERSION) => tracing::error!(
            retry_ms,
            "the gateway does not speak the protocol of this agent: update the older of the two"
        ),
        Ending::Closed(close_code::IDENTITY_MISMATCH) => tracing::error!(
            retry_ms,
            "the certificate of this node is for another node: check node_id and tls.cert"
        ),
        Ending::Closed(close_code::UNKNOWN_NODE) => tracing::error!(
            retry_ms,
            "this node is not in the configuration of the gateway: put it back there, or stop this agent"
        ),
        Ending::Closed(close_code::REPLACED) => tracing::error!(
            retry_ms,
            "another agent has connected as this node: two nodes have the same identity"
        ),
        Ending::Closed(code) => tracing::warn!(code, retry_ms, "the gateway closed the connection"),
        Ending::Failed(why) => tracing::warn!(why, retry_ms, "no connection with the gateway"),
    }
}

/// The message, or `None` after a log line that says nothing of its content.
fn parse(text: &str) -> Option<GatewayMessage> {
    #[derive(Deserialize)]
    struct Tag {
        r#type: String,
    }
    let error = match serde_json::from_str(text) {
        Ok(message) => return Some(message),
        Err(error) => error,
    };
    let tag = serde_json::from_str::<Tag>(text).ok();
    let known = tag.and_then(|tag| KNOWN_TYPES.into_iter().find(|known| *known == tag.r#type));
    match known {
        Some(kind) => tracing::warn!(
            kind,
            bytes = text.len(),
            error_kind = ?error.classify(),
            "unreadable message of the gateway skipped"
        ),
        None => tracing::debug!(bytes = text.len(), "message of an unknown type skipped"),
    }
    None
}

/// How long to wait before connecting again.
#[derive(Debug)]
struct Backoff {
    min: Duration,
    max: Duration,
    /// The next wait, before chance has its part.
    next: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    fn welcomed(&mut self) {
        self.next = self.min;
    }

    /// `chance` is between 0 and 1.
    fn after(&mut self, ending: &Ending, chance: f64) -> Duration {
        match ending {
            Ending::Closed(close_code::CLOSED | close_code::GOING_AWAY) => {
                self.next = self.min;
                self.min
            }
            Ending::Closed(
                close_code::UNSUPPORTED_VERSION
                | close_code::IDENTITY_MISMATCH
                | close_code::UNKNOWN_NODE
                | close_code::REPLACED,
            ) => {
                self.next = self.max;
                self.max
            }
            Ending::Closed(_) | Ending::Failed(_) => {
                // A quarter more or less, so that nodes that lost the gateway
                // together do not come back together.
                let wait = self.next.mul_f64(0.75 + chance / 2.0);
                self.next = self.next.saturating_mul(2).min(self.max);
                wait.clamp(self.min, self.max)
            }
        }
    }
}

/// A number between 0 and 1, different at every call. The standard library
/// seeds its hash maps with the randomness of the system.
fn chance() -> f64 {
    let bits = RandomState::new().hash_one(0_u8);
    f64::from(u32::try_from(bits >> 32).unwrap_or(0)) / f64::from(u32::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn backoff() -> Backoff {
        Backoff::new(S, 30 * S)
    }

    fn lost() -> Ending {
        Ending::Failed("lost".to_owned())
    }

    /// The waits after `count` failures, without chance (a half changes
    /// nothing).
    fn waits(backoff: &mut Backoff, count: usize) -> Vec<u64> {
        (0..count)
            .map(|_| backoff.after(&lost(), 0.5).as_secs())
            .collect()
    }

    #[test]
    fn the_wait_doubles_up_to_the_maximum() {
        assert_eq!(waits(&mut backoff(), 7), [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn a_welcome_starts_it_again() {
        let mut backoff = backoff();
        waits(&mut backoff, 5);
        backoff.welcomed();
        assert_eq!(waits(&mut backoff, 3), [1, 2, 4]);
    }

    #[test]
    fn chance_moves_the_wait_within_the_limits() {
        let at = |failures: usize, chance: f64| {
            let mut backoff = backoff();
            waits(&mut backoff, failures);
            backoff.after(&lost(), chance)
        };
        assert_eq!(at(2, 0.0), 3 * S);
        assert_eq!(at(2, 1.0), 5 * S);
        // Never less than the minimum or more than the maximum.
        assert_eq!(at(0, 0.0), S);
        assert_eq!(at(9, 1.0), 30 * S);
        assert!(at(9, 0.0) < 30 * S);
    }

    #[test]
    fn asked_to_come_back_it_does_at_once() {
        for code in [4410, 1001] {
            let mut backoff = backoff();
            waits(&mut backoff, 5);
            assert_eq!(backoff.after(&Ending::Closed(code), 1.0), S, "{code}");
            assert_eq!(waits(&mut backoff, 2), [1, 2], "{code}");
        }
    }

    #[test]
    fn a_refusal_that_will_not_change_waits_the_longest() {
        for code in [4401, 4403, 4404, 4409] {
            let mut backoff = backoff();
            assert_eq!(backoff.after(&Ending::Closed(code), 0.0), 30 * S, "{code}");
            assert_eq!(waits(&mut backoff, 1), [30], "{code}");
        }
        // The others are failures like any other.
        let mut backoff = backoff();
        assert_eq!(backoff.after(&Ending::Closed(4408), 0.5), S);
        assert_eq!(backoff.after(&Ending::Closed(1009), 0.5), 2 * S);
    }

    #[test]
    fn the_known_types_are_the_ones_of_the_protocol() {
        use deceneo_proto::{SignedCommand, UnixMs, Welcome};
        let command = SignedCommand {
            payload: String::new(),
            key_id: String::new(),
            signature: String::new(),
        };
        let messages = [
            GatewayMessage::Welcome(Welcome {
                heartbeat_s: 1,
                telemetry_s: 1,
                idle_timeout_s: 1,
                orphan_timeout_s: 1,
            }),
            GatewayMessage::KeepAwake {
                reason: String::new(),
                until: UnixMs(0),
            },
            GatewayMessage::Command(command),
        ];
        for (message, known) in messages.into_iter().zip(KNOWN_TYPES) {
            // One more variant does not compile until it is added above.
            match message {
                GatewayMessage::Welcome(_)
                | GatewayMessage::KeepAwake { .. }
                | GatewayMessage::Command(_) => {}
            }
            let value = serde_json::to_value(&message).unwrap();
            assert_eq!(value["type"], known);
            assert_eq!(parse(&value.to_string()), Some(message));
        }
        assert_eq!(parse(r#"{"type":"pair_start","model":"x"}"#), None);
        assert_eq!(parse(r#"{"type":"keep_awake"}"#), None);
        assert_eq!(parse("not json"), None);
    }

    #[test]
    fn chance_is_between_zero_and_one_and_changes() {
        let draws: Vec<f64> = (0..100).map(|_| chance()).collect();
        assert!(draws.iter().all(|draw| (0.0..=1.0).contains(draw)));
        assert!(draws.iter().any(|draw| *draw < 0.5));
        assert!(draws.iter().any(|draw| *draw > 0.5));
    }
}
