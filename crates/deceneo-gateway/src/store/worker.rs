//! The writer thread: the queue it reads, what it does with each message and
//! what it does when a write fails.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use deceneo_proto::{Clock, NodeId, UnixMs};
use rusqlite::{Connection, ErrorCode, params};

use super::records::{
    CALL_UPSERT, CallRecord, CommandRecord, NodeEventRecord, NodeSession, SessionId, clip,
    insert_call, session_id_to_sql,
};
use super::schema::{MS_PER_DAY, prune_telemetry};
use crate::throttle::{Counter, is_round};

const TELEMETRY_MIN_GAP_MS: i64 = 60_000;
/// How often an idle writer looks at the clock, to prune on time.
const IDLE_CHECK: Duration = Duration::from_secs(60);
/// The pause before the second try of a write that could not be made for a
/// reason that may pass; it doubles from there, up to
/// `StoreOptions::max_retry_pause`.
const FIRST_RETRY_PAUSE: Duration = Duration::from_millis(10);
/// A clean-up of old telemetry that failed is tried again after this long.
const PRUNE_RETRY_MS: i64 = 60_000;

pub(super) enum Write {
    Call(Box<CallRecord>),
    UpdateCall(Box<CallRecord>),
    NodeEvent(NodeEventRecord),
    OpenSession(NodeSession),
    CloseSession {
        id: SessionId,
        ended_at: UnixMs,
        reason: String,
        energy_wh: Option<f64>,
    },
    Telemetry {
        node: NodeId,
        at: UnixMs,
        data: String,
    },
    Command(CommandRecord),
}

pub(super) enum Message {
    Write(Write),
    Read(Box<dyn FnOnce(&Connection) + Send>),
}

#[derive(Default)]
pub(super) struct Counters {
    pub(super) pending_telemetry: AtomicUsize,
    pub(super) dropped_telemetry: AtomicU64,
    pub(super) failed_writes: AtomicU64,
    /// When each write that is not made yet was asked for, in order.
    waiting: Mutex<VecDeque<Instant>>,
    /// The write at the head could not be made and is being tried again.
    pub(super) blocked: AtomicBool,
    /// Writes that failed because the database is damaged. Never goes back to
    /// zero: with one damaged table the others go on working, and what the
    /// last write says would change at every write.
    damage: Counter,
}

impl Counters {
    /// To be held while a write is put in the queue, so that both have the
    /// same order. Nothing slow happens under it.
    pub(super) fn waiting(&self) -> MutexGuard<'_, VecDeque<Instant>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a write has found the database damaged, since it was opened.
    pub(super) fn is_damaged(&self) -> bool {
        self.damage.count() > 0
    }

    /// To be told of every write that failed, whoever asked for it. Takes note
    /// if the reason is damage; the log hears of it now and then.
    pub(super) fn note_damage(&self, error: &rusqlite::Error, table: &'static str) {
        if Failure::of(error) != Failure::Damage {
            return;
        }
        let times = self.damage.next();
        if is_round(times) {
            tracing::error!(
                times,
                %error,
                table,
                "the database is damaged: records are being lost, and it takes another \
                 database and a restart to end this"
            );
        }
    }
}

/// The queue to the writer thread, and what comes with it.
pub(super) struct Queue {
    pub(super) sender: mpsc::Sender<Message>,
    pub(super) counters: Arc<Counters>,
    pub(super) thread: JoinHandle<()>,
}

/// Starts the thread that owns `connection`; `opened_at` is when the database
/// was opened, so the first daily clean-up is a day after.
pub(super) fn spawn(
    connection: Connection,
    clock: Arc<dyn Clock>,
    max_retry_pause: Duration,
    opened_at: UnixMs,
) -> io::Result<Queue> {
    let (sender, receiver) = mpsc::channel();
    let counters = Arc::new(Counters::default());
    let worker = Worker {
        connection,
        receiver,
        counters: Arc::clone(&counters),
        clock,
        max_retry_pause,
        opened_at,
    };
    let thread = thread::Builder::new()
        .name("deceneo-store".to_owned())
        .spawn(move || worker.run())?;
    Ok(Queue {
        sender,
        counters,
        thread,
    })
}

/// The thread that owns the connection.
struct Worker {
    connection: Connection,
    receiver: mpsc::Receiver<Message>,
    counters: Arc<Counters>,
    clock: Arc<dyn Clock>,
    max_retry_pause: Duration,
    /// When the database was opened: the first clean-up is a day after.
    opened_at: UnixMs,
}

/// When old telemetry was last deleted, and when to try again if it failed.
struct CleanUp {
    last: UnixMs,
    retry_after: UnixMs,
    /// How many times in a row it has failed.
    failures: u64,
}

impl CleanUp {
    fn new(last: UnixMs) -> Self {
        Self {
            last,
            retry_after: last,
            failures: 0,
        }
    }
}

impl Worker {
    fn run(self) {
        let mut clean_up = CleanUp::new(self.opened_at);
        loop {
            let message = match self.receiver.recv_timeout(IDLE_CHECK) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                // The last handle is gone and everything queued is written.
                Err(RecvTimeoutError::Disconnected) => break,
            };
            self.prune_if_due(&mut clean_up);
            match message {
                Some(Message::Write(write)) => self.write(&write),
                Some(Message::Read(read)) => read(&self.connection),
                None => {}
            }
        }
    }

    /// Once a day, by the clock; checked at every message and when idle. A
    /// clean-up that fails (the database is locked, the disk is full) does not
    /// count: it is tried again a minute later, not a day. The log hears of the
    /// 1st, 10th, 100th failure in a row, because it may never succeed.
    fn prune_if_due(&self, clean_up: &mut CleanUp) {
        let now = self.clock.now();
        if now < clean_up.last {
            // The clock was set back.
            clean_up.last = now;
        }
        clean_up.retry_after = clean_up
            .retry_after
            .min(UnixMs(now.0.saturating_add(PRUNE_RETRY_MS)));
        if now.0.saturating_sub(clean_up.last.0) < MS_PER_DAY || now < clean_up.retry_after {
            return;
        }
        match prune_telemetry(&self.connection, now) {
            Ok(_) => {
                clean_up.last = now;
                clean_up.failures = 0;
            }
            Err(error) => {
                clean_up.failures += 1;
                if is_round(clean_up.failures) {
                    tracing::error!(
                        times = clean_up.failures,
                        %error,
                        "cannot delete old telemetry: will try again"
                    );
                }
                self.counters.note_damage(&error, "telemetry");
                clean_up.retry_after = UnixMs(now.0.saturating_add(PRUNE_RETRY_MS));
            }
        }
    }

    fn write(&self, write: &Write) {
        let is_telemetry = matches!(write, Write::Telemetry { .. });
        let mut attempt: u64 = 1;
        while let Err(error) = apply(&self.connection, write) {
            let table = table_of(write);
            match Failure::of(&error) {
                // The lock of another process, a full disk, a disk that
                // fails: the record is not given up, however long that takes,
                // because what the database says would then be false (a call
                // that ended well would stay pending). Everything queued
                // behind it waits too, the callers do not.
                Failure::MayPass => {
                    if is_round(attempt) {
                        tracing::warn!(
                            attempt,
                            %error,
                            table,
                            "write cannot be made now: it is tried again"
                        );
                    }
                    self.counters.blocked.store(true, Ordering::Relaxed);
                    thread::sleep(retry_pause(attempt, self.max_retry_pause));
                    attempt += 1;
                }
                // Trying again changes nothing.
                Failure::Record => {
                    self.counters.failed_writes.fetch_add(1, Ordering::Relaxed);
                    // The error names a constraint or a condition, never a value.
                    tracing::error!(%error, table, "write failed");
                    break;
                }
                // Neither here.
                Failure::Damage => {
                    self.counters.failed_writes.fetch_add(1, Ordering::Relaxed);
                    self.counters.note_damage(&error, table);
                    break;
                }
            }
        }
        self.counters.blocked.store(false, Ordering::Relaxed);
        self.counters.waiting().pop_front();
        if is_telemetry {
            self.counters
                .pending_telemetry
                .fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Why a write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// It may succeed later without a change to the record: a lock, a full
    /// disk, a failing disk, a file that cannot be opened or written for now.
    MayPass,
    /// Something about this record alone; the others can be written.
    Record,
    /// Everything else: a corrupt file, a missing table, and what nobody has
    /// thought of. It will happen again with other records.
    Damage,
}

impl Failure {
    fn of(error: &rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(failure, _) => match failure.code {
                ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::DiskFull
                | ErrorCode::SystemIoFailure
                | ErrorCode::CannotOpen
                | ErrorCode::ReadOnly
                | ErrorCode::OutOfMemory
                | ErrorCode::FileLockingProtocolFailed
                | ErrorCode::OperationInterrupted => Self::MayPass,
                ErrorCode::ConstraintViolation | ErrorCode::TypeMismatch | ErrorCode::TooBig => {
                    Self::Record
                }
                _ => Self::Damage,
            },
            // A value SQLite cannot hold.
            rusqlite::Error::ToSqlConversionFailure(_)
            | rusqlite::Error::IntegralValueOutOfRange(..) => Self::Record,
            _ => Self::Damage,
        }
    }
}

/// The wait before the next try of a write, after `attempt` tries: 10 ms,
/// doubling, up to `max`.
fn retry_pause(attempt: u64, max: Duration) -> Duration {
    let doublings = u32::try_from(attempt.saturating_sub(1))
        .unwrap_or(u32::MAX)
        .min(20);
    FIRST_RETRY_PAUSE.saturating_mul(1 << doublings).min(max)
}

fn table_of(write: &Write) -> &'static str {
    match write {
        Write::Call(_) | Write::UpdateCall(_) => "calls",
        Write::NodeEvent(_) => "node_events",
        Write::OpenSession(_) | Write::CloseSession { .. } => "node_sessions",
        Write::Telemetry { .. } => "telemetry",
        Write::Command(_) => "commands",
    }
}

fn apply(connection: &Connection, write: &Write) -> rusqlite::Result<()> {
    match write {
        Write::Call(call) => insert_call(connection, "", call),
        Write::UpdateCall(call) => insert_call(connection, CALL_UPSERT, call),
        Write::NodeEvent(event) => {
            connection.execute(
                "INSERT INTO node_events (node, at, kind, from_phase, to_phase, cause) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    event.node.as_str(),
                    event.at.0,
                    clip(&event.kind),
                    event.from.as_deref().map(clip),
                    event.to.as_deref().map(clip),
                    clip(&event.cause),
                ],
            )?;
            Ok(())
        }
        Write::OpenSession(session) => {
            connection.execute(
                "INSERT INTO node_sessions (id, node, started_at, wake_reason) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    session_id_to_sql(session.id)?,
                    session.node.as_str(),
                    session.started_at.0,
                    clip(&session.wake_reason),
                ],
            )?;
            Ok(())
        }
        Write::CloseSession {
            id,
            ended_at,
            reason,
            energy_wh,
        } => {
            connection.execute(
                "UPDATE node_sessions SET ended_at = ?2, end_reason = ?3, energy_wh = ?4 \
                 WHERE id = ?1",
                params![session_id_to_sql(*id)?, ended_at.0, clip(reason), energy_wh],
            )?;
            Ok(())
        }
        Write::Telemetry { node, at, data } => {
            // At most one sample in any minute: decided by what is stored, so
            // that it also holds across a restart.
            connection.execute(
                "INSERT INTO telemetry (node, at, data) SELECT ?1, ?2, ?3 \
                 WHERE NOT EXISTS (SELECT 1 FROM telemetry \
                                   WHERE node = ?1 AND at > ?2 - ?4 AND at < ?2 + ?4)",
                params![node.as_str(), at.0, data, TELEMETRY_MIN_GAP_MS],
            )?;
            Ok(())
        }
        Write::Command(command) => {
            connection.execute(
                "INSERT OR REPLACE INTO commands \
                 (command_id, node, action, issued_at, delivered_at, status, updated_at, message) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    clip(&command.command_id),
                    command.node.as_str(),
                    clip(&command.action),
                    command.issued_at.0,
                    command.delivered_at.map(|at| at.0),
                    clip(&command.status),
                    command.updated_at.0,
                    command.message.as_deref().map(clip),
                ],
            )?;
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_nobody_thought_of_is_damage() {
        use rusqlite::ffi;
        let failure =
            |code| Failure::of(&rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        for code in [
            ffi::SQLITE_BUSY,
            ffi::SQLITE_LOCKED,
            ffi::SQLITE_FULL,
            ffi::SQLITE_IOERR,
            ffi::SQLITE_IOERR_WRITE,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_NOMEM,
            ffi::SQLITE_PROTOCOL,
            ffi::SQLITE_INTERRUPT,
        ] {
            assert_eq!(failure(code), Failure::MayPass, "{code}");
        }
        for code in [
            ffi::SQLITE_CONSTRAINT,
            ffi::SQLITE_CONSTRAINT_PRIMARYKEY,
            ffi::SQLITE_MISMATCH,
            ffi::SQLITE_TOOBIG,
        ] {
            assert_eq!(failure(code), Failure::Record, "{code}");
        }
        for code in [
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_PERM,
            ffi::SQLITE_AUTH,
            ffi::SQLITE_SCHEMA,
            ffi::SQLITE_MISUSE,
            // No such table, among others.
            ffi::SQLITE_ERROR,
            // One that does not exist.
            99,
        ] {
            assert_eq!(failure(code), Failure::Damage, "{code}");
        }
        assert_eq!(
            Failure::of(&rusqlite::Error::IntegralValueOutOfRange(0, 1)),
            Failure::Record
        );
        let too_big = session_id_to_sql(SessionId(u64::MAX)).unwrap_err();
        assert_eq!(Failure::of(&too_big), Failure::Record);
        assert_eq!(Failure::of(&rusqlite::Error::InvalidQuery), Failure::Damage);
    }

    /// Runs `work` and gives back what it has logged.
    fn logged(work: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, work);
        String::from_utf8(log.0.lock().unwrap().clone()).unwrap()
    }

    /// A worker on a database without tables, opened at 0.
    fn worker(clock: Arc<dyn Clock>) -> Worker {
        Worker {
            connection: Connection::open_in_memory().unwrap(),
            receiver: mpsc::channel().1,
            counters: Arc::default(),
            clock,
            max_retry_pause: Duration::ZERO,
            opened_at: UnixMs(0),
        }
    }

    /// A gateway writes several records for each call.
    #[test]
    fn damage_does_not_fill_the_log() {
        let worker = worker(Arc::new(deceneo_proto::SystemClock));
        let log = logged(|| {
            for number in 0..150 {
                worker.write(&Write::CloseSession {
                    id: SessionId(number),
                    ended_at: UnixMs(0),
                    reason: "test".to_owned(),
                    energy_wh: None,
                });
            }
        });
        assert!(worker.counters.is_damaged());
        assert_eq!(worker.counters.failed_writes.load(Ordering::Relaxed), 150);
        assert_eq!(log.matches("ERROR").count(), 3, "at 1, 10 and 100: {log}");
        assert_eq!(log.lines().count(), 3, "{log}");
    }

    /// It is tried again every minute, for as long as the gateway runs.
    #[test]
    fn a_clean_up_that_always_fails_does_not_fill_the_log() {
        let clock = Arc::new(deceneo_proto::ManualClock::new(UnixMs(MS_PER_DAY)));
        let worker = worker(clock.clone());
        let mut clean_up = CleanUp::new(UnixMs(0));
        let mut fail = |times: u32| {
            logged(|| {
                for _ in 0..times {
                    worker.prune_if_due(&mut clean_up);
                    clock.advance(Duration::from_millis(PRUNE_RETRY_MS.unsigned_abs()));
                }
            })
        };
        let log = fail(150);
        let count = |log: &str| log.matches("cannot delete old telemetry").count();
        assert_eq!(count(&log), 3, "at 1, 10 and 100: {log}");
        assert!(worker.counters.is_damaged());
        let damage = log.matches("the database is damaged").count();
        assert_eq!((damage, log.lines().count()), (3, 6), "{log}");

        // Another trouble, after one that has passed, is news.
        let table = "CREATE TABLE telemetry (node TEXT, at INTEGER, data TEXT)";
        worker.connection.execute_batch(table).unwrap();
        assert_eq!(fail(1), "");
        worker
            .connection
            .execute_batch("DROP TABLE telemetry")
            .unwrap();
        clock.advance(Duration::from_millis(MS_PER_DAY.unsigned_abs()));
        assert_eq!(count(&fail(9)), 1);
    }

    #[test]
    fn the_pause_between_tries_doubles_up_to_the_bound() {
        let max = Duration::from_millis(500);
        let pauses: Vec<u128> = (1..=9)
            .map(|attempt| retry_pause(attempt, max).as_millis())
            .collect();
        assert_eq!(pauses, [10, 20, 40, 80, 160, 320, 500, 500, 500]);
        assert_eq!(retry_pause(u64::MAX, max), max);
        // A bound below the first pause wins.
        assert_eq!(
            retry_pause(1, Duration::from_millis(3)),
            Duration::from_millis(3)
        );
    }
}
