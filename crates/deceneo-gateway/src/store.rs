//! The gateway's database: SQLite on a thread of its own.
//!
//! # What is stored
//!
//! Calls (who, which model, which node, when, how it ended, how many tokens),
//! node sessions (a power-on, why, for how long, how much energy), node
//! events (phase changes and milestones), telemetry samples, the signed
//! commands that were delivered and the last configuration received. **Never the text of a prompt or of a
//! reply**: [`CallRecord`] has no field for it, the schema has no column for
//! it, and a test pins the columns of the table.
//!
//! # Writing never waits
//!
//! Every write is a message to the thread that owns the connection. Calls,
//! sessions, node events and commands are queued without limit and are never
//! dropped, whatever the disk does; the methods return at once. Only
//! telemetry has a bounded queue (`StoreOptions::telemetry_queue`): a sample
//! that finds it full is dropped and counted ([`Store::dropped_telemetry`]),
//! because the next one comes in half a minute and the calls must not wait
//! for it.
//!
//! A write that cannot be made *now* is tried again until it can, however long
//! that takes: the database locked by another process, a full disk, a disk
//! that fails, a file that cannot be opened or written. The pause between
//! tries doubles from 10 ms up to `StoreOptions::max_retry_pause`, and a
//! warning is logged at the 1st, 10th, 100th... try. Nothing is given up,
//! because a record that is lost leaves the database saying something false (a
//! call that ended well would stay `Pending` and, after a restart, become
//! `GatewayRestarted`). The cost is that everything queued behind a stuck
//! write waits with it, reads included: [`Store::recent_calls`] and
//! [`Store::node_sessions`] are delayed, the callers that write are not, and
//! memory grows with what is queued.
//!
//! Two kinds of write are lost, logged (never with the data) and counted
//! ([`Store::failed_writes`]), while the queue goes on. One is impossible
//! because of something about the record itself (a constraint, a value of the
//! wrong type or too big), and says nothing about the others. The other fails
//! for any reason that is not among those named here (a corrupt file, a missing
//! table): then the database is damaged, and [`Store::health`] says so until
//! the process ends, even if some tables still work. It also tells how much is
//! waiting, and since when.
//!
//! The configuration is the one thing whose writer waits
//! ([`Store::save_config`]): what could not be saved must not be used, and what
//! was saved must still be there after a power cut. The other writes may lose
//! the last ones.
//!
//! All messages share one queue, in order. A read is a message too, so it sees
//! every write the same caller submitted before it. Dropping the last
//! [`Store`] handle waits for the queue to be written: it blocks the thread
//! that drops it for as long as that takes.
//!
//! # The file
//!
//! Created with mode 0600 (a file that was already there, and the journal
//! files beside it, are made 0600 at open), WAL journal, `synchronous=NORMAL`,
//! a busy timeout.
//! The schema version is in `user_version`; a database from a newer version
//! is refused. Free text from outside (the model a client asked for, the
//! path, reasons) is cut to 256 bytes. SQL only ever carries bound
//! parameters.
//!
//! # Housekeeping
//!
//! At open, calls still `Pending` from the previous run become
//! `GatewayRestarted` (their end time stays empty: it is not known), and
//! telemetry older than 90 days is deleted, again once a day while the
//! gateway runs (a clean-up that fails is tried again a minute later). At most one telemetry sample per node is kept in any minute.
//! A node session left open by the previous run stays open: the node may be
//! up, and it is for the scheduler to close it.

mod handle;
mod records;
mod schema;
mod worker;

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use deceneo_proto::{Clock, SystemClock};

pub use handle::{Store, StoreHealth};
pub use records::{
    CallRecord, CommandRecord, NodeEventRecord, NodeSession, Outcome, SavedConfig, SessionId,
    TelemetryRecord, class_name,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot create the database file: {0}")]
    Io(#[from] io::Error),
    #[error("the database has schema version {found}, newer than the {supported} this build knows")]
    TooNew { found: i64, supported: i64 },
    #[error("the database does not support the WAL journal")]
    NoWal,
    #[error("the store has stopped")]
    Closed,
    #[error("the database is not taking writes")]
    Busy,
}

#[derive(Clone)]
pub struct StoreOptions {
    /// Decides what telemetry is old.
    pub clock: Arc<dyn Clock>,
    /// How long SQLite itself waits for a lock before a write is retried.
    pub busy_timeout: Duration,
    /// Telemetry samples that may wait to be written; more are dropped.
    pub telemetry_queue: usize,
    /// The most pages the database may grow to (a page is 4 KiB): a write that
    /// would go beyond is treated as a full disk. For the tests: the gateway
    /// sets no limit but the disk's (`None`).
    pub max_pages: Option<u32>,
    /// A write that cannot be made for a reason that may pass (a lock, a full
    /// disk) is tried again with a pause that doubles up to this.
    pub max_retry_pause: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            busy_timeout: Duration::from_secs(5),
            telemetry_queue: 1024,
            max_pages: None,
            max_retry_pause: Duration::from_secs(1),
        }
    }
}

impl fmt::Debug for StoreOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreOptions")
            .field("busy_timeout", &self.busy_timeout)
            .field("telemetry_queue", &self.telemetry_queue)
            .field("max_pages", &self.max_pages)
            .field("max_retry_pause", &self.max_retry_pause)
            .finish_non_exhaustive()
    }
}
