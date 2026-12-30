#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Nodes that are on and of no use: what the gateway does with them, and what
//! it says in its log. Each test has a node of its own, because the log is one
//! for all of them.

mod support;

use std::fmt::Debug;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use deceneo_gateway::routing::{NodePhase, NodeView};
use deceneo_gateway::scheduler::{WaitFailure, WaitState};
use deceneo_proto::{Action, Command, ManualClock, SignedCommand, TrafficClass, UnixMs};
use rusqlite::Connection;
use serde_json::{Value, json};
use support::*;
use tokio::time::sleep;

const START: UnixMs = UnixMs(1_800_000_000_000);
/// Nobody answers there.
const NOWHERE: &str = "http://127.0.0.1:1";
const ERROR: NodePhase = NodePhase::Error { retry: false };

// The log.

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
        let mut text = Text(format!("{} ", event.metadata().level()));
        event.record(&mut text);
        LINES.lock().unwrap().push(text.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn keep_the_log() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| tracing::subscriber::set_global_default(Lines).unwrap());
}

/// What has been logged about `node` at `level`.
fn logged(node: &str, level: &str) -> Vec<String> {
    let lines = LINES.lock().unwrap();
    let of_node = lines.iter().filter(|line| line.contains(node));
    of_node
        .filter(|line| line.starts_with(level))
        .cloned()
        .collect()
}

// The nodes.

fn one(node: &str) -> Value {
    config(&[(node, NOWHERE.to_owned())])
}

fn setup(config: Value, clock: &Arc<ManualClock>) -> Setup {
    let mut setup = Setup::new(config);
    setup.clock = clock.clone();
    setup
}

/// Time for a few ticks: whatever was going to happen has happened.
async fn settle() {
    sleep(Duration::from_millis(30)).await;
}

/// The machine starts, its llama-swap never answers, and it goes off.
async fn on_for_nothing(gateway: &Gateway, node: &str, boot: &str) -> NodeView {
    let mut agent = gateway.agent(node, boot).await;
    agent.inference(false, &[]).await;
    gateway.until_phase(node, NodePhase::Online).await;
    agent.shutting_down().await;
    gateway.until_phase(node, NodePhase::ShuttingDown).await;
    drop(agent);
    gateway.until_phase(node, ERROR).await;
    gateway.node(node).await
}

/// Not really signed: checking is up to the agent.
fn shutdown(id: &str, node: &str) -> SignedCommand {
    use base64::Engine as _;
    let command = Command {
        command_id: id.to_owned(),
        node_id: node_id(node),
        issued_at: START,
        expires_at: UnixMs(START.0 + 60_000),
        action: Action::Shutdown {
            reason: "maintenance".to_owned(),
            force: false,
        },
    };
    let payload = serde_json::to_vec(&command).unwrap();
    SignedCommand {
        payload: base64::engine::general_purpose::STANDARD.encode(payload),
        key_id: "test".to_owned(),
        signature: "none".to_owned(),
    }
}

#[tokio::test]
async fn a_node_that_is_given_up_is_told_once_with_what_to_do() {
    keep_the_log();
    let node = "hopeless";
    let clock = Arc::new(ManualClock::new(START));
    let gateway = setup(one(node), &clock).start().await;
    let batch = TrafficClass::Batch;
    let mut patient = gateway.submit("alice", batch, "model-a").await;
    for (boot, packets) in [("boot-1", 1), ("boot-2", 2), ("boot-3", 3)] {
        gateway.until_wol(packets).await;
        let view = on_for_nothing(&gateway, node, boot).await;
        assert_eq!(view.cause, Some("never_ready"));
        assert_eq!(view.never_ready as usize, packets);
        settle().await;
        assert_eq!(gateway.wake.count(), packets, "not before its time");
        clock.advance(Duration::from_secs(900));
    }
    settle().await;
    let view = gateway.node(node).await;
    assert_eq!((view.phase, view.calls_may_wake), (ERROR, false));
    assert_eq!(gateway.wake.count(), 3);

    // Who cannot wait is told, and who can goes on waiting.
    let interactive = TrafficClass::Interactive;
    let mut hurried = gateway.submit("alice", interactive, "model-a").await;
    let failed = state(&mut hurried, |state| matches!(state, WaitState::Failed(_))).await;
    let reason = "all_nodes_failed";
    let refused = WaitState::Failed(WaitFailure::Unservable { reason });
    assert_eq!(failed, refused);
    assert_eq!(gateway.scheduler.snapshot().await.waiting.len(), 1);

    // Somebody has pressed the button, and it is no better.
    on_for_nothing(&gateway, node, "boot-4").await;
    let errors = logged(node, "ERROR");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("times=3"), "{errors:?}");
    let what_to_do = "deceneo-ctl wake --node hopeless";
    assert!(errors[0].contains(what_to_do), "{errors:?}");
    assert_eq!(logged(node, "WARN").len(), 3);
    let events = || {
        let db = Connection::open(gateway.db()).unwrap();
        let sql = "SELECT count(*) FROM node_events WHERE cause = 'never_ready'";
        db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap()
    };
    eventually("every end is among the events", || async { events() == 4 }).await;

    gateway
        .scheduler
        .wake(&node_id(node), "put right")
        .await
        .unwrap();
    gateway.until_wol(4).await;
    let _agent = gateway.online(node, "boot-5").await;
    assert_eq!(gateway.node(node).await.never_ready, 0);
    assert_eq!(go(&mut patient).await, node_id(node));
}

/// The wait grows, and `error` looks the same each time: the log says how long
/// it is, and whoever asks for the nodes hears until when.
#[tokio::test]
async fn a_node_that_does_not_answer_says_how_long_it_is_left_alone() {
    keep_the_log();
    let node = "unheard";
    let clock = Arc::new(ManualClock::new(START));
    let gateway = setup(one(node), &clock).start().await;
    let batch = TrafficClass::Batch;
    let _patient = gateway.submit("alice", batch, "model-a").await;
    let mut now = START.0;
    for wait in [900, 1800] {
        gateway.until_phase(node, NodePhase::Waking).await;
        now += 180_000;
        clock.set(UnixMs(now));
        gateway.until_phase(node, ERROR).await;
        let until = gateway.node(node).await.held_off_until;
        assert_eq!(until, Some(UnixMs(now + wait * 1000)));
        now += wait * 1000;
        clock.set(UnixMs(now));
    }
    gateway.until_phase(node, NodePhase::Waking).await;
    let lines = logged(node, "INFO");
    let waits: Vec<_> = lines
        .iter()
        .filter_map(|line| line.split_once("calls_held_off_s="))
        .map(|(line, wait)| (line.contains("wake_timeout"), wait.trim()))
        .collect();
    assert_eq!(waits, [(true, "900"), (true, "1800")], "{lines:?}");
}

/// The operator is at work on it: what he switches off is not held against it,
/// and the call that waits has it on again as always.
#[tokio::test]
async fn a_shutdown_ordered_by_the_operator_is_no_failure() {
    let node = "at-work";
    let clock = Arc::new(ManualClock::new(START));
    let gateway = setup(one(node), &clock).start().await;
    let _patient = gateway
        .submit("alice", TrafficClass::Batch, "model-a")
        .await;
    for (index, answer) in ["succeeded", "rejected"].into_iter().enumerate() {
        gateway.until_wol(index + 1).await;
        let mut agent = gateway.agent(node, &format!("boot-{index}")).await;
        agent.inference(false, &[]).await;
        gateway.until_phase(node, NodePhase::Online).await;
        let order = shutdown(answer, node);
        gateway
            .scheduler
            .deliver(&node_id(node), order)
            .await
            .unwrap();
        agent
            .send(json!({"type": "command_update", "command_id": answer,
                         "status": {"type": answer}, "message": null}))
            .await;
        agent.shutting_down().await;
        if answer == "succeeded" {
            // The call sees that it is going off, and wants it back.
            gateway.until_phase(node, NodePhase::Waking).await;
        } else {
            // It goes off all the same, for a reason of its own.
            gateway.until_phase(node, NodePhase::ShuttingDown).await;
            drop(agent);
            gateway.until_phase(node, ERROR).await;
        }
        assert_eq!(gateway.node(node).await.never_ready as usize, index);
    }
}

/// The operator wakes a node that is going off without having been ready. Its
/// agent connects again and repeats it, which undoes the wake: it is asked again
/// when the node is off, although that is an error.
#[tokio::test]
async fn a_wake_of_the_operator_outlives_a_boot_good_for_nothing() {
    let node = "insisted";
    let clock = Arc::new(ManualClock::new(START));
    let gateway = setup(one(node), &clock).start().await;
    let going_off = async || {
        let mut agent = gateway.agent(node, "boot-1").await;
        agent.inference(false, &[]).await;
        agent.shutting_down().await;
        gateway.until_phase(node, NodePhase::ShuttingDown).await;
        agent
    };
    let agent = going_off().await;
    let id = node_id(node);
    gateway.scheduler.wake(&id, "test").await.unwrap();
    gateway.until_phase(node, NodePhase::Waking).await;
    drop(agent);
    let agent = going_off().await;
    assert_eq!(gateway.wake.count(), 1);
    drop(agent);
    gateway.until_wol(2).await;
    gateway.until_phase(node, NodePhase::Waking).await;
}

/// At every change, and not at every call.
#[tokio::test]
async fn a_refused_key_is_told_once() {
    keep_the_log();
    let node = "suspicious";
    // It refuses for a while, accepts one call, and refuses again.
    let engine = ScriptedEngine::start(|number| match number {
        3 => "{}".into_response(),
        _ => StatusCode::UNAUTHORIZED.into_response(),
    })
    .await;
    let clock = Arc::new(ManualClock::new(START));
    let config = config(&[(node, engine.url.clone())]);
    let gateway = setup(config, &clock).start().await;
    let _agent = gateway.online(node, "boot-1").await;
    let body = json!({"model": "model-a", "messages": []});
    for (call, errors) in [1, 1, 1, 1, 2, 2].into_iter().enumerate() {
        let path = "/v1/chat/completions";
        let answer = Answer::of(gateway.post(path, "alice", &body)).await;
        assert_eq!(answer.status, if call == 3 { 200 } else { 502 });
        let logged = logged(node, "ERROR");
        assert_eq!(logged.len(), errors, "call {call}: {logged:?}");
        assert!(logged[0].contains("status=401"), "{logged:?}");
    }
    let again = logged(node, "INFO");
    let again = again.iter().filter(|line| line.contains("accepts the key"));
    assert_eq!(again.count(), 1);
}

/// The count is in memory alone, and so is what a boot has been like: a node
/// found on is judged by what its agent says from then on.
#[tokio::test]
async fn the_count_starts_again_with_the_gateway() {
    let node = "older";
    let clock = Arc::new(ManualClock::new(START));
    let gateway = setup(one(node), &clock).start().await;
    for boot in ["boot-1", "boot-2", "boot-3"] {
        on_for_nothing(&gateway, node, boot).await;
    }
    // Another configuration is no reason to try again.
    let mut changed = one(node);
    changed["policy"] = json!({"idle_timeout_s": 60});
    gateway.replace_config(changed).await;
    clock.advance(Duration::from_secs(3600));
    settle().await;
    let view = gateway.node(node).await;
    assert_eq!((view.phase, view.never_ready), (ERROR, 3));
    assert!(!view.calls_may_wake);

    let gateway = gateway.restart(setup(one(node), &clock)).await;
    let view = gateway.node(node).await;
    assert_eq!((view.phase, view.never_ready), (NodePhase::Off, 0));
    assert!(view.calls_may_wake);

    let agent = gateway.online(node, "boot-4").await;
    let gateway = gateway.restart(setup(one(node), &clock)).await;
    drop(agent);
    let mut agent = gateway.online(node, "boot-4").await;
    agent.shutting_down().await;
    gateway.until_phase(node, NodePhase::ShuttingDown).await;
    drop(agent);
    gateway.until_phase(node, NodePhase::Off).await;
}
