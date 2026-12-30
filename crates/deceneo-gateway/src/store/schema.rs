//! The database file: how it is opened, made private and migrated.

use std::fs::Permissions;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use deceneo_proto::UnixMs;
use rusqlite::Connection;

use super::{StoreError, StoreOptions};

/// The schema this build writes: the number of entries of [`MIGRATIONS`].
const SCHEMA_VERSION: i64 = 2;

/// `MIGRATIONS[n]` takes a database from version `n` to `n + 1`.
const MIGRATIONS: [&str; 2] = [
    "
    CREATE TABLE calls (
        id TEXT PRIMARY KEY NOT NULL,
        client TEXT NOT NULL,
        class TEXT NOT NULL,
        requested TEXT NOT NULL,
        model TEXT NOT NULL,
        node TEXT,
        path TEXT NOT NULL,
        received_at INTEGER NOT NULL,
        dispatched_at INTEGER,
        first_byte_at INTEGER,
        finished_at INTEGER,
        cold_start INTEGER NOT NULL,
        preemptions INTEGER NOT NULL,
        tokens_in INTEGER,
        tokens_cached INTEGER,
        tokens_out INTEGER,
        outcome TEXT NOT NULL,
        upstream_status INTEGER
    );
    CREATE INDEX calls_received_at ON calls (received_at);
    CREATE INDEX calls_pending ON calls (id) WHERE outcome = 'pending';

    CREATE TABLE node_sessions (
        id INTEGER PRIMARY KEY NOT NULL,
        node TEXT NOT NULL,
        started_at INTEGER NOT NULL,
        wake_reason TEXT NOT NULL,
        ended_at INTEGER,
        end_reason TEXT,
        energy_wh REAL
    );
    CREATE INDEX node_sessions_started_at ON node_sessions (started_at);

    CREATE TABLE node_events (
        id INTEGER PRIMARY KEY NOT NULL,
        node TEXT NOT NULL,
        at INTEGER NOT NULL,
        kind TEXT NOT NULL,
        from_phase TEXT,
        to_phase TEXT,
        cause TEXT NOT NULL
    );
    CREATE INDEX node_events_node_at ON node_events (node, at);

    CREATE TABLE telemetry (
        node TEXT NOT NULL,
        at INTEGER NOT NULL,
        data TEXT NOT NULL,
        PRIMARY KEY (node, at)
    ) WITHOUT ROWID;
    CREATE INDEX telemetry_at ON telemetry (at);

    CREATE TABLE commands (
        command_id TEXT PRIMARY KEY NOT NULL,
        node TEXT NOT NULL,
        action TEXT NOT NULL,
        issued_at INTEGER NOT NULL,
        delivered_at INTEGER,
        status TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        message TEXT
    );
    ",
    // One row: the last one received.
    "
    CREATE TABLE config (
        id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
        version INTEGER NOT NULL,
        saved_at INTEGER NOT NULL,
        document TEXT NOT NULL
    );
    ",
];

/// How the database is synced: in WAL mode, at checkpoints and not at commits.
/// [`super::Store::save_config`] asks for more.
pub(super) const SYNCHRONOUS: &str = "NORMAL";

pub(super) const MS_PER_DAY: i64 = 86_400_000;
const TELEMETRY_RETENTION_MS: i64 = 90 * MS_PER_DAY;

/// Creates the file if it does not exist (private to its owner, so that the
/// journal files inherit that), then opens and prepares it.
pub(super) fn connect(path: &Path, options: &StoreOptions) -> Result<Connection, StoreError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    // A file that was already there keeps the mode it had: make it private,
    // and the journal files of a run that crashed with it.
    make_private(path)?;
    let connection = Connection::open(path)?;
    connection.busy_timeout(options.busy_timeout)?;
    let journal: String =
        connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !journal.eq_ignore_ascii_case("wal") {
        return Err(StoreError::NoWal);
    }
    connection.pragma_update(None, "synchronous", SYNCHRONOUS)?;
    if let Some(pages) = options.max_pages {
        connection.pragma_update(None, "max_page_count", pages)?;
    }
    migrate(&connection)?;
    // The journal files SQLite has made by now take the mode of the database
    // file; this is for the ones that were there before.
    make_private(path)?;

    // Calls that were under way when the previous run stopped are over; how
    // they ended is not known, and neither is when.
    connection.execute(
        "UPDATE calls SET outcome = 'gateway_restarted' WHERE outcome = 'pending'",
        [],
    )?;
    prune_telemetry(&connection, options.clock.now())?;
    Ok(connection)
}

/// Mode 0600 for the database file and the journal files next to it, those
/// that exist.
fn make_private(path: &Path) -> io::Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::set_permissions(Path::new(&name), Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn migrate(connection: &Connection) -> Result<(), StoreError> {
    let found: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(StoreError::TooNew {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    let applied = usize::try_from(found).unwrap_or(0);
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(applied) {
        // The version moves with the schema or not at all.
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(migration)?;
        let version = i64::try_from(index + 1).unwrap_or(SCHEMA_VERSION);
        transaction.pragma_update(None, "user_version", version)?;
        transaction.commit()?;
    }
    Ok(())
}

pub(super) fn prune_telemetry(connection: &Connection, now: UnixMs) -> rusqlite::Result<usize> {
    let cutoff = now.0.saturating_sub(TELEMETRY_RETENTION_MS);
    connection.execute("DELETE FROM telemetry WHERE at < ?1", [cutoff])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_connection_is_set_up_for_a_busy_gateway() {
        let dir = std::env::temp_dir().join(format!("deceneo-store-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pragmas.db");
        let options = StoreOptions {
            busy_timeout: Duration::from_millis(1234),
            ..StoreOptions::default()
        };
        let connection = connect(&path, &options).unwrap();
        let pragma = |name: &str| -> i64 {
            connection
                .pragma_query_value(None, name, |row| row.get(0))
                .unwrap()
        };
        assert_eq!(pragma("synchronous"), 1, "NORMAL");
        assert_eq!(pragma("busy_timeout"), 1234);
        assert_eq!(pragma("user_version"), SCHEMA_VERSION);
        let journal: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        drop(connection);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
