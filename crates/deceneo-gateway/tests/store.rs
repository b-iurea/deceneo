#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The database: real SQLite files in a temporary directory. The disk is made
//! slow by holding the write lock from a second connection.

use std::fs::Permissions;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use deceneo_gateway::nodes::phase_name;
use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::store::{
    CallRecord, CommandRecord, NodeEventRecord, Outcome, SavedConfig, Store, StoreError,
    StoreOptions, TelemetryRecord,
};
use deceneo_proto::{
    ClientId, Clock, Disk, ManualClock, ModelId, NodeId, Telemetry, TrafficClass, UnixMs,
};
use rusqlite::Connection;

const T0: i64 = 1_700_000_000_000;
const DAY: i64 = 86_400_000;
const MINUTE: i64 = 60_000;

/// A directory that goes away with the test.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "deceneo-store-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("deceneo.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn client(id: &str) -> ClientId {
    ClientId::new(id).unwrap()
}

fn model(id: &str) -> ModelId {
    ModelId::new(id).unwrap()
}

fn node(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn call(id: &str, received_at: i64) -> CallRecord {
    CallRecord {
        id: id.to_owned(),
        client: client("alice"),
        class: TrafficClass::Interactive,
        requested: "gpt-4o".to_owned(),
        model: model("model-a"),
        node: None,
        path: "/v1/chat/completions".to_owned(),
        received_at: UnixMs(received_at),
        dispatched_at: None,
        first_byte_at: None,
        finished_at: None,
        cold_start: false,
        preemptions: 0,
        tokens_in: None,
        tokens_cached: None,
        tokens_out: None,
        outcome: Outcome::Pending,
    }
}

/// The same call after it was served.
fn served(mut record: CallRecord) -> CallRecord {
    let start = record.received_at.0;
    record.node = Some(node("node-a"));
    record.dispatched_at = Some(UnixMs(start + 100));
    record.first_byte_at = Some(UnixMs(start + 900));
    record.finished_at = Some(UnixMs(start + 4_000));
    record.cold_start = true;
    record.preemptions = 2;
    record.tokens_in = Some(1200);
    record.tokens_cached = Some(1000);
    record.tokens_out = Some(350);
    record.outcome = Outcome::Ok;
    record
}

fn sample(cpu: f64) -> Telemetry {
    Telemetry {
        cpu_percent: Some(cpu),
        mem_total_bytes: Some(128 << 30),
        disks: Some(vec![Disk {
            mount: "/".to_owned(),
            total_bytes: 1 << 40,
            used_bytes: 1 << 39,
        }]),
        // Not readable: stays absent.
        cpu_temp_c: None,
        ..Telemetry::default()
    }
}

fn raw(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn count(connection: &Connection, sql: &str) -> i64 {
    connection.query_row(sql, [], |row| row.get(0)).unwrap()
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), future)
        .await
        .expect("timed out")
}

/// Whether the table has at least `rows` rows within `limit`; the writer
/// is another thread.
async fn reaches(connection: &Connection, sql: &str, rows: i64, limit: Duration) -> bool {
    let started = Instant::now();
    loop {
        if count(connection, sql) >= rows {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Waits until everything submitted so far has been written.
async fn flush(store: &Store) {
    store.recent_calls(1).await.unwrap();
}

fn manual_clock(at: i64) -> Arc<ManualClock> {
    Arc::new(ManualClock::new(UnixMs(at)))
}

fn options(clock: &Arc<ManualClock>) -> StoreOptions {
    StoreOptions {
        clock: Arc::clone(clock) as Arc<dyn Clock>,
        ..StoreOptions::default()
    }
}

#[tokio::test]
async fn call_lifecycle_round_trip() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let first = call("call-1", T0);
    let second = call("call-2", T0 + 5_000);
    store.record_call(first.clone());
    store.record_call(second.clone());
    // Newest first, and what was written is what comes back.
    assert_eq!(
        store.recent_calls(10).await.unwrap(),
        [second.clone(), first.clone()]
    );

    let first_done = served(first);
    store.update_call(first_done.clone());
    assert_eq!(
        store.recent_calls(10).await.unwrap(),
        [second.clone(), first_done.clone()]
    );
    assert_eq!(store.recent_calls(1).await.unwrap(), [second]);
    assert_eq!(store.recent_calls(0).await.unwrap(), []);
}

#[tokio::test]
async fn every_outcome_and_class_survives_storage() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let outcomes = [
        Outcome::Pending,
        Outcome::Ok,
        Outcome::UpstreamError(503),
        Outcome::UpstreamError(u16::MAX),
        Outcome::ClientGone,
        Outcome::Expired,
        Outcome::Unservable,
        Outcome::NodeLost,
        Outcome::AnswerCut,
        Outcome::GatewayRestarted,
    ];
    let classes = [
        TrafficClass::Interactive,
        TrafficClass::Agent,
        TrafficClass::Batch,
        TrafficClass::System,
    ];
    let mut expected = Vec::new();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let mut record = call(&format!("call-{index}"), T0 + index as i64);
        record.outcome = outcome;
        record.class = classes[index % classes.len()];
        store.record_call(record.clone());
        expected.push(record);
    }
    // A call with a count that does not fit SQLite's integers is kept, and the
    // count is unknown: not a smaller number than the true one.
    let mut huge = call("call-huge", T0 + 100);
    huge.tokens_out = Some(u64::MAX);
    store.record_call(huge);
    let stored = store.recent_calls(100).await.unwrap();
    assert_eq!(stored.len(), outcomes.len() + 1);
    assert_eq!(
        stored[0].tokens_out, None,
        "not a number that was never counted"
    );
    expected.reverse();
    assert_eq!(stored[1..], expected[..]);
}

#[tokio::test]
async fn reads_see_every_write_submitted_before_them() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    for index in 0..300 {
        store.record_call(call(&format!("call-{index}"), T0 + index));
    }
    // No waiting in between: the read still finds all of them.
    assert_eq!(store.recent_calls(1000).await.unwrap().len(), 300);
    store.open_session(&node("node-a"), UnixMs(T0), "call");
    assert_eq!(store.node_sessions(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn update_call_replaces_the_whole_row() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let done = served(call("call-1", T0));
    store.record_call(done.clone());
    // Replacing is not merging: what the new record does not have is gone.
    let mut again = call("call-1", T0);
    again.requested = "other".to_owned();
    again.outcome = Outcome::NodeLost;
    store.update_call(again.clone());
    assert_eq!(store.recent_calls(10).await.unwrap(), [again]);

    // A call that was never recorded is recorded rather than lost.
    let unknown = call("call-2", T0 + 1);
    store.update_call(unknown.clone());
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 2);
    assert_eq!(store.failed_writes(), 0);
}

#[tokio::test]
async fn survives_reopen() {
    let dir = TempDir::new();
    let (pending, finished) = (call("call-pending", T0), served(call("call-done", T0 + 10)));
    let mut waiting_on_node = call("call-running", T0 + 20);
    waiting_on_node.node = Some(node("node-a"));
    waiting_on_node.dispatched_at = Some(UnixMs(T0 + 30));
    let open_session;
    {
        let store = Store::open(&dir.db()).unwrap();
        store.record_call(pending.clone());
        store.record_call(finished.clone());
        store.record_call(waiting_on_node.clone());
        open_session = store.open_session(&node("node-a"), UnixMs(T0), "call waiting");
        // The handle is dropped without waiting for anything.
    }

    let store = Store::open(&dir.db()).unwrap();
    let calls = store.recent_calls(10).await.unwrap();
    let restarted = |mut record: CallRecord| {
        record.outcome = Outcome::GatewayRestarted;
        record
    };
    assert_eq!(
        calls,
        [restarted(waiting_on_node), finished, restarted(pending)]
    );
    // How they ended is not known, and neither is when.
    assert_eq!(calls[0].finished_at, None);

    // The session of the previous run is still open, and its id is not reused.
    let sessions = store.node_sessions(10).await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, open_session);
    assert_eq!(sessions[0].ended_at, None);
    let next = store.open_session(&node("node-a"), UnixMs(T0 + 1000), "call");
    assert!(next > open_session);
}

#[tokio::test]
async fn migrations_are_idempotent() {
    let dir = TempDir::new();
    for round in 0..3 {
        let store = Store::open(&dir.db()).unwrap();
        store.record_call(call(&format!("call-{round}"), T0 + round));
        flush(&store).await;
    }
    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 3);
    drop(store);

    let connection = raw(&dir.db());
    assert_eq!(count(&connection, "PRAGMA user_version"), 2);
    let tables: Vec<String> = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tables,
        [
            "calls",
            "commands",
            "config",
            "node_events",
            "node_sessions",
            "telemetry"
        ]
    );
}

/// What the first version of the gateway has written is still there.
#[tokio::test]
async fn a_database_of_the_first_version_is_taken_over() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_call(served(call("call-1", T0)));
    drop(store);
    raw(&dir.db())
        .execute_batch("DROP TABLE config; PRAGMA user_version = 1;")
        .unwrap();

    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 1);
    assert_eq!(store.saved_config().await.unwrap(), None);
}

#[test]
fn a_database_from_the_future_is_refused() {
    let dir = TempDir::new();
    drop(Store::open(&dir.db()).unwrap());
    raw(&dir.db())
        .pragma_update(None, "user_version", 99)
        .unwrap();
    match Store::open(&dir.db()) {
        Err(StoreError::TooNew { found: 99, .. }) => {}
        other => panic!("expected TooNew, got {other:?}"),
    }
    // Nothing was touched.
    assert_eq!(count(&raw(&dir.db()), "PRAGMA user_version"), 99);
}

#[test]
fn the_directory_must_exist() {
    let dir = TempDir::new();
    let path = dir.0.join("missing").join("deceneo.db");
    assert!(matches!(Store::open(&path), Err(StoreError::Io(_))));
}

#[tokio::test]
async fn the_file_is_private_and_in_wal_mode() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_call(call("call-1", T0));
    flush(&store).await;

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.db()), 0o600);
    // The journal files exist while the database is open, and are as private.
    for suffix in ["-wal", "-shm"] {
        let mut name = dir.db().into_os_string();
        name.push(suffix);
        assert_eq!(mode(Path::new(&name)), 0o600, "{suffix}");
    }
    let journal: String = raw(&dir.db())
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
}

#[tokio::test]
async fn nothing_has_room_for_the_text_of_a_call() {
    let dir = TempDir::new();
    drop(Store::open(&dir.db()).unwrap());
    let connection = raw(&dir.db());
    let columns = |table: &str| -> Vec<String> {
        connection
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    // Exactly these: a new column is a deliberate decision, not a side effect.
    assert_eq!(
        columns("calls"),
        [
            "id",
            "client",
            "class",
            "requested",
            "model",
            "node",
            "path",
            "received_at",
            "dispatched_at",
            "first_byte_at",
            "finished_at",
            "cold_start",
            "preemptions",
            "tokens_in",
            "tokens_cached",
            "tokens_out",
            "outcome",
            "upstream_status"
        ]
    );
    for table in [
        "calls",
        "node_sessions",
        "node_events",
        "telemetry",
        "commands",
        "config",
    ] {
        for column in columns(table) {
            for word in [
                "prompt",
                "reply",
                "content",
                "body",
                "message_text",
                "completion",
            ] {
                assert!(!column.contains(word), "{table}.{column}");
            }
        }
    }
}

#[tokio::test]
async fn text_from_outside_is_data_not_sql_and_is_bounded() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let hostile = "x'); DROP TABLE calls; --";
    let mut record = call("call-1", T0);
    record.requested = hostile.to_owned();
    record.path = "/v1/chat/completions?q=\"; DELETE FROM calls".to_owned();
    store.record_call(record.clone());
    store.record_node_event(NodeEventRecord {
        node: node("node-a"),
        at: UnixMs(T0),
        kind: hostile.to_owned(),
        from: None,
        to: None,
        cause: hostile.to_owned(),
    });
    store.open_session(&node("node-a"), UnixMs(T0), hostile);
    assert_eq!(store.recent_calls(10).await.unwrap(), [record]);
    let sessions = store.node_sessions(10).await.unwrap();
    assert_eq!(sessions[0].wake_reason, hostile);
    let connection = raw(&dir.db());
    let cause: String = connection
        .query_row("SELECT cause FROM node_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(cause, hostile);

    // A long string, from a client or from a peer, does not fill the disk.
    let mut long = call("call-2", T0 + 1);
    long.requested = "é".repeat(5_000);
    store.record_call(long);
    let stored = store.recent_calls(1).await.unwrap();
    assert!(stored[0].requested.len() <= 256);
    assert!(stored[0].requested.starts_with("éé"));
    assert_eq!(store.failed_writes(), 0);
}

#[tokio::test]
async fn a_row_that_cannot_be_read_is_an_error_not_a_panic() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_call(call("call-1", T0));
    flush(&store).await;
    raw(&dir.db())
        .execute("UPDATE calls SET client = 'NOT VALID'", [])
        .unwrap();
    assert!(matches!(
        store.recent_calls(10).await,
        Err(StoreError::Sqlite(_))
    ));
}

#[tokio::test]
async fn a_session_id_that_is_not_valid_is_an_error_not_session_zero() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.open_session(&node("node-a"), UnixMs(T0), "call");
    flush(&store).await;
    raw(&dir.db())
        .execute("UPDATE node_sessions SET id = -1", [])
        .unwrap();
    assert!(matches!(
        store.node_sessions(10).await,
        Err(StoreError::Sqlite(_))
    ));
}

#[tokio::test]
async fn a_write_that_cannot_be_made_is_counted() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_call(call("call-1", T0));
    // The same id again: a bug in the caller, and not a reason to stop.
    store.record_call(call("call-1", T0 + 1));
    store.record_call(call("call-2", T0 + 2));
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 2);
    let health = store.health();
    assert_eq!(health.failed_writes, 1);
    assert!(health.writable, "the database has nothing: {health:?}");
}

/// Writes over a page of the database file, the first being 1.
fn damage(path: &Path, page: i64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let offset = u64::try_from((page - 1) * 4096).unwrap();
    file.write_all_at(&[0xAA; 4096], offset).unwrap();
}

/// One damaged table: every write to it is lost, those to the others go on.
/// The answer must not change with the last write that happened to succeed.
#[tokio::test]
async fn a_damaged_table_is_told_until_the_end() {
    let dir = TempDir::new();
    drop(Store::open(&dir.db()).unwrap());
    let other = raw(&dir.db());
    let page = count(
        &other,
        "SELECT rootpage FROM sqlite_schema WHERE name = 'node_events'",
    );
    drop(other);
    damage(&dir.db(), page);

    let store = Store::open(&dir.db()).unwrap();
    store.record_call(call("call-1", T0));
    flush(&store).await;
    assert!(store.health().writable, "nothing has been noticed yet");
    for at in 0..5 {
        store.record_node_event(NodeEventRecord::phase_change(
            node("node-a"),
            UnixMs(T0 + at),
            NodePhase::Off,
            NodePhase::Waking,
            "wake_requested",
        ));
    }
    store.record_call(call("call-2", T0 + 1));
    store
        .save_config(config(1), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 2);
    let health = store.health();
    assert!(!health.writable, "{health:?}");
    assert_eq!((health.failed_writes, health.waiting_writes), (5, 0));
}

/// Not only the records in the queue can find it out.
#[tokio::test]
async fn the_configuration_and_the_clean_up_find_damage_too() {
    for table in ["config", "telemetry"] {
        let dir = TempDir::new();
        let clock = manual_clock(T0);
        let store = Store::open_with(&dir.db(), options(&clock)).unwrap();
        raw(&dir.db())
            .execute_batch(&format!("DROP TABLE {table}"))
            .unwrap();
        assert!(store.health().writable);
        if table == "config" {
            let saved = store.save_config(config(1), Duration::from_secs(1)).await;
            assert!(matches!(saved, Err(StoreError::Sqlite(_))), "{saved:?}");
        } else {
            clock.set(UnixMs(T0 + DAY));
            flush(&store).await;
        }
        let health = store.health();
        assert!(!health.writable, "{table}: {health:?}");
    }
}

/// The whole file is overwritten under an open store.
#[tokio::test]
async fn a_database_damaged_while_it_is_open_is_told() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_call(call("call-1", T0));
    flush(&store).await;
    // Everything into the file, and out of the memory of the store.
    let other = raw(&dir.db());
    other
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    for page in 1..=count(&other, "PRAGMA page_count") {
        damage(&dir.db(), page);
    }
    for number in 0..1000 {
        store.record_call(call(&format!("lost-{number}"), T0));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while store.health().waiting_writes > 0 {
        assert!(Instant::now() < deadline, "the queue does not go on");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let health = store.health();
    assert_eq!(health.failed_writes, 1000);
    assert!(!health.writable, "{health:?}");
    // The configuration must not be used, and that is said at once.
    let saved = store.save_config(config(1), Duration::from_secs(1)).await;
    assert!(matches!(saved, Err(StoreError::Sqlite(_))), "{saved:?}");
}

#[tokio::test]
async fn a_full_disk_delays_a_write_it_does_not_lose_it() {
    let dir = TempDir::new();
    drop(Store::open(&dir.db()).unwrap());
    let base: i64 = count(&raw(&dir.db()), "PRAGMA page_count");
    // The database may grow by three pages, and then the disk is full.
    let store = Store::open_with(
        &dir.db(),
        StoreOptions {
            max_pages: Some(u32::try_from(base).unwrap() + 3),
            max_retry_pause: Duration::from_millis(30),
            ..StoreOptions::default()
        },
    )
    .unwrap();
    store.record_call(call("call-0", T0));
    flush(&store).await;

    // Fill it, one call at a time, until a write cannot be made.
    let connection = raw(&dir.db());
    let rows = "SELECT COUNT(*) FROM calls";
    let mut written = 0;
    loop {
        let mut fat = call(&format!("fill-{written}"), T0 + 1 + written);
        fat.requested = "x".repeat(250);
        fat.path = "y".repeat(250);
        store.record_call(fat);
        if !reaches(&connection, rows, written + 2, Duration::from_millis(400)).await {
            break;
        }
        written += 1;
        assert!(written < 500, "the database never filled up");
    }
    assert!(written > 0);

    // The end of the first call, and what else happened, wait behind it.
    store.update_call(served(call("call-0", T0)));
    store.record_node_event(NodeEventRecord::phase_change(
        node("node-a"),
        UnixMs(T0),
        NodePhase::Online,
        NodePhase::Unreachable,
        "agent_disconnected",
    ));
    let session = store.open_session(&node("node-a"), UnixMs(T0), "call");
    store.close_session(session, UnixMs(T0 + 1000), "idle", Some(1.5));
    store.record_command(CommandRecord {
        command_id: "cmd-1".to_owned(),
        node: node("node-a"),
        action: "shutdown".to_owned(),
        issued_at: UnixMs(T0),
        delivered_at: None,
        status: "delivered".to_owned(),
        updated_at: UnixMs(T0),
        message: None,
    });
    // Nothing is given up and nothing is applied meanwhile: the database
    // still says the first call is under way.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), store.recent_calls(1))
            .await
            .is_err(),
        "reads wait behind the write that is being retried"
    );
    assert_eq!(store.failed_writes(), 0);
    let outcome = |connection: &Connection| -> String {
        connection
            .query_row("SELECT outcome FROM calls WHERE id = 'call-0'", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(outcome(&connection), "pending");

    // Space is freed: everything goes through, in order.
    connection
        .execute("DELETE FROM calls WHERE id LIKE 'fill-%'", [])
        .unwrap();
    let calls = within(store.recent_calls(1000)).await.unwrap();
    assert_eq!(outcome(&connection), "ok");
    assert!(
        calls
            .iter()
            .any(|c| c.id == "call-0" && c.outcome == Outcome::Ok)
    );
    assert_eq!(
        calls.iter().filter(|c| c.id.starts_with("fill-")).count(),
        1,
        "the write that was stuck was made, not lost"
    );
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM node_events"), 1);
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM commands"), 1);
    let sessions = within(store.node_sessions(10)).await.unwrap();
    assert_eq!(sessions[0].end_reason.as_deref(), Some("idle"));
    assert_eq!(store.failed_writes(), 0);
}

#[test]
fn an_existing_database_and_its_journal_files_are_made_private() {
    let dir = TempDir::new();
    drop(Store::open(&dir.db()).unwrap());
    let path = |suffix: &str| {
        let mut name = dir.db().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    // Left by an older build or by hand, readable by everyone; the journal
    // files of a crashed run are there too.
    for suffix in ["-wal", "-shm"] {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o644)
            .open(path(suffix))
            .unwrap();
    }
    for suffix in ["", "-wal", "-shm"] {
        std::fs::set_permissions(path(suffix), Permissions::from_mode(0o644)).unwrap();
    }
    let store = Store::open(&dir.db()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let mode = std::fs::metadata(path(suffix))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{suffix:?}");
    }
    drop(store);
    // And once more, with only the database left: what SQLite creates next
    // follows it.
    std::fs::set_permissions(dir.db(), Permissions::from_mode(0o666)).unwrap();
    let store = Store::open(&dir.db()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let mode = std::fs::metadata(path(suffix))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{suffix:?}");
    }
    drop(store);
}

#[tokio::test]
async fn an_update_keeps_the_order_of_calls_of_the_same_millisecond() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let first = call("call-1", T0);
    let second = call("call-2", T0);
    store.record_call(first.clone());
    store.record_call(second.clone());
    let before = store.recent_calls(10).await.unwrap();
    assert_eq!(before, [second.clone(), first.clone()]);
    // Updating a call does not move it.
    store.update_call(served(first.clone()));
    store.update_call(served(second.clone()));
    store.update_call(served(first.clone()));
    let after = store.recent_calls(10).await.unwrap();
    assert_eq!(after, [served(second), served(first)]);
}

#[tokio::test]
async fn a_clean_up_that_failed_is_tried_again_soon_not_in_a_day() {
    let dir = TempDir::new();
    let clock = manual_clock(T0);
    let store = Store::open_with(
        &dir.db(),
        StoreOptions {
            busy_timeout: Duration::from_millis(10),
            ..options(&clock)
        },
    )
    .unwrap();
    let a = node("node-a");
    store.record_telemetry(&a, UnixMs(T0 - 91 * DAY), &sample(1.0));
    store.record_telemetry(&a, UnixMs(T0), &sample(2.0));
    flush(&store).await;
    let telemetry = "SELECT COUNT(*) FROM telemetry";
    assert_eq!(count(&raw(&dir.db()), telemetry), 2);

    // A day passes while the database is locked by someone else: the clean-up
    // fails.
    let blocker = raw(&dir.db());
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        blocker.execute_batch("COMMIT").unwrap();
    });
    clock.advance(Duration::from_secs(25 * 3600));
    let event = |cause: &str| {
        NodeEventRecord::phase_change(
            node("node-a"),
            UnixMs(T0),
            NodePhase::Online,
            NodePhase::Unreachable,
            cause,
        )
    };
    store.record_node_event(event("agent_disconnected"));
    flush(&store).await;
    release.join().unwrap();
    assert_eq!(count(&raw(&dir.db()), telemetry), 2, "the clean-up failed");

    // The next one is not a day away: a minute, by the clock.
    clock.advance(Duration::from_secs(61));
    store.record_node_event(event("connection_lost"));
    flush(&store).await;
    assert_eq!(count(&raw(&dir.db()), telemetry), 1);
}

#[tokio::test]
async fn sessions_record_power_ons_with_their_energy() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let a = node("node-a");
    let first = store.open_session(&a, UnixMs(T0), "call waiting");
    let second = store.open_session(&node("node-b"), UnixMs(T0 + 1000), "job");
    assert!(second > first);
    store.close_session(first, UnixMs(T0 + 600_000), "idle", Some(41.5));
    store.close_session(second, UnixMs(T0 + 700_000), "operator", None);
    let third = store.open_session(&a, UnixMs(T0 + 900_000), "call waiting");

    let sessions = store.node_sessions(10).await.unwrap();
    assert_eq!(sessions.len(), 3);
    // Newest first.
    assert_eq!(sessions[0].id, third);
    assert_eq!(sessions[0].ended_at, None);
    assert_eq!(sessions[0].end_reason, None);
    assert_eq!(sessions[0].energy_wh, None);
    assert_eq!(sessions[1].id, second);
    assert_eq!(sessions[1].node, node("node-b"));
    assert_eq!(sessions[1].energy_wh, None, "not measured is not zero");
    assert_eq!(sessions[1].end_reason.as_deref(), Some("operator"));
    assert_eq!(sessions[2].id, first);
    assert_eq!(sessions[2].wake_reason, "call waiting");
    assert_eq!(sessions[2].started_at, UnixMs(T0));
    assert_eq!(sessions[2].ended_at, Some(UnixMs(T0 + 600_000)));
    assert_eq!(sessions[2].end_reason.as_deref(), Some("idle"));
    assert_eq!(sessions[2].energy_wh, Some(41.5));
    assert_eq!(store.node_sessions(2).await.unwrap().len(), 2);
}

#[tokio::test]
async fn node_events_and_commands_are_recorded() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_node_event(NodeEventRecord::phase_change(
        node("node-a"),
        UnixMs(T0),
        NodePhase::Off,
        NodePhase::Waking,
        "wake_requested",
    ));
    store.record_node_event(NodeEventRecord::phase_change(
        node("node-a"),
        UnixMs(T0 + 1),
        NodePhase::Waking,
        NodePhase::Error { retry: false },
        "wake_timeout",
    ));
    store.record_node_event(NodeEventRecord {
        node: node("node-a"),
        at: UnixMs(T0 + 2),
        kind: "wol_sent".to_owned(),
        from: None,
        to: None,
        cause: "wake_requested".to_owned(),
    });

    let mut command = CommandRecord {
        command_id: "cmd-1".to_owned(),
        node: node("node-a"),
        action: "shutdown".to_owned(),
        issued_at: UnixMs(T0),
        delivered_at: Some(UnixMs(T0 + 50)),
        status: "delivered".to_owned(),
        updated_at: UnixMs(T0 + 50),
        message: None,
    };
    store.record_command(command.clone());
    command.status = "succeeded".to_owned();
    command.updated_at = UnixMs(T0 + 900);
    command.message = Some("node is going down".to_owned());
    store.record_command(command);
    flush(&store).await;

    let connection = raw(&dir.db());
    let events: Vec<(String, Option<String>, Option<String>, String)> = connection
        .prepare("SELECT kind, from_phase, to_phase, cause FROM node_events ORDER BY at")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        events,
        [
            (
                "phase_change".to_owned(),
                Some(phase_name(NodePhase::Off).to_owned()),
                Some("waking".to_owned()),
                "wake_requested".to_owned()
            ),
            (
                "phase_change".to_owned(),
                Some("waking".to_owned()),
                Some("error".to_owned()),
                "wake_timeout".to_owned()
            ),
            (
                "wol_sent".to_owned(),
                None,
                None,
                "wake_requested".to_owned()
            ),
        ]
    );
    // One row per command: the last record stands.
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM commands"), 1);
    let (status, message, updated): (String, Option<String>, i64) = connection
        .query_row(
            "SELECT status, message, updated_at FROM commands",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "succeeded");
    assert_eq!(message.as_deref(), Some("node is going down"));
    assert_eq!(updated, T0 + 900);
}

#[tokio::test]
async fn at_most_one_telemetry_sample_a_minute_per_node() {
    let dir = TempDir::new();
    // The samples are dated T0: the clock must say it is T0 too, or they are
    // old and deleted at open.
    let clock = manual_clock(T0);
    let store = Store::open_with(&dir.db(), options(&clock)).unwrap();
    let a = node("node-a");
    let b = node("node-b");
    store.record_telemetry(&a, UnixMs(T0), &sample(10.0));
    store.record_telemetry(&a, UnixMs(T0 + 30_000), &sample(20.0)); // thinned
    store.record_telemetry(&a, UnixMs(T0 + MINUTE - 1), &sample(30.0)); // thinned
    store.record_telemetry(&a, UnixMs(T0 + MINUTE), &sample(40.0)); // kept
    store.record_telemetry(&b, UnixMs(T0 + 30_000), &sample(50.0)); // other node
    flush(&store).await;
    assert_eq!(count(&raw(&dir.db()), "SELECT COUNT(*) FROM telemetry"), 3);
    assert_eq!(store.dropped_telemetry(), 0, "thinning is not dropping");

    // It also holds after a restart.
    drop(store);
    let store = Store::open_with(&dir.db(), options(&clock)).unwrap();
    store.record_telemetry(&a, UnixMs(T0 + MINUTE + 1_000), &sample(60.0)); // thinned
    store.record_telemetry(&a, UnixMs(T0 + 2 * MINUTE), &sample(70.0)); // kept
    flush(&store).await;
    let connection = raw(&dir.db());
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM telemetry"), 4);

    // A value that could not be read is absent in what is stored.
    let data: String = connection
        .query_row(
            "SELECT data FROM telemetry WHERE node = 'node-a' AND at = ?1",
            [T0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(data, serde_json::to_string(&sample(10.0)).unwrap());
    assert!(!data.contains("cpu_temp_c"));
}

#[tokio::test]
async fn the_latest_sample_of_each_node_is_read() {
    let dir = TempDir::new();
    let store = Store::open_with(&dir.db(), options(&manual_clock(T0))).unwrap();
    let (a, b, c) = (node("node-a"), node("node-b"), node("node-c"));
    for minute in 0..5 {
        let at = UnixMs(T0 + minute * MINUTE);
        store.record_telemetry(&a, at, &sample(minute as f64));
    }
    store.record_telemetry(&b, UnixMs(T0 - DAY), &sample(9.0));
    let ask = |nodes: &[&NodeId], limit| {
        let nodes = nodes.iter().map(|node| (*node).clone()).collect();
        store.latest_telemetry(nodes, limit)
    };
    let of_a = TelemetryRecord {
        node: a.clone(),
        at: UnixMs(T0 + 4 * MINUTE),
        data: sample(4.0),
    };
    let of_b = TelemetryRecord {
        node: b.clone(),
        at: UnixMs(T0 - DAY),
        data: sample(9.0),
    };
    // In the order asked for; a node without samples is not there.
    let latest = ask(&[&b, &c, &a], 10).await.unwrap();
    assert_eq!(latest, [of_b, of_a.clone()]);
    // One without samples does not take the place of one that has them.
    assert_eq!(ask(&[&c, &a, &b], 1).await.unwrap(), [of_a]);
    assert_eq!(ask(&[], 10).await.unwrap(), []);
}

#[tokio::test]
async fn old_telemetry_is_deleted_at_open_and_once_a_day() {
    let dir = TempDir::new();
    let clock = manual_clock(T0);
    let a = node("node-a");
    {
        let store = Store::open_with(&dir.db(), options(&clock)).unwrap();
        store.record_telemetry(&a, UnixMs(T0 - 91 * DAY), &sample(1.0));
        store.record_telemetry(&a, UnixMs(T0 - 89 * DAY - DAY / 2), &sample(2.0));
        store.record_telemetry(&a, UnixMs(T0), &sample(3.0));
        flush(&store).await;
        // Nothing is deleted while the gateway has run for less than a day.
        assert_eq!(count(&raw(&dir.db()), "SELECT COUNT(*) FROM telemetry"), 3);
    }

    // At open.
    let store = Store::open_with(&dir.db(), options(&clock)).unwrap();
    assert_eq!(count(&raw(&dir.db()), "SELECT COUNT(*) FROM telemetry"), 2);

    // The second sample is 90.5 days old after 23 hours, but the day is not
    // over: it is still there.
    clock.advance(Duration::from_secs(23 * 3600));
    store.record_node_event(NodeEventRecord::phase_change(
        a.clone(),
        UnixMs(T0),
        NodePhase::Off,
        NodePhase::Waking,
        "wake_requested",
    ));
    flush(&store).await;
    assert_eq!(count(&raw(&dir.db()), "SELECT COUNT(*) FROM telemetry"), 2);

    // A day after the last time.
    clock.advance(Duration::from_secs(2 * 3600));
    store.record_node_event(NodeEventRecord::phase_change(
        a,
        UnixMs(T0),
        NodePhase::Waking,
        NodePhase::Online,
        "agent_connected",
    ));
    flush(&store).await;
    let connection = raw(&dir.db());
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM telemetry"), 1);
    assert_eq!(count(&connection, "SELECT at FROM telemetry"), T0);
}

#[tokio::test]
async fn dropping_the_last_handle_flushes_the_queue() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let other = store.clone();
    for index in 0..500 {
        store.record_call(call(&format!("call-{index}"), T0 + index));
    }
    drop(store);
    // One handle is left: the writer goes on.
    other.record_call(call("call-last", T0 + 1000));
    assert_eq!(other.recent_calls(1).await.unwrap()[0].id, "call-last");
    for index in 500..1000 {
        other.record_call(call(&format!("call-{index}"), T0 + index));
    }
    other.record_telemetry(&node("node-a"), UnixMs(T0), &sample(1.0));
    drop(other);

    // The file is complete as soon as the last drop returns.
    let connection = raw(&dir.db());
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM calls"), 1001);
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM telemetry"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_writers_at_once() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    let mut tasks = Vec::new();
    for writer in 0..4 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            for index in 0..100 {
                store.record_call(call(&format!("call-{writer}-{index}"), T0 + index));
                if index % 10 == 0 {
                    // Reads and writes mixed.
                    store.recent_calls(5).await.unwrap();
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(store.recent_calls(1000).await.unwrap().len(), 400);
    assert_eq!(store.failed_writes(), 0);
}

#[tokio::test]
async fn slow_disk_does_not_block_caller() {
    let dir = TempDir::new();
    let store = Store::open_with(
        &dir.db(),
        StoreOptions {
            // Short: the writer must retry many times to outlast the lock.
            busy_timeout: Duration::from_millis(10),
            max_retry_pause: Duration::from_millis(30),
            telemetry_queue: 8,
            ..StoreOptions::default()
        },
    )
    .unwrap();
    flush(&store).await;

    // The disk stops answering: another connection holds the write lock.
    let blocker = raw(&dir.db());
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

    // Everything is submitted while it is held, and the lock is released only
    // afterwards: a call that waited for the disk would never come back.
    let a = node("node-a");
    let submitter = store.clone();
    let (done, finished) = mpsc::channel();
    let submit = thread::spawn(move || {
        let started = Instant::now();
        for index in 0..2000 {
            submitter.record_telemetry(&a, UnixMs(T0 + index * MINUTE), &sample(1.0));
            if index % 40 == 0 {
                let id = format!("call-{}", index / 40);
                let record = call(&id, T0 + index / 40);
                submitter.record_call(record.clone());
                submitter.update_call(served(record));
                submitter.record_node_event(NodeEventRecord::phase_change(
                    node("node-a"),
                    UnixMs(T0),
                    NodePhase::Online,
                    NodePhase::Unreachable,
                    "agent_disconnected",
                ));
            }
        }
        done.send(started.elapsed()).unwrap();
    });
    let spent = finished
        .recv_timeout(Duration::from_secs(2))
        .expect("a caller was blocked by the disk");
    submit.join().unwrap();
    assert!(spent < Duration::from_secs(1), "{spent:?}");

    // Only telemetry was given up.
    let dropped = store.dropped_telemetry();
    assert!(dropped > 1900, "{dropped}");

    // The disk recovers, long after any fixed number of retries would have
    // given up: the writer, which kept trying, catches up and loses nothing.
    thread::sleep(Duration::from_millis(800));
    blocker.execute_batch("COMMIT").unwrap();
    let calls = store.recent_calls(1000).await.unwrap();
    assert_eq!(calls.len(), 50);
    assert!(calls.iter().all(|record| record.outcome == Outcome::Ok));
    let connection = raw(&dir.db());
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM node_events"), 50);
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM telemetry") as u64 + dropped,
        2000
    );
    assert_eq!(store.failed_writes(), 0);
    assert_eq!(store.dropped_telemetry(), dropped, "no more drops after");
}

fn command(id: &str, delivered_at: i64, status: &str) -> CommandRecord {
    CommandRecord {
        command_id: id.to_owned(),
        node: node("node-a"),
        action: "shutdown".to_owned(),
        issued_at: UnixMs(delivered_at - 5),
        delivered_at: Some(UnixMs(delivered_at)),
        status: status.to_owned(),
        updated_at: UnixMs(delivered_at),
        message: None,
    }
}

#[tokio::test]
async fn commands_are_listed_from_the_last_delivered() {
    let dir = TempDir::new();
    let store = Store::open(&dir.db()).unwrap();
    store.record_command(command("first", T0, "delivered"));
    store.record_command(command("second", T0 + 10, "delivered"));
    // An update does not change its place.
    let mut done = command("first", T0, "succeeded");
    done.updated_at = UnixMs(T0 + 20);
    done.message = Some("done".to_owned());
    store.record_command(done.clone());
    let commands = store.recent_commands(10).await.unwrap();
    assert_eq!(
        commands,
        [command("second", T0 + 10, "delivered"), done.clone()]
    );
    assert_eq!(store.recent_commands(1).await.unwrap().len(), 1);
}

fn config(version: u64) -> SavedConfig {
    SavedConfig {
        version,
        saved_at: UnixMs(T0),
        document: format!("{{\"version\":{version}}}"),
    }
}

#[tokio::test]
async fn the_last_configuration_is_kept() {
    let dir = TempDir::new();
    let limit = Duration::from_secs(1);
    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.saved_config().await.unwrap(), None);
    for version in [3, 7] {
        store.save_config(config(version), limit).await.unwrap();
    }
    drop(store);
    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.saved_config().await.unwrap(), Some(config(7)));
    // A number SQLite does not have.
    assert!(store.save_config(config(u64::MAX), limit).await.is_err());
    assert_eq!(store.saved_config().await.unwrap(), Some(config(7)));
}

/// Behind a write that cannot be made: whoever saves a configuration is told
/// that it was not, and then it must not be, not even when the disk is back.
#[tokio::test]
async fn a_configuration_that_was_given_up_on_is_never_saved() {
    let dir = TempDir::new();
    let store = Store::open_with(
        &dir.db(),
        StoreOptions {
            busy_timeout: Duration::ZERO,
            ..StoreOptions::default()
        },
    )
    .unwrap();
    let healthy = store.health();
    assert!(healthy.writable, "{healthy:?}");
    assert_eq!((healthy.waiting_writes, healthy.oldest_waiting), (0, None));

    let other = raw(&dir.db());
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    store.record_call(call("call-1", T0));
    store.record_call(call("call-2", T0));
    let deadline = Instant::now() + Duration::from_secs(2);
    while store.health().writable {
        assert!(Instant::now() < deadline, "nobody notices");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let saved = store
        .save_config(config(1), Duration::from_millis(50))
        .await;
    assert!(matches!(saved, Err(StoreError::Busy)), "{saved:?}");
    let blocked = store.health();
    assert_eq!(blocked.waiting_writes, 2);
    assert!(blocked.oldest_waiting.unwrap() >= Duration::from_millis(50));
    assert_eq!(blocked.failed_writes, 0);

    other.execute_batch("COMMIT").unwrap();
    // A read waits for all that came before it.
    assert_eq!(within(store.saved_config()).await.unwrap(), None);
    assert_eq!(store.recent_calls(10).await.unwrap().len(), 2);
    let healthy = store.health();
    assert!(healthy.writable, "{healthy:?}");
    assert_eq!(healthy.waiting_writes, 0);

    // Its turn comes, and it cannot be made: that is said too, not repeated.
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let saved = store.save_config(config(1), Duration::from_secs(1)).await;
    assert!(matches!(saved, Err(StoreError::Sqlite(_))), "{saved:?}");
    other.execute_batch("COMMIT").unwrap();
    assert_eq!(store.saved_config().await.unwrap(), None);
}
