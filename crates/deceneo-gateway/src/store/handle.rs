//! The handle the rest of the gateway holds: [`Store`].

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use deceneo_proto::{NodeId, Telemetry, UnixMs};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::records::{
    CALL_COLUMNS, CallRecord, CommandRecord, NodeEventRecord, NodeSession, SavedConfig, SessionId,
    TelemetryRecord, call_from_row, command_from_row, session_from_row, telemetry_from_row,
};
use super::schema::{SYNCHRONOUS, connect};
use super::worker::{self, Counters, Message, Write};
use super::{StoreError, StoreOptions};
use crate::throttle::is_round;

struct Shared {
    sender: Option<mpsc::Sender<Message>>,
    worker: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    telemetry_queue: usize,
    next_session: AtomicU64,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Closing the queue ends the worker once it has written what is in it.
        self.sender.take();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("the store thread panicked");
        }
    }
}

/// How the writing goes, in numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreHealth {
    /// `false` while a write cannot be made and is tried again and again; for
    /// good if a write has found the database damaged, whatever the next ones
    /// say, or if the writer has died.
    pub writable: bool,
    /// Writes asked for and not made yet.
    pub waiting_writes: usize,
    /// How long the first of them has been waiting.
    pub oldest_waiting: Option<Duration>,
    /// See [`Store::failed_writes`].
    pub failed_writes: u64,
    /// See [`Store::dropped_telemetry`].
    pub dropped_telemetry: u64,
}

/// A handle to the database. Clones share one connection and one queue.
#[derive(Clone)]
pub struct Store {
    shared: Arc<Shared>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Opens the database at `path`, creating it (mode 0600) if needed. The
    /// directory must exist. Quick, but not async: do it at start-up.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, StoreOptions::default())
    }

    pub fn open_with(path: &Path, options: StoreOptions) -> Result<Self, StoreError> {
        // The day of the daily clean-up starts now, not when the thread does.
        let opened_at = options.clock.now();
        let connection = connect(path, &options)?;
        let first_session: i64 = connection.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM node_sessions",
            [],
            |row| row.get(0),
        )?;
        let queue = worker::spawn(
            connection,
            options.clock,
            options.max_retry_pause,
            opened_at,
        )?;
        Ok(Self {
            shared: Arc::new(Shared {
                sender: Some(queue.sender),
                worker: Some(queue.thread),
                counters: queue.counters,
                telemetry_queue: options.telemetry_queue,
                next_session: AtomicU64::new(u64::try_from(first_session).unwrap_or(1)),
            }),
        })
    }

    /// Records a call that has arrived.
    pub fn record_call(&self, call: CallRecord) {
        self.submit(Write::Call(Box::new(call)));
    }

    /// Replaces the row of the call with the same id by `call`, whole. A call
    /// that was never recorded is recorded.
    pub fn update_call(&self, call: CallRecord) {
        self.submit(Write::UpdateCall(Box::new(call)));
    }

    pub fn record_node_event(&self, event: NodeEventRecord) {
        self.submit(Write::NodeEvent(event));
    }

    /// Starts a session of `node` and returns its id at once.
    pub fn open_session(&self, node: &NodeId, started_at: UnixMs, wake_reason: &str) -> SessionId {
        let id = SessionId(self.shared.next_session.fetch_add(1, Ordering::Relaxed));
        self.submit(Write::OpenSession(NodeSession {
            id,
            node: node.clone(),
            started_at,
            wake_reason: wake_reason.to_owned(),
            ended_at: None,
            end_reason: None,
            energy_wh: None,
        }));
        id
    }

    pub fn close_session(
        &self,
        id: SessionId,
        ended_at: UnixMs,
        reason: &str,
        energy_wh: Option<f64>,
    ) {
        self.submit(Write::CloseSession {
            id,
            ended_at,
            reason: reason.to_owned(),
            energy_wh,
        });
    }

    /// Keeps `sample` unless the node already has one within a minute of
    /// `at`, or the queue of samples is full (then it is counted in
    /// [`Self::dropped_telemetry`]).
    pub fn record_telemetry(&self, node: &NodeId, at: UnixMs, sample: &Telemetry) {
        let counters = &self.shared.counters;
        let Ok(data) = serde_json::to_string(sample) else {
            // Plain data: this cannot happen.
            return;
        };
        let queued = counters.pending_telemetry.fetch_add(1, Ordering::AcqRel);
        if queued >= self.shared.telemetry_queue {
            counters.pending_telemetry.fetch_sub(1, Ordering::AcqRel);
            let dropped = counters.dropped_telemetry.fetch_add(1, Ordering::Relaxed) + 1;
            if is_round(dropped) {
                tracing::warn!(dropped, "telemetry queue is full: samples are dropped");
            }
            return;
        }
        self.submit(Write::Telemetry {
            node: node.clone(),
            at,
            data,
        });
    }

    pub fn record_command(&self, command: CommandRecord) {
        self.submit(Write::Command(command));
    }

    /// The latest calls, newest first.
    pub async fn recent_calls(&self, limit: usize) -> Result<Vec<CallRecord>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {CALL_COLUMNS} FROM calls ORDER BY received_at DESC, rowid DESC LIMIT ?1"
            ))?;
            statement
                .query_map([limit], call_from_row)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    /// The latest node sessions, newest first.
    pub async fn node_sessions(&self, limit: usize) -> Result<Vec<NodeSession>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT id, node, started_at, wake_reason, ended_at, end_reason, energy_wh \
                 FROM node_sessions ORDER BY started_at DESC, id DESC LIMIT ?1",
            )?;
            statement
                .query_map([limit], session_from_row)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    /// The latest commands, the last one delivered first.
    pub async fn recent_commands(&self, limit: usize) -> Result<Vec<CommandRecord>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT command_id, node, action, issued_at, delivered_at, status, updated_at, \
                 message FROM commands \
                 ORDER BY COALESCE(delivered_at, issued_at) DESC, command_id LIMIT ?1",
            )?;
            statement
                .query_map([limit], command_from_row)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    /// The latest sample of each of `nodes` that has one, in their order, up to
    /// `limit` of them. One step into the primary key for each, however many
    /// samples there are.
    pub async fn latest_telemetry(
        &self,
        nodes: Vec<NodeId>,
        limit: usize,
    ) -> Result<Vec<TelemetryRecord>, StoreError> {
        self.read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT node, at, data FROM telemetry WHERE node = ?1 ORDER BY at DESC LIMIT 1",
            )?;
            let latest = nodes.iter().filter_map(|node| {
                let sample = statement.query_row([node.as_str()], telemetry_from_row);
                sample.optional().transpose()
            });
            latest.take(limit).collect()
        })
        .await
    }

    /// The configuration saved last, if there is one.
    pub async fn saved_config(&self) -> Result<Option<SavedConfig>, StoreError> {
        self.read(|connection| {
            let row = connection.query_row(
                "SELECT version, saved_at, document FROM config",
                [],
                |row| {
                    let version: i64 = row.get(0)?;
                    Ok(SavedConfig {
                        version: u64::try_from(version)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, version))?,
                        saved_at: UnixMs(row.get(1)?),
                        document: row.get(2)?,
                    })
                },
            );
            row.optional()
        })
        .await
    }

    /// Saves `config` in place of the last one. Unlike the other writes this
    /// one says how it went, because the configuration must not be used
    /// otherwise. It is not tried again. It waits its turn for at most `limit`:
    /// after [`StoreError::Busy`] it is certain that it is not saved, and that
    /// it will not be later. When it is saved it is on the disk: a power cut
    /// does not bring the previous one back.
    pub async fn save_config(
        &self,
        config: SavedConfig,
        limit: Duration,
    ) -> Result<(), StoreError> {
        let (started, mut turn) = oneshot::channel();
        let counters = Arc::clone(&self.shared.counters);
        let saving = self.read(move |connection| {
            // Nobody waits for it any more: it must not happen.
            if started.send(()).is_err() {
                return Ok(());
            }
            write_config(connection, &config)
                .inspect_err(|error| counters.note_damage(error, "config"))
        });
        let mut saving = std::pin::pin!(saving);
        let waited = tokio::select! {
            biased;
            saved = saving.as_mut() => return saved,
            waited = timeout(limit, &mut turn) => waited,
        };
        if waited.is_err() {
            // Its turn may have come in this very moment. Once closed it is one
            // or the other: begun, or never to begin.
            turn.close();
            if turn.try_recv().is_err() {
                return Err(StoreError::Busy);
            }
        }
        // Under way: it is over when it is over.
        saving.await
    }

    pub fn health(&self) -> StoreHealth {
        let counters = &self.shared.counters;
        let (waiting_writes, oldest) = {
            let waiting = counters.waiting();
            (waiting.len(), waiting.front().copied())
        };
        let writer = self.shared.worker.as_ref();
        let alive = writer.is_some_and(|writer| !writer.is_finished());
        StoreHealth {
            writable: alive && !counters.blocked.load(Ordering::Relaxed) && !counters.is_damaged(),
            waiting_writes,
            oldest_waiting: oldest.map(|since| since.elapsed()),
            failed_writes: self.failed_writes(),
            dropped_telemetry: self.dropped_telemetry(),
        }
    }

    /// Telemetry samples dropped because their queue was full, since open.
    pub fn dropped_telemetry(&self) -> u64 {
        self.shared
            .counters
            .dropped_telemetry
            .load(Ordering::Relaxed)
    }

    /// Writes lost, since open: because of something about the record (a
    /// constraint, a value of the wrong type), or because the database is
    /// damaged ([`StoreHealth::writable`] tells which). A write that only has
    /// to wait (a lock, a full disk) is not lost and is not counted here.
    pub fn failed_writes(&self) -> u64 {
        self.shared.counters.failed_writes.load(Ordering::Relaxed)
    }

    fn submit(&self, write: Write) {
        let mut waiting = self.shared.counters.waiting();
        waiting.push_back(Instant::now());
        self.send(Message::Write(write));
    }

    fn send(&self, message: Message) {
        let delivered = self
            .shared
            .sender
            .as_ref()
            .is_some_and(|sender| sender.send(message).is_ok());
        if !delivered {
            // The writer thread is gone: it panicked.
            self.shared
                .counters
                .failed_writes
                .fetch_add(1, Ordering::Relaxed);
            tracing::error!("the store thread is gone: a write was lost");
        }
    }

    async fn read<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, StoreError> {
        let (reply, answer) = oneshot::channel();
        self.send(Message::Read(Box::new(move |connection| {
            // The caller may have stopped waiting.
            let _ = reply.send(query(connection));
        })));
        answer
            .await
            .map_err(|_| StoreError::Closed)?
            .map_err(StoreError::from)
    }
}

/// The other writes reach the disk when the system pleases, and a power cut can
/// undo the last ones. Not this one: it may be the one that locks a client out.
fn write_config(connection: &Connection, config: &SavedConfig) -> rusqlite::Result<()> {
    let version = i64::try_from(config.version)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    // In WAL mode this syncs the journal at each commit.
    connection.pragma_update(None, "synchronous", "FULL")?;
    let written = connection.execute(
        "INSERT OR REPLACE INTO config (id, version, saved_at, document) VALUES (1, ?1, ?2, ?3)",
        params![version, config.saved_at.0, config.document],
    );
    if let Err(error) = connection.pragma_update(None, "synchronous", SYNCHRONOUS) {
        // Slower, not wrong.
        tracing::warn!(%error, "every write of the database is synced from now on");
    }
    written.map(|_| ())
}
