#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What is on the disk when a write is said to be done, and not only in the
//! memory of the system. In a program of its own, because it takes the place
//! of `fsync` in all of it.

use std::ffi::c_int;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::store::{NodeEventRecord, SavedConfig, Store};
use deceneo_proto::{NodeId, UnixMs};

/// How many times the journal of the database was sent to the disk.
static JOURNAL_SYNCS: AtomicUsize = AtomicUsize::new(0);

/// SQLite calls this one instead of the C library's: the linker finds it first.
/// It counts and syncs nothing, which only a power cut could notice.
// SAFETY: same signature and same promises as the one of the C library.
#[unsafe(no_mangle)]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    let file = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
    if file.to_string_lossy().ends_with("-wal") {
        JOURNAL_SYNCS.fetch_add(1, Ordering::SeqCst);
    }
    0
}

/// Runs `write`, waits for the queue, and says how many syncs that took.
async fn syncs(store: &Store, write: impl AsyncFnOnce()) -> usize {
    let before = JOURNAL_SYNCS.load(Ordering::SeqCst);
    write().await;
    let syncs = JOURNAL_SYNCS.load(Ordering::SeqCst) - before;
    store.recent_calls(1).await.unwrap();
    assert_eq!(JOURNAL_SYNCS.load(Ordering::SeqCst) - before, syncs);
    syncs
}

/// A client that was removed must not be back after a power cut. The records
/// can lose their last ones, and must not wait for the disk one by one.
#[tokio::test]
async fn a_configuration_is_on_the_disk_when_it_is_said_to_be_saved() {
    let dir = std::env::temp_dir().join(format!("deceneo-durability-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("gateway.db")).unwrap();
    let record = async || {
        store.record_node_event(NodeEventRecord::phase_change(
            NodeId::new("node-a").unwrap(),
            UnixMs(0),
            NodePhase::Off,
            NodePhase::Waking,
            "test",
        ));
        // A read waits for all that came before it.
        store.recent_calls(1).await.unwrap();
    };
    // The first ones may begin the journal, which is synced once.
    record().await;

    assert_eq!(syncs(&store, record).await, 0, "an ordinary record");
    for version in 1..=2 {
        let config = SavedConfig {
            version,
            saved_at: UnixMs(0),
            document: "{}".to_owned(),
        };
        let save = async || {
            let limit = Duration::from_secs(1);
            store.save_config(config, limit).await.unwrap();
        };
        assert_ne!(syncs(&store, save).await, 0, "the configuration");
        assert_eq!(syncs(&store, record).await, 0, "a record after it");
    }
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}
